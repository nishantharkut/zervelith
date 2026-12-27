use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::edid::EdidSummary;
use crate::mccs::{
    parse_mccs_capabilities, MonitorCapabilities, VCP_AUDIO_MUTE, VCP_AUDIO_VOLUME, VCP_BRIGHTNESS,
    VCP_COLOR_PRESET, VCP_CONTRAST, VCP_GAIN_B, VCP_GAIN_G, VCP_GAIN_R, VCP_INPUT_SOURCE,
    VCP_POWER_MODE, VCP_SCALING_MODE,
};
use crate::quirk::quirk_for_edid;

const MAX_CAPABILITIES_READS: usize = 32;

/// Raw VESA VCP value returned by a monitor (`current` in `0..=max`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcpValue {
    pub max: u16,
    pub current: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdcError {
    Unsupported(u8),
    FeatureUnsupported(u8),
    NullMessage,
    InvalidFrame,
    ChecksumMismatch,
    PermissionDenied(PathBuf),
    TargetMismatch(String),
    AmbiguousTarget(String),
    VerificationFailed(String),
    Timeout,
    /// An external tool did not finish in time and was stopped. A write that ends this way may or
    /// may not have been applied, so it must not be repeated automatically.
    ToolTimeout(String),
    Io(String),
}

/// Identifies a single monitor RGB gain channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RgbChannel {
    Red,
    Green,
    Blue,
}

impl RgbChannel {
    pub const fn opcode(self) -> u8 {
        match self {
            Self::Red => VCP_GAIN_R,
            Self::Green => VCP_GAIN_G,
            Self::Blue => VCP_GAIN_B,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Green => "Green",
            Self::Blue => "Blue",
        }
    }
}

