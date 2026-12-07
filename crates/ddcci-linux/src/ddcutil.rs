use std::process::Command;
use std::sync::OnceLock;

use crate::edid::{EdidSummary, MonitorHint};
use crate::transport::{DdcError, DdcTransport, VcpValue};

static DDCUTIL_AVAILABLE: OnceLock<bool> = OnceLock::new();

pub fn has_ddcutil() -> bool {
    *DDCUTIL_AVAILABLE.get_or_init(|| {
        Command::new("ddcutil")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// Optional `ddcutil` CLI fallback implementing `DdcTransport` so `MccsMonitor` enforces identical dedup & clamping.
#[derive(Debug, Clone)]
pub struct DdcutilCliTransport {
    pub bus: Option<u8>,
    pub hint: Option<MonitorHint>,
    pub edid: Option<EdidSummary>,
}

impl DdcutilCliTransport {
    pub fn new(bus: Option<u8>, hint: Option<MonitorHint>, edid: Option<EdidSummary>) -> Self {
        Self { bus, hint, edid }
    }

    fn apply_target(&self, cmd: &mut Command) {
        if let Some(bus) = self.bus {
            cmd.args(["--bus", &bus.to_string()]);
        } else if let Some(h) = &self.hint {
            if !h.serial.is_empty() {
                cmd.args(["--sn", &h.serial]);
            }
            if !h.vendor.is_empty() {
                cmd.args(["--mfg", &h.vendor]);
            }
            if !h.model.is_empty() {
                cmd.args(["--model", &h.model]);
            }
        }
    }
}

impl DdcTransport for DdcutilCliTransport {
    fn read_vcp_raw(&mut self, opcode: u8) -> Result<VcpValue, DdcError> {
        if !has_ddcutil() {
            return Err(DdcError::Io("ddcutil CLI is not installed".into()));
        }
        let hex_op = format!("{opcode:02x}");
        let mut cmd = Command::new("ddcutil");
        self.apply_target(&mut cmd);
        let out = cmd
            .args(["getvcp", &hex_op, "--terse"])
            .output()
            .map_err(|e| DdcError::Io(e.to_string()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("Unsupported feature") || stderr.contains("DDC_DATA") {
                return Err(DdcError::FeatureUnsupported(opcode));
            }
            return Err(DdcError::Io("ddcutil getvcp failed".into()));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        parse_ddcutil_terse_vcp(&text).ok_or(DdcError::InvalidFrame)
    }

    fn write_vcp_raw(&mut self, opcode: u8, value: u16) -> Result<(), DdcError> {
        if !has_ddcutil() {
            return Err(DdcError::Io("ddcutil CLI is not installed".into()));
        }
        let hex_val = if value <= 0xff {
            format!("0x{value:02x}")
        } else {
            format!("0x{value:x}")
        };
        let mut cmd = Command::new("ddcutil");
        self.apply_target(&mut cmd);
        let out = cmd
            .args(["setvcp", &format!("{opcode:02x}"), &hex_val])
            .output()
            .map_err(|e| DdcError::Io(e.to_string()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(DdcError::Io("ddcutil setvcp failed".into()))
        }
    }

    fn read_capabilities_raw(&mut self) -> Result<String, DdcError> {
        if !has_ddcutil() {
            return Err(DdcError::Io("ddcutil CLI is not installed".into()));
        }
        for flag in ["--terse", "--verbose"] {
            let mut cmd = Command::new("ddcutil");
            self.apply_target(&mut cmd);
            if let Ok(out) = cmd.args(["capabilities", flag]).output() {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    if let Some(raw) = extract_ddcutil_capabilities_string(&text) {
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
