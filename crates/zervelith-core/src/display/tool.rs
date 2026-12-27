//! Time-bounded calls to the compositor and audio tools.

use std::io::{self, ErrorKind, Write};
use std::process::{Command, ExitStatus, Output};
use std::time::Duration;

use ddcci_linux::command::run_bounded;
use zbus::{Error, Result};

/// For `kscreen-doctor`, `hyprctl`, `swaymsg`, `wlr-randr` and `xrandr`. Queries answer well within
/// a second, but a mode change can wait several seconds for the panel to retrain.
pub(crate) const COMPOSITOR_TIMEOUT: Duration = Duration::from_secs(10);

/// `wpctl` only talks to the local `PipeWire` socket, and volume sliders call it often.
pub(crate) const WPCTL_TIMEOUT: Duration = Duration::from_secs(3);

/// Ends the message of a change that was stopped part way, so that callers can recognise it.
const UNKNOWN_RESULT: &str = "the result of this change is unknown";

/// Whether `error` means that a tool was stopped while making a change, which may still have
/// happened. Such a change must not be repeated automatically.
pub fn change_result_is_unknown(error: &Error) -> bool {
    matches!(error, Error::Failure(message) if message.ends_with(UNKNOWN_RESULT))
}

/// Whether a detection probe selects its backend. A hung tool still belongs to this session:
/// selecting it makes the following call report the timeout by name, where a fallback backend
/// would only say that it cannot do the job.
pub(crate) fn selects_backend(probe: io::Result<Output>) -> bool {
    match probe {
        Ok(out) => out.status.success(),
        Err(error) => error.kind() == ErrorKind::TimedOut,
    }
}

/// Runs a tool that changes a setting, passing its messages through as [`Command::status`] does.
/// A timeout means the change may or may not have happened, so it is never retried here.
/// `describe` words any other failure to run the tool.
pub(crate) fn run_change(
    command: &mut Command,
    limit: Duration,
    describe: impl FnOnce(io::Error) -> String,
) -> Result<ExitStatus> {
    match run_bounded(command, limit) {
        Ok(out) => {
            let _ = io::stdout().write_all(&out.stdout);
            let _ = io::stderr().write_all(&out.stderr);
            Ok(out.status)
        }
        Err(error) if error.kind() == ErrorKind::TimedOut => {
            Err(Error::Failure(format!("{error}; {UNKNOWN_RESULT}")))
        }
        Err(error) => Err(Error::Failure(describe(error))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(300);

    fn hung() -> Command {
        let mut command = Command::new("/bin/sleep");
        command.arg("8");
        command
    }

    #[test]
    fn timed_out_change_names_the_tool_and_is_unknown() {
        let error = run_change(&mut hung(), SHORT, |e| format!("Failed to run it: {e}"));
        let error = error.unwrap_err();
        assert!(change_result_is_unknown(&error));
        assert!(!change_result_is_unknown(&Error::Failure(
            "xrandr rejected display change".into()
        )));
        assert_eq!(
            error,
            Error::Failure(
                "sleep did not respond within 0.3s and was stopped; \
                 the result of this change is unknown"
                    .into()
            )
        );
    }

    #[test]
    fn exit_status_and_other_errors_keep_their_wording() {
        let status = run_change(&mut Command::new("/bin/false"), SHORT, |e| e.to_string());
        assert_eq!(status.unwrap().code(), Some(1));
        let error = run_change(&mut Command::new("/nonexistent/tool"), SHORT, |e| {
            format!("Failed to run tool: {e}")
        });
        assert!(error
            .unwrap_err()
            .to_string()
            .contains("Failed to run tool: "));
    }

    #[test]
    fn a_hung_or_successful_probe_selects_its_backend() {
        assert!(selects_backend(run_bounded(&mut hung(), SHORT)));
        assert!(selects_backend(run_bounded(
            &mut Command::new("/bin/true"),
            SHORT
        )));
        assert!(!selects_backend(run_bounded(
            &mut Command::new("/bin/false"),
            SHORT
        )));
        assert!(!selects_backend(run_bounded(
            &mut Command::new("/nonexistent/tool"),
            SHORT
        )));
    }
}
