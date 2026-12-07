use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use crate::edid::{
    drm_bus_for_dir, drm_edid_bytes_for_dir, find_drm_target_dir, EdidSummary, MonitorHint,
};
use crate::mccs::{VCP_INPUT_SOURCE, VCP_POWER_MODE};
use crate::transport::{DdcError, DdcTransport, VcpValue};

static DDCUTIL_VERSION: OnceLock<Option<(u32, u32, u32)>> = OnceLock::new();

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
        let out = Command::new("ddcutil")
            .args(args)
            .output()
            .map_err(|e| DdcError::Io(e.to_string()))?;
        Ok(DdcutilCommandOutput {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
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
    *DDCUTIL_VERSION.get_or_init(|| {
        let out = Command::new("ddcutil").arg("--version").output().ok()?;
        if !out.status.success() {
            return None;
        }
        parse_ddcutil_version(&String::from_utf8_lossy(&out.stdout))
    })
}

pub fn has_ddcutil() -> bool {
    ddcutil_version().is_some()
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
        if !has_ddcutil() {
            return Err(DdcError::Io("ddcutil CLI is not installed".into()));
        }
        ddcutil_version().ok_or_else(|| DdcError::Io("Could not parse ddcutil version".into()))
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
        let out = self.runner.run(&args)?;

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
            if let Ok(out) = self.runner.run(&args) {
                if out.success {
                    if let Some(raw) = extract_ddcutil_capabilities_string(&out.stdout) {
                        return Ok(raw);
                    }
                }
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
