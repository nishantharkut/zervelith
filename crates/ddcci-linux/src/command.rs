//! Time- and output-bounded execution of external tools such as `ddcutil`.
//!
//! [`Command::output`] waits for as long as the tool runs and for as long as anything holds its
//! pipes open. [`run_bounded`] always returns.

use std::io::{self, ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Most bytes kept from each of stdout and stderr.
pub const OUTPUT_LIMIT: usize = 1024 * 1024;
/// How long to wait for the pipes to close once the tool has exited.
const DRAIN_GRACE: Duration = Duration::from_millis(500);
/// How long to wait for a killed tool to exit before reaping it in the background.
const KILL_GRACE: Duration = Duration::from_millis(500);
const POLL_MAX: Duration = Duration::from_millis(20);

#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    overflowed: bool,
    error: Option<io::Error>,
}

/// Runs `command` like [`Command::output`], with stdin closed and a time limit.
///
/// The tool gets its own process group, so that anything it started is killed with it.
///
/// # Errors
/// [`ErrorKind::TimedOut`] if the tool was still running after `limit`,
/// [`ErrorKind::InvalidData`] if either stream exceeded [`OUTPUT_LIMIT`], and otherwise the
/// errors of [`Command::output`]. A tool that was stopped may or may not have done its work.
pub fn run_bounded(command: &mut Command, limit: Duration) -> io::Result<Output> {
    let program = Path::new(command.get_program());
    let tool = program
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_string_lossy()
        .into_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;

    let (closed_tx, closed_rx) = mpsc::channel();
    let readers = capture(child.stdout.take(), closed_tx.clone())
        .and_then(|stdout| Ok((stdout, capture(child.stderr.take(), closed_tx)?)));
    let (stdout, stderr) = match readers {
        Ok(readers) => readers,
        Err(error) => {
            stop(child);
            return Err(error);
        }
    };

    let started = Instant::now();
    let mut pause = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < limit => {
                thread::sleep(pause);
                pause = (pause * 2).min(POLL_MAX);
            }
            Ok(None) => {
                stop(child);
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!(
                        "{tool} did not respond within {}s and was stopped",
                        limit.as_secs_f32()
                    ),
                ));
            }
            Err(error) => {
                stop(child);
                return Err(error);
            }
        }
    };

    // Something the tool started may still hold a pipe. Never join the readers: a process that
    // left the group cannot be signalled, and its reader is abandoned instead.
    let open = wait_for_close(&closed_rx, 2);
    if open > 0 {
        kill_group(child.id());
        wait_for_close(&closed_rx, open);
    }

    let take = |stream: Arc<Mutex<Captured>>| {
        let captured = std::mem::take(&mut *stream.lock().unwrap_or_else(|e| e.into_inner()));
        match captured {
            Captured {
                error: Some(error), ..
            } => Err(error),
            Captured {
                overflowed: true, ..
            } => Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("{tool} produced more than {OUTPUT_LIMIT} bytes of output"),
            )),
            Captured { bytes, .. } => Ok(bytes),
        }
    };
    Ok(Output {
        status,
        stdout: take(stdout)?,
        stderr: take(stderr)?,
    })
}

