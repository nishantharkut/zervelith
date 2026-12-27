use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::command::run_bounded;
use crate::edid::{
    drm_bus_for_dir, drm_edid_bytes_for_dir, find_drm_target_dir, EdidSummary, MonitorHint,
};
use crate::mccs::{VCP_INPUT_SOURCE, VCP_POWER_MODE};
use crate::transport::{DdcError, DdcTransport, VcpValue};

static DDCUTIL_VERSION: OnceLock<Option<(u32, u32, u32)>> = OnceLock::new();

// `ddcutil` talks to the monitor over slow I2C, with mandated delays and its own retries, so one
// `getvcp` or `setvcp` can take several seconds. These limits sit well above that and only catch a
// tool or bus that has stopped answering. A capabilities read is many I2C transactions, so it gets
// longer. `--version` does not touch a monitor.
const DDCUTIL_TIMEOUT: Duration = Duration::from_secs(15);
const DDCUTIL_CAPABILITIES_TIMEOUT: Duration = Duration::from_secs(30);
const DDCUTIL_VERSION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct DdcutilCommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub trait DdcutilCommandRunner: Send + Sync + std::fmt::Debug {
    fn run(&self, args: &[String]) -> Result<DdcutilCommandOutput, DdcError>;
}

#[derive(Debug, Default)]
struct SystemDdcutilRunner;

impl DdcutilCommandRunner for SystemDdcutilRunner {
    fn run(&self, args: &[String]) -> Result<DdcutilCommandOutput, DdcError> {
        let limit = if args.iter().any(|arg| arg == "capabilities") {
            DDCUTIL_CAPABILITIES_TIMEOUT
        } else {
            DDCUTIL_TIMEOUT
        };
        run_tool(Path::new("ddcutil"), args, limit)
    }
}