/// Outcome of an intentional multi-channel RGB write detailing applied and failed channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbBatchOutcome {
    pub switched_to_user_preset: bool,
    pub applied: Vec<(&'static str, i32)>,
    pub failed: Vec<(&'static str, String)>,
}

impl fmt::Display for DdcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(rc) => {
                write!(f, "Monitor reported unsupported VCP result (0x{rc:02X})")
            }
            Self::FeatureUnsupported(op) => {
                write!(f, "VCP feature 0x{op:02X} is not supported by this monitor")
            }
            Self::NullMessage => write!(f, "Monitor returned a DDC Null Message"),
            Self::InvalidFrame => write!(f, "Malformed DDC/CI response frame"),
            Self::ChecksumMismatch => write!(f, "DDC/CI frame checksum mismatch"),
            Self::PermissionDenied(p) => write!(
                f,
                "Permission denied opening {} (check i2c udev rules or group `i2c`)",
                p.display()
            ),
            Self::TargetMismatch(msg) => write!(f, "{msg}"),
            Self::AmbiguousTarget(msg) => write!(f, "{msg}"),
            Self::VerificationFailed(msg) => write!(f, "{msg}"),
            Self::Timeout => write!(f, "Timed out waiting for monitor DDC/CI bus"),
            Self::ToolTimeout(msg) | Self::Io(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for DdcError {}

impl From<io::Error> for DdcError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Low-level transport interface unifying direct `/dev/i2c-*` and optional `ddcutil` CLI fallback.
pub trait DdcTransport {
    fn read_vcp_raw(&mut self, opcode: u8) -> Result<VcpValue, DdcError>;
    fn write_vcp_raw(&mut self, opcode: u8, value: u16) -> Result<(), DdcError>;
    fn read_capabilities_raw(&mut self) -> Result<String, DdcError>;
    fn edid(&self) -> Option<&EdidSummary>;
}

/// High-level monitor controller enforcing shared read-before-write EEPROM dedup, clamping, and safety guards.
pub struct MccsMonitor<T: DdcTransport> {
    transport: T,
}

impl<T: DdcTransport> MccsMonitor<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn brightness_opcode(&self) -> u8 {
        self.transport
            .edid()
            .and_then(|e| quirk_for_edid(e).brightness_vcp)
            .unwrap_or(VCP_BRIGHTNESS)
    }

    pub fn get_vcp(&mut self, opcode: u8) -> Result<VcpValue, DdcError> {
        self.transport.read_vcp_raw(opcode)
    }

    pub fn get_scaled_percent(&mut self, opcode: u8) -> Result<i32, DdcError> {
        let v = self.transport.read_vcp_raw(opcode)?;
        Ok(raw_to_percent(v.current, v.max))
    }

    /// Reads current register value and skips the EEPROM write when the target raw value already matches.
    pub fn set_scaled_percent(
        &mut self,
        opcode: u8,
        percent: i32,
        verify: bool,
    ) -> Result<(), DdcError> {
        let clamped = percent.clamp(0, 100);
        let current = match self.transport.read_vcp_raw(opcode) {
            Ok(v) => v,
            Err(DdcError::Unsupported(_) | DdcError::FeatureUnsupported(_)) => {
                return Err(DdcError::FeatureUnsupported(opcode));
            }
            Err(err) => return Err(err),
        };
        let target = if current.max > 0 {
            percent_to_raw(clamped, current.max)
        } else {
            clamped as u16
        };
        if current.current == target {
            return Ok(());
        }
        self.transport.write_vcp_raw(opcode, target)?;
        if verify {
            match self.transport.read_vcp_raw(opcode) {
                Ok(confirmed) if confirmed.current == target => return Ok(()),
                Ok(_) => {
                    self.transport.write_vcp_raw(opcode, target)?;
                }
                Err(_) => {}
            }
            match self.transport.read_vcp_raw(opcode) {
                Ok(confirmed) if confirmed.current == target => Ok(()),
                Ok(confirmed) => Err(DdcError::VerificationFailed(format!(
                    "VCP 0x{opcode:02X} readback unverified (expected raw {target}, got {})",
                    confirmed.current
                ))),
                Err(err) => Err(DdcError::VerificationFailed(format!(
                    "VCP 0x{opcode:02X} readback unverified after write: {err}"
                ))),
            }
        } else {
            Ok(())
        }
    }

    /// Sets discrete/raw VCP register only if current value differs; aborts cleanly on unsupported features.
    pub fn set_raw_if_needed(&mut self, opcode: u8, value: u16) -> Result<(), DdcError> {
        match self.transport.read_vcp_raw(opcode) {
            Ok(cur) if cur.current == value => return Ok(()),
            Ok(_) => {}
            Err(DdcError::Unsupported(_) | DdcError::FeatureUnsupported(_)) => {
                return Err(DdcError::FeatureUnsupported(opcode));
            }
            Err(err @ DdcError::ToolTimeout(_)) => return Err(err),
            Err(_) => {}
        }
        self.transport.write_vcp_raw(opcode, value)
    }

    /// Writes potentially disruptive VCPs (`0x60` Input, `0x86` Scaling, `0xD6` Standby) only when supported.
    pub fn set_guarded_raw(
        &mut self,
        caps: Option<&MonitorCapabilities>,
        opcode: u8,
        value: u16,
    ) -> Result<(), DdcError> {
        let high_impact = matches!(opcode, VCP_INPUT_SOURCE | VCP_POWER_MODE);
        if high_impact {
            let Some(c) = caps else {
                return Err(DdcError::FeatureUnsupported(opcode));
            };
            if !c.supports_discrete_value(opcode, value) {
                return Err(DdcError::FeatureUnsupported(opcode));
            }
        } else if let Some(c) = caps {
            if !c.partial_or_missing_caps && !c.supports_discrete_value(opcode, value) {
                return Err(DdcError::FeatureUnsupported(opcode));
            }
        }
        self.set_raw_if_needed(opcode, value)
    }

    pub fn set_brightness(&mut self, percent: i32, verify: bool) -> Result<(), DdcError> {
        let op = self.brightness_opcode();
        self.set_scaled_percent(op, percent, verify)
    }

    pub fn set_contrast(&mut self, percent: i32) -> Result<(), DdcError> {
        self.set_scaled_percent(VCP_CONTRAST, percent, false)
    }

    pub fn set_color_preset(&mut self, raw_preset: u16) -> Result<(), DdcError> {
        self.set_raw_if_needed(VCP_COLOR_PRESET, raw_preset)
    }

    fn ensure_user_color_preset(&mut self) -> Result<bool, DdcError> {
        let preset = match self.transport.read_vcp_raw(VCP_COLOR_PRESET) {
            Ok(v) => v,
            Err(DdcError::Unsupported(_) | DdcError::FeatureUnsupported(_)) => return Ok(false),
            Err(_) => return Ok(false),
        };
        if preset.current != 0x0b {
            self.transport.write_vcp_raw(VCP_COLOR_PRESET, 0x0b)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Writes a single RGB channel gain (`0x16`, `0x18`, or `0x1A`), selecting User preset (`0x0B`) if needed.
    pub fn set_rgb_channel_gain(
        &mut self,
        channel: RgbChannel,
        percent: i32,
    ) -> Result<bool, DdcError> {
        let switched = self.ensure_user_color_preset()?;
        self.set_scaled_percent(channel.opcode(), percent, false)?;
        Ok(switched)
    }

    /// Writes multiple requested RGB channels independently, returning applied and failed channel results.
    pub fn set_rgb_gains_partial(
        &mut self,
        channels: &[(RgbChannel, i32)],
    ) -> Result<RgbBatchOutcome, DdcError> {
        let switched_to_user_preset = self.ensure_user_color_preset()?;
        let mut applied = Vec::new();
        let mut failed = Vec::new();
        for &(ch, pct) in channels {
            let clamped = pct.clamp(0, 100);
            match self.set_scaled_percent(ch.opcode(), clamped, false) {
                Ok(()) => applied.push((ch.label(), clamped)),
                // Write nothing more, and do not report the batch as a partial success.
                Err(DdcError::ToolTimeout(msg)) => {
                    return Err(DdcError::ToolTimeout(format!("{}: {msg}", ch.label())));
                }
                Err(err) => failed.push((ch.label(), err.to_string())),
            }
        }
        if applied.is_empty() && !failed.is_empty() {
            let summary: Vec<String> = failed
                .iter()
                .map(|(ch, err)| format!("{ch}: {err}"))
                .collect();
            return Err(DdcError::Io(format!(
                "RGB gain update failed ({})",
                summary.join("; ")
            )));
        }
        Ok(RgbBatchOutcome {
            switched_to_user_preset,
            applied,
            failed,
        })
    }

    pub fn set_rgb_gain(&mut self, r: i32, g: i32, b: i32) -> Result<(), DdcError> {
        let outcome = self.set_rgb_gains_partial(&[
            (RgbChannel::Red, r),
            (RgbChannel::Green, g),
            (RgbChannel::Blue, b),
        ])?;
        if outcome.failed.is_empty() {
            Ok(())
        } else {
            let details: Vec<String> = outcome
                .failed
                .iter()
                .map(|(ch, err)| format!("{ch}: {err}"))
                .collect();
            Err(DdcError::Io(format!(
                "RGB gain partially failed ({})",
                details.join("; ")
            )))
        }
    }

    pub fn set_input_source(
        &mut self,
        caps: Option<&MonitorCapabilities>,
        input_code: u16,
    ) -> Result<(), DdcError> {
        self.set_guarded_raw(caps, VCP_INPUT_SOURCE, input_code)
    }

    pub fn set_scaling_mode(
        &mut self,
        caps: Option<&MonitorCapabilities>,
        scaling_code: u16,
    ) -> Result<(), DdcError> {
        self.set_guarded_raw(caps, VCP_SCALING_MODE, scaling_code)
    }

    pub fn set_volume(&mut self, percent: i32) -> Result<(), DdcError> {
        self.set_scaled_percent(VCP_AUDIO_VOLUME, percent, false)
    }

    pub fn set_mute(&mut self, muted: bool) -> Result<(), DdcError> {
        self.set_raw_if_needed(VCP_AUDIO_MUTE, if muted { 1 } else { 2 })
    }

    pub fn set_standby(&mut self, caps: Option<&MonitorCapabilities>) -> Result<(), DdcError> {
        self.set_guarded_raw(caps, VCP_POWER_MODE, 4)
    }

    pub fn read_capabilities(&mut self) -> Result<MonitorCapabilities, DdcError> {
        let raw = self.transport.read_capabilities_raw()?;
        Ok(parse_mccs_capabilities(&raw))
    }
}

pub fn raw_to_percent(raw: u16, max: u16) -> i32 {
    if max == 0 {
        return 0;
    }
    (((f64::from(raw) / f64::from(max)) * 100.0).round() as i32).clamp(0, 100)
}

pub fn percent_to_raw(percent: i32, max: u16) -> u16 {
    if max == 0 {
        return 0;
    }
    let p = f64::from(percent.clamp(0, 100)) / 100.0;
    (p * f64::from(max)).round().clamp(0.0, f64::from(max)) as u16
}

pub fn build_get_vcp_packet(opcode: u8) -> [u8; 5] {
    let dest = 0x6eu8;
    let src = 0x51u8;
    let len = 0x82u8;
    let cmd = 0x01u8;
    let chk = dest ^ src ^ len ^ cmd ^ opcode;
    [src, len, cmd, opcode, chk]
}

pub fn build_set_vcp_packet(opcode: u8, value: u16) -> [u8; 7] {
    let dest = 0x6eu8;
    let src = 0x51u8;
    let len = 0x84u8;
    let cmd = 0x03u8;
    let hi = (value >> 8) as u8;
    let lo = (value & 0xff) as u8;
    let chk = dest ^ src ^ len ^ cmd ^ opcode ^ hi ^ lo;
    [src, len, cmd, opcode, hi, lo, chk]
}

pub fn build_capabilities_request(offset: u16) -> [u8; 6] {
    let dest = 0x6eu8;
    let src = 0x51u8;
    let len = 0x83u8;
    let cmd = 0xf3u8;
    let hi = (offset >> 8) as u8;
    let lo = (offset & 0xff) as u8;
    let chk = dest ^ src ^ len ^ cmd ^ hi ^ lo;
    [src, len, cmd, hi, lo, chk]
}

/// Normalizes leading alignment quirks (`0x6E 0x6E` double source byte or leading adapter noise).
pub fn normalize_ddc_frame(raw: &[u8]) -> &[u8] {
    let Some(pos) = raw.iter().position(|&b| b == 0x6e) else {
        return raw;
    };
    let mut aligned = &raw[pos..];
    while aligned.len() >= 2 && aligned[0] == 0x6e && aligned[1] == 0x6e {
        aligned = &aligned[1..];
    }
    aligned
}

pub fn parse_vcp_reply(raw_reply: &[u8], expected_opcode: u8) -> Result<VcpValue, DdcError> {
    let reply = normalize_ddc_frame(raw_reply);
    if reply.len() >= 3 && reply[0] == 0x6e && reply[1] == 0x80 && reply[2] == 0xbe {
        return Err(DdcError::NullMessage);
    }
    if reply.len() < 11
        || reply[0] != 0x6e
        || (reply[1] & 0x7f) != 8
        || reply[2] != 0x02
        || reply[4] != expected_opcode
    {
        return Err(DdcError::InvalidFrame);
    }
    let checksum = reply[..10].iter().fold(0x50u8, |acc, &b| acc ^ b);
    if checksum != reply[10] {
        return Err(DdcError::ChecksumMismatch);
    }
    if reply[3] != 0x00 {
        return Err(DdcError::Unsupported(reply[3]));
    }
    let max = ((reply[6] as u16) << 8) | (reply[7] as u16);
    let current = ((reply[8] as u16) << 8) | (reply[9] as u16);
    Ok(VcpValue { max, current })
}

pub fn parse_capabilities_reply(raw_reply: &[u8]) -> Result<(u16, &[u8]), DdcError> {
    let reply = normalize_ddc_frame(raw_reply);
    if reply.len() >= 3 && reply[0] == 0x6e && reply[1] == 0x80 && reply[2] == 0xbe {
        return Err(DdcError::NullMessage);
    }
    if reply.len() < 6 || reply[0] != 0x6e {
        return Err(DdcError::InvalidFrame);
    }
    let payload_len = (reply[1] & 0x7f) as usize;
    if payload_len < 3 || payload_len + 3 > reply.len() || reply[2] != 0xe3 {
        return Err(DdcError::InvalidFrame);
    }
    let msg_len = payload_len + 3;
    let checksum = reply[..msg_len - 1].iter().fold(0x50u8, |acc, &b| acc ^ b);
    if checksum != reply[msg_len - 1] {
        return Err(DdcError::ChecksumMismatch);
    }
    let offset = u16::from_be_bytes([reply[3], reply[4]]);
    Ok((offset, &reply[5..msg_len - 1]))
}

pub fn read_capabilities_with<F>(mut fetch_fragment: F) -> Result<String, DdcError>
where
    F: FnMut(u16) -> Result<(u16, Vec<u8>), DdcError>,
{
    let mut offset = 0u16;
    let mut out = Vec::new();
    for _ in 0..MAX_CAPABILITIES_READS {
        match fetch_fragment(offset) {
            Ok((resp_offset, data)) => {
                if resp_offset != offset {
                    return Err(DdcError::InvalidFrame);
                }
                if data.is_empty() {
                    break;
                }
                let clean = match data.iter().position(|&b| b == 0) {
                    Some(nul) => &data[..nul],
                    None => data.as_slice(),
                };
                out.extend_from_slice(clean);
                if clean.len() < data.len() {
                    break;
                }
                let next_offset = offset.saturating_add(data.len() as u16);
                if next_offset == offset {
                    break;
                }
                offset = next_offset;
            }
            Err(_) if !out.is_empty() && has_balanced_parens(&out) => break,
            Err(e) => return Err(e),
        }
    }
    let text = String::from_utf8_lossy(&out).trim().to_string();
    if text.is_empty() {
        return Err(DdcError::InvalidFrame);
    }
    Ok(text)
}

fn has_balanced_parens(bytes: &[u8]) -> bool {
    let mut depth = 0usize;
    let mut saw_open = false;
    for &b in bytes {
        match b {
            b'(' => {
                saw_open = true;
                depth += 1;
            }
            b')' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    saw_open && depth == 0
}