/// Reads `pipe` to its end on its own thread, keeping at most [`OUTPUT_LIMIT`] bytes.
fn capture(
    pipe: Option<impl Read + Send + 'static>,
    closed: Sender<()>,
) -> io::Result<Arc<Mutex<Captured>>> {
    let mut pipe = pipe.ok_or_else(|| io::Error::other("tool output was not piped"))?;
    let shared = Arc::new(Mutex::new(Captured::default()));
    let captured = Arc::clone(&shared);
    thread::Builder::new()
        .name("tool-output".into())
        .spawn(move || {
            let mut chunk = [0; 8192];
            loop {
                let read = pipe.read(&mut chunk);
                let mut captured = captured.lock().unwrap_or_else(|e| e.into_inner());
                match read {
                    Ok(0) => break,
                    Ok(count) => {
                        let kept = count.min(OUTPUT_LIMIT - captured.bytes.len());
                        captured.bytes.extend_from_slice(&chunk[..kept]);
                        captured.overflowed |= kept < count;
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => {
                        captured.error = Some(error);
                        break;
                    }
                }
            }
            let _ = closed.send(());
        })?;
    Ok(shared)
}

/// Returns how many of `open` pipes are still open after [`DRAIN_GRACE`].
fn wait_for_close(closed: &Receiver<()>, mut open: usize) -> usize {
    let deadline = Instant::now() + DRAIN_GRACE;
    while open > 0
        && closed
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    {
        open -= 1;
    }
    open
}

fn kill_group(leader: u32) {
    if let Ok(group) = libc::pid_t::try_from(leader) {
        // SAFETY: kill(2) takes no pointers. std cannot signal a process group. The group was
        // created for this tool by `process_group(0)`, so no unrelated process is in it.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
}

/// Kills the tool and its group, then reaps it. A tool stuck in uninterruptible I/O ignores even
/// SIGKILL until the kernel returns, so the wait for it must not block the caller.
fn stop(mut child: Child) {
    kill_group(child.id());
    let _ = child.kill();
    let started = Instant::now();
    while let Ok(None) = child.try_wait() {
        if started.elapsed() >= KILL_GRACE {
            let _ = thread::Builder::new()
                .name("tool-reaper".into())
                .spawn(move || child.wait());
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::path::Path;
    use std::time::Instant;

    const SHORT: Duration = Duration::from_millis(500);
    const AMPLE: Duration = Duration::from_secs(5);

    fn sh(script: &str, pid_file: &Path) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script, "sh"]).arg(pid_file);
        command
    }

    fn pids(pid_file: &Path) -> Vec<u32> {
        std::fs::read_to_string(pid_file)
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect()
    }

    /// Waits for a killed process to disappear. An orphan may briefly stay a zombie until its
    /// new parent reaps it.
    fn assert_gone(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => return,
                Ok(stat) if stat.rsplit(") ").next().unwrap().starts_with('Z') => return,
                Ok(stat) => assert!(Instant::now() < deadline, "process left behind: {stat}"),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_reaped(pid: u32) {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "direct child {pid} was not reaped"
        );
    }

    fn timed_out(command: &mut Command) {
        let started = Instant::now();
        let err = run_bounded(command, SHORT).expect_err("a hung tool must not succeed");
        assert_eq!(err.kind(), ErrorKind::TimedOut, "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "runner took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn success_and_failure_keep_status_and_both_streams() {
        let tmp = tempfile::tempdir().unwrap();
        let unused = tmp.path().join("unused");
        let out = run_bounded(&mut sh("printf out; printf err >&2", &unused), AMPLE).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"out");
        assert_eq!(out.stderr, b"err");

        let out = run_bounded(&mut sh("printf no >&2; exit 3", &unused), AMPLE).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stderr, b"no");

        let missing = run_bounded(&mut Command::new("/nonexistent/tool"), AMPLE).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn stdin_is_closed() {
        let out = run_bounded(&mut Command::new("/bin/cat"), AMPLE).unwrap();
        assert!(out.status.success() && out.stdout.is_empty());
    }

    #[test]
    fn hung_tool_is_stopped_reaped_and_named() {
        let err = run_bounded(Command::new("/bin/sleep").arg("8"), SHORT).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert_eq!(
            err.to_string(),
            "sleep did not respond within 0.5s and was stopped"
        );

        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        timed_out(&mut sh("echo $$ > \"$1\"; exec sleep 8", &pid_file));
        assert_reaped(pids(&pid_file)[0]);
    }

    #[test]
    fn tool_that_ignores_sigterm_is_still_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        timed_out(&mut sh(
            "trap '' TERM; echo $$ > \"$1\"; exec sleep 8",
            &pid_file,
        ));
        assert_reaped(pids(&pid_file)[0]);
    }

    #[test]
    fn output_larger_than_a_pipe_buffer_does_not_deadlock() {
        let tmp = tempfile::tempdir().unwrap();
        let script = "head -c 300000 /dev/zero >&2; head -c 300000 /dev/zero";
        let out = run_bounded(&mut sh(script, &tmp.path().join("unused")), AMPLE).unwrap();
        assert!(out.status.success());
        assert_eq!((out.stdout.len(), out.stderr.len()), (300_000, 300_000));
    }

    #[test]
    fn output_beyond_the_cap_is_an_error_not_a_truncated_success() {
        for script in ["head -c 2000000 /dev/zero", "head -c 2000000 /dev/zero >&2"] {
            let tmp = tempfile::tempdir().unwrap();
            let err = run_bounded(&mut sh(script, &tmp.path().join("unused")), AMPLE).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
            assert!(err.to_string().starts_with("sh "), "{err}");
        }
    }

    #[test]
    fn hung_tool_with_a_grandchild_leaves_no_process() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        timed_out(&mut sh("sleep 8 & echo $$ $! > \"$1\"; wait", &pid_file));
        let found = pids(&pid_file);
        assert_reaped(found[0]);
        assert_gone(found[1]);
    }

    #[test]
    fn grandchild_holding_the_pipe_open_cannot_stall_a_finished_tool() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let started = Instant::now();
        let out = run_bounded(
            &mut sh("sleep 8 & echo $! > \"$1\"; printf done", &pid_file),
            AMPLE,
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(out.status.success());
        assert_eq!(out.stdout, b"done");
        assert_gone(pids(&pid_file)[0]);
    }

    #[test]
    fn grandchild_that_left_the_process_group_cannot_stall_the_runner() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let started = Instant::now();
        let out = run_bounded(
            &mut sh("setsid sleep 8 & echo $! > \"$1\"; printf done", &pid_file),
            AMPLE,
        );
        let elapsed = started.elapsed();
        // The runner cannot signal a process that left its group, so the test removes it.
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &pids(&pid_file)[0].to_string()])
            .status();
        assert!(elapsed < Duration::from_secs(3), "runner took {elapsed:?}");
        assert_eq!(out.unwrap().stdout, b"done");
    }
}