fn run_tool(
    program: &Path,
    args: &[String],
    limit: Duration,
) -> Result<DdcutilCommandOutput, DdcError> {
    let out = run_bounded(Command::new(program).args(args), limit).map_err(|e| {
        if e.kind() == ErrorKind::TimedOut {
            DdcError::ToolTimeout(e.to_string())
        } else {
            DdcError::Io(e.to_string())
        }
    })?;
    Ok(DdcutilCommandOutput {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

pub fn parse_ddcutil_version(text: &str) -> Option<(u32, u32, u32)> {
    for tok in text.split_whitespace() {
        let mut parts = tok
            .trim_matches(|c: char| !c.is_ascii_digit() && c != '.')
            .split('.');
        let (Some(maj), Some(min)) = (parts.next(), parts.next()) else {
            continue;
        };
        let patch = parts.next().unwrap_or("0");
        if let (Ok(a), Ok(b), Ok(c)) = (maj.parse(), min.parse(), patch.parse()) {
            return Some((a, b, c));
        }
    }
    None
}

pub fn supports_combined_bus_and_edid(version: (u32, u32, u32)) -> bool {
    version >= (2, 2, 0)
}

pub fn ddcutil_version() -> Option<(u32, u32, u32)> {
    probe_version().ok().flatten()
}

/// False only if `ddcutil` is known to be unusable. A hung `ddcutil` is installed, and using it
/// reports the timeout.
pub fn has_ddcutil() -> bool {
    !matches!(probe_version(), Ok(None))
}

fn probe_version() -> Result<Option<(u32, u32, u32)>, DdcError> {
    cached_version(&DDCUTIL_VERSION, || {
        run_tool(
            Path::new("ddcutil"),
            &["--version".to_string()],
            DDCUTIL_VERSION_TIMEOUT,
        )
    })
}

/// A timeout may be temporary, so it is returned without being cached.
fn cached_version(
    cache: &OnceLock<Option<(u32, u32, u32)>>,
    run: impl FnOnce() -> Result<DdcutilCommandOutput, DdcError>,
) -> Result<Option<(u32, u32, u32)>, DdcError> {
    if let Some(version) = cache.get() {
        return Ok(*version);
    }
    let version = match run() {
        Err(err @ DdcError::ToolTimeout(_)) => return Err(err),
        Ok(out) if out.success => parse_ddcutil_version(&out.stdout),
        _ => None,
    };
    Ok(*cache.get_or_init(|| version))
}

/// Optional `ddcutil` CLI transport enforcing verified `--bus` + `--edid` selectors on writes.
#[derive(Debug, Clone)]
pub struct DdcutilCliTransport {
    pub bus: Option<u8>,
    pub bus_verified: bool,
    pub hint: Option<MonitorHint>,
    pub edid: Option<EdidSummary>,
    pub edid_bytes: Option<[u8; 128]>,
    drm_path: Option<PathBuf>,
    runner: Arc<dyn DdcutilCommandRunner>,
    version_override: Option<(u32, u32, u32)>,
}

impl DdcutilCliTransport {
    /// Creates a discovery/read-only `ddcutil` transport; writes remain blocked without verified identity.
    pub fn new(bus: Option<u8>, hint: Option<MonitorHint>, edid: Option<EdidSummary>) -> Self {
        Self {
            bus,
            bus_verified: false,
            hint,
            edid,
            edid_bytes: None,
            drm_path: None,
            runner: Arc::new(SystemDdcutilRunner),
            version_override: None,
        }
    }

    /// Creates a write-capable `ddcutil` transport bound to both an explicit verified bus and raw EDID.
    pub fn verified(bus: u8, edid: EdidSummary, edid_bytes: [u8; 128]) -> Self {
        let hint = Some(MonitorHint::from_edid(&edid));
        Self {
            bus: Some(bus),
            bus_verified: true,
            hint,
            edid: Some(edid),
            edid_bytes: Some(edid_bytes),
            drm_path: None,
            runner: Arc::new(SystemDdcutilRunner),
            version_override: None,
        }
    }

    /// Creates a `ddcutil` transport resolved from DRM sysfs `ddc` symlink and raw 128-byte EDID.
    pub fn from_drm_connector_in(
        drm_root: &Path,
        connector: &str,
        expected: Option<&MonitorHint>,
    ) -> Result<Self, DdcError> {
        Self::from_drm_target_in(drm_root, connector, None, expected)
    }

    /// Pins both the bus and EDID to one DRM connector on the expected device.
    pub fn from_drm_target_in(
        drm_root: &Path,
        connector: &str,
        drm_device: Option<&str>,
        expected: Option<&MonitorHint>,
    ) -> Result<Self, DdcError> {
        let dir = find_drm_target_dir(drm_root, connector, drm_device)
            .filter(|dir| drm_is_connected(dir))
            .ok_or_else(|| {
                DdcError::TargetMismatch(format!(
                    "No unique connected DRM target for {connector}; refusing ddcutil write"
                ))
            })?;
        let Some(bus) = drm_bus_for_dir(&dir) else {
            return Err(DdcError::TargetMismatch(format!(
                "No DRM I2C bus mapping for {connector}; refusing unverified ddcutil write"
            )));
        };
        let Some(raw_bytes) = drm_edid_bytes_for_dir(&dir) else {
            return Err(DdcError::TargetMismatch(format!(
                "No DRM EDID for {connector}; refusing unverified ddcutil write"
            )));
        };
        let Some(edid) = EdidSummary::from_bytes(&raw_bytes) else {
            return Err(DdcError::TargetMismatch(format!(
                "Malformed DRM EDID for {connector}; refusing ddcutil write"
            )));
        };
        if let Some(hint) = expected {
            if !hint.matches_edid(&edid) {
                return Err(DdcError::TargetMismatch(format!(
                    "DRM EDID on {connector} does not match expected monitor identity"
                )));
            }
        }
        let mut transport = Self::verified(bus, edid, raw_bytes);
        transport.drm_path = Some(dir);
        Ok(transport)
    }

    /// Injects a custom command runner for offline unit tests (never forks real `ddcutil`).
    pub fn with_runner(
        mut self,
        runner: Arc<dyn DdcutilCommandRunner>,
        version: Option<(u32, u32, u32)>,
    ) -> Self {
        self.runner = runner;
        self.version_override = version;
        self
    }

    fn effective_version(&self) -> Result<(u32, u32, u32), DdcError> {
        if let Some(ver) = self.version_override {
            return Ok(ver);
        }
        probe_version()?.ok_or_else(|| DdcError::Io("ddcutil CLI is not installed".into()))
    }

    /// `setvcp` was stopped part way. Reads the value once for the report, never writes again.
    fn unknown_write_result(&mut self, opcode: u8, timeout: &str) -> DdcError {
        // A monitor that switched input or powered off cannot be read back.
        let state = if matches!(opcode, VCP_INPUT_SOURCE | VCP_POWER_MODE) {
            String::new()
        } else {
            match self.read_vcp_raw(opcode) {
                Ok(now) => format!(" (the monitor now reports {})", now.current),
                Err(err) => format!(" (reading it back failed: {err})"),
            }
        };
        DdcError::ToolTimeout(format!(
            "{timeout}; the result of this change is unknown{state}"
        ))
    }

    fn apply_discovery_target(&self, args: &mut Vec<String>) {
        if let Some(bus) = self.bus {
            args.push("--bus".into());
            args.push(bus.to_string());
        } else if let Some(h) = &self.hint {
            if !h.serial.is_empty() {
                args.push("--sn".into());
                args.push(h.serial.clone());
            }
            if !h.vendor.is_empty() {
                args.push("--mfg".into());
                args.push(h.vendor.clone());
            }
            if !h.model.is_empty() {
                args.push("--model".into());
                args.push(h.model.clone());
            }
        }
    }

    /// Constructs `setvcp` selector arguments, blocking writes unless explicit verified bus + `--edid` + >=2.2.0.
    pub fn build_verified_write_args(&self) -> Result<Vec<String>, DdcError> {
        let ver = self.effective_version()?;
        if !supports_combined_bus_and_edid(ver) {
            return Err(DdcError::TargetMismatch(format!(
                "ddcutil {}.{}.{} is older than 2.2.0 and cannot safely combine --bus and --edid selectors",
                ver.0, ver.1, ver.2
            )));
        }
        let Some(bus) = self.bus.filter(|_| self.bus_verified) else {
            return Err(DdcError::TargetMismatch(
                "No independently verified I2C bus for ddcutil write".into(),
            ));
        };
        let Some(bytes) = self.edid_bytes.as_ref() else {
            return Err(DdcError::TargetMismatch(
                "Missing full 128-byte EDID required for ddcutil --edid selector".into(),
            ));
        };
        if self.drm_path.as_ref().is_some_and(|dir| {
            !drm_is_connected(dir)
                || drm_bus_for_dir(dir) != Some(bus)
                || drm_edid_bytes_for_dir(dir).as_ref() != Some(bytes)
        }) {
            return Err(DdcError::TargetMismatch(
                "DRM attachment changed before ddcutil access".into(),
            ));
        }
        Ok(vec![
            "--bus".into(),
            bus.to_string(),
            "--edid".into(),
            EdidSummary::encode_hex(bytes),
        ])
    }
}

impl DdcTransport for DdcutilCliTransport {
    fn read_vcp_raw(&mut self, opcode: u8) -> Result<VcpValue, DdcError> {
        let version = self.effective_version()?;
        let hex_op = format!("{opcode:02x}");
        let mut args = if self.bus_verified && supports_combined_bus_and_edid(version) {
            self.build_verified_write_args()?
        } else {
            let mut args = Vec::new();
            self.apply_discovery_target(&mut args);
            args
        };
        args.extend(["getvcp".into(), hex_op, "--terse".into()]);
        let out = self.runner.run(&args)?;
        if !out.success {
            if out.stderr.contains("Unsupported feature") || out.stderr.contains("DDC_DATA") {
                return Err(DdcError::FeatureUnsupported(opcode));
            }
            return Err(DdcError::Io("ddcutil getvcp failed".into()));
        }
        parse_ddcutil_terse_vcp(&out.stdout).ok_or(DdcError::InvalidFrame)
    }

    fn write_vcp_raw(&mut self, opcode: u8, value: u16) -> Result<(), DdcError> {
        let mut args = self.build_verified_write_args()?;
        let hex_val = if value <= 0xff {
            format!("0x{value:02x}")
        } else {
            format!("0x{value:x}")
        };
        args.extend(["setvcp".into(), format!("{opcode:02x}"), hex_val]);
        let out = match self.runner.run(&args) {
            Ok(out) => out,
            Err(DdcError::ToolTimeout(msg)) => {
                return Err(self.unknown_write_result(opcode, &msg));
            }
            Err(err) => return Err(err),
        };

        if matches!(opcode, VCP_INPUT_SOURCE | VCP_POWER_MODE) {
            return if out.success {
                Ok(())
            } else {
                Err(DdcError::Io("ddcutil setvcp failed".into()))
            };
        }

        // Confirm final state independently of `ddcutil setvcp` exit code.
        match self.read_vcp_raw(opcode) {
            Ok(actual) if actual.current == value => Ok(()),
            Ok(actual) => Err(DdcError::VerificationFailed(format!(
                "ddcutil readback mismatch for VCP 0x{opcode:02X}: expected {value}, got {}",
                actual.current
            ))),
            Err(DdcError::ToolTimeout(msg)) => Err(DdcError::ToolTimeout(format!(
                "{msg}; could not verify VCP 0x{opcode:02X} after setvcp, so the result is unknown"
            ))),
            Err(err) => Err(DdcError::VerificationFailed(format!(
                "ddcutil could not verify VCP 0x{opcode:02X} after setvcp: {err}"
            ))),
        }
    }

    fn read_capabilities_raw(&mut self) -> Result<String, DdcError> {
        let _ = self.effective_version()?;
        for flag in ["--terse", "--verbose"] {
            let mut args = Vec::new();
            self.apply_discovery_target(&mut args);
            args.extend(["capabilities".into(), flag.into()]);
            match self.runner.run(&args) {
                Ok(out) if out.success => {
                    if let Some(raw) = extract_ddcutil_capabilities_string(&out.stdout) {
                        return Ok(raw);
                    }
                }
                Err(err @ DdcError::ToolTimeout(_)) => return Err(err),
                _ => {}
            }
        }
        Err(DdcError::Io("ddcutil capabilities failed".into()))
    }

    fn edid(&self) -> Option<&EdidSummary> {
        self.edid.as_ref()
    }
}

fn drm_is_connected(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("status")).is_ok_and(|status| status.trim() == "connected")
}

pub fn parse_ddcutil_hex_or_dec(tok: &str) -> Option<u16> {
    if let Some(hex) = tok
        .strip_prefix("0x")
        .or_else(|| tok.strip_prefix("0X"))
        .or_else(|| tok.strip_prefix('x'))
        .or_else(|| tok.strip_prefix('X'))
    {
        u16::from_str_radix(hex, 16).ok()
    } else {
        tok.parse::<u16>().ok()
    }
}

pub fn parse_ddcutil_terse_vcp(text: &str) -> Option<VcpValue> {
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 || parts[0] != "VCP" {
            continue;
        }
        match parts[2] {
            "C" if parts.len() >= 5 => {
                let current = parts[3].parse::<u16>().ok()?;
                let max = parts[4].parse::<u16>().ok()?;
                return Some(VcpValue { max, current });
            }
            "SNC" => {
                let current = parse_ddcutil_hex_or_dec(parts[3])?;
                return Some(VcpValue { max: 0, current });
            }
            _ => {}
        }
    }
    None
}

pub fn extract_ddcutil_capabilities_string(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Unparsed capabilities string:") {
            let raw = rest.trim();
            if !raw.is_empty() {
                return Some(raw.to_string());
            }
        }
        if trimmed.starts_with('(') && trimmed.to_ascii_lowercase().contains("vcp(") {
            return Some(trimmed.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mccs::{VCP_BRIGHTNESS, VCP_COLOR_PRESET};
    use crate::transport::{MccsMonitor, RgbChannel};
    use std::sync::Mutex;
    use std::time::Duration;

    const HUNG: &str = "ddcutil did not respond within 15s and was stopped";

    /// Records each subcommand and hangs on the ones named in `hangs`.
    #[derive(Debug)]
    struct Hangs {
        hangs: &'static [&'static str],
        calls: Mutex<Vec<String>>,
    }

    impl DdcutilCommandRunner for Hangs {
        fn run(&self, args: &[String]) -> Result<DdcutilCommandOutput, DdcError> {
            let verb = ["getvcp", "setvcp", "capabilities"]
                .into_iter()
                .find(|verb| args.iter().any(|arg| arg == verb))
                .unwrap();
            self.calls.lock().unwrap().push(verb.into());
            if self.hangs.contains(&verb) {
                return Err(DdcError::ToolTimeout(HUNG.into()));
            }
            Ok(DdcutilCommandOutput {
                success: true,
                stdout: "VCP 10 C 80 100\n".into(),
                stderr: String::new(),
            })
        }
    }

    fn transport(hangs: &'static [&'static str]) -> (DdcutilCliTransport, Arc<Hangs>) {
        let runner = Arc::new(Hangs {
            hangs,
            calls: Mutex::default(),
        });
        let mut raw = [0; 128];
        raw[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        let edid = EdidSummary::from_bytes(&raw).unwrap();
        let transport = DdcutilCliTransport::verified(5, edid, raw)
            .with_runner(runner.clone(), Some((2, 2, 5)));
        (transport, runner)
    }

    fn calls(runner: &Hangs) -> Vec<String> {
        runner.calls.lock().unwrap().clone()
    }

    #[test]
    fn hung_ddcutil_process_is_reported_as_a_timeout_naming_it() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = tmp.path().join("ddcutil");
        std::os::unix::fs::symlink("/bin/sh", &fake).unwrap();
        let args = ["-c".to_string(), "exec sleep 8".to_string()];
        let err = run_tool(&fake, &args, Duration::from_millis(500)).unwrap_err();
        assert_eq!(
            err,
            DdcError::ToolTimeout("ddcutil did not respond within 0.5s and was stopped".into())
        );
    }

    #[test]
    fn timed_out_write_is_unknown_even_if_the_readback_matches_and_is_not_repeated() {
        let (cli, runner) = transport(&["setvcp"]);
        // The current value is 80, so writing 70 then reading back 80 is not a success either.
        let mut monitor = MccsMonitor::new(cli);
        let err = monitor.set_brightness(70, true).unwrap_err();
        assert!(matches!(&err, DdcError::ToolTimeout(_)), "{err}");
        let text = err.to_string();
        assert!(text.starts_with(HUNG) && text.contains("unknown"), "{text}");
        assert_eq!(calls(&runner), ["getvcp", "setvcp", "getvcp"]);

        let (mut cli, runner) = transport(&["setvcp"]);
        let err = cli.write_vcp_raw(VCP_BRIGHTNESS, 80).unwrap_err();
        assert!(err.to_string().contains("unknown"), "{err}");
        assert_eq!(calls(&runner), ["setvcp", "getvcp"]);

        // A monitor that switched input or powered off cannot be read back.
        let (mut cli, runner) = transport(&["setvcp"]);
        let err = cli.write_vcp_raw(VCP_INPUT_SOURCE, 0x11).unwrap_err();
        assert!(err.to_string().contains("unknown"), "{err}");
        assert_eq!(calls(&runner), ["setvcp"]);
    }

    #[test]
    fn timed_out_verification_keeps_the_timeout() {
        let (mut cli, _) = transport(&["getvcp"]);
        let err = cli.write_vcp_raw(VCP_BRIGHTNESS, 80).unwrap_err();
        assert!(matches!(&err, DdcError::ToolTimeout(_)), "{err}");
        assert!(err.to_string().contains("unknown"), "{err}");
    }

    #[test]
    fn a_timeout_stops_further_attempts() {
        let (mut cli, runner) = transport(&["capabilities"]);
        assert_eq!(
            cli.read_capabilities_raw(),
            Err(DdcError::ToolTimeout(HUNG.into()))
        );
        assert_eq!(calls(&runner), ["capabilities"]);

        let (cli, runner) = transport(&["getvcp"]);
        let mut monitor = MccsMonitor::new(cli);
        assert!(monitor.set_raw_if_needed(VCP_COLOR_PRESET, 0x0b).is_err());
        assert_eq!(calls(&runner), ["getvcp"]);

        let (cli, runner) = transport(&["setvcp"]);
        let mut monitor = MccsMonitor::new(cli);
        let err = monitor
            .set_rgb_gains_partial(&[(RgbChannel::Red, 10), (RgbChannel::Green, 10)])
            .unwrap_err();
        assert!(matches!(err, DdcError::ToolTimeout(_)), "{err}");
        assert_eq!(calls(&runner).iter().filter(|c| *c == "setvcp").count(), 1);
    }

    #[test]
    fn a_timed_out_version_probe_is_not_remembered() {
        let cache = OnceLock::new();
        let timeout = || Err(DdcError::ToolTimeout(HUNG.into()));
        assert!(cached_version(&cache, timeout).is_err());
        let answer = || {
            Ok(DdcutilCommandOutput {
                success: true,
                stdout: "ddcutil 2.2.5\n".into(),
                stderr: String::new(),
            })
        };
        assert_eq!(cached_version(&cache, answer), Ok(Some((2, 2, 5))));
        assert_eq!(cached_version(&cache, timeout), Ok(Some((2, 2, 5))));
    }
}
