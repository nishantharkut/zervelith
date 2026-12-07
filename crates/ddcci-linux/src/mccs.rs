pub const VCP_BRIGHTNESS: u8 = 0x10;
pub const VCP_CONTRAST: u8 = 0x12;
pub const VCP_COLOR_PRESET: u8 = 0x14;
pub const VCP_GAIN_R: u8 = 0x16;
pub const VCP_GAIN_G: u8 = 0x18;
pub const VCP_GAIN_B: u8 = 0x1a;
pub const VCP_INPUT_SOURCE: u8 = 0x60;
pub const VCP_AUDIO_VOLUME: u8 = 0x62;
pub const VCP_SCALING_MODE: u8 = 0x86;
pub const VCP_AUDIO_MUTE: u8 = 0x8d;
pub const VCP_POWER_MODE: u8 = 0xd6;

/// Parsed VESA MCCS `0xF3` capabilities discovered for an external monitor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MonitorCapabilities {
    pub raw: String,
    pub model_name: Option<String>,
    pub mccs_version: Option<String>,
    pub supported_vcp: Vec<u8>,
    pub color_presets: Vec<(u16, String)>,
    pub input_sources: Vec<(u16, String)>,
    pub scaling_modes: Vec<(u16, String)>,
    pub power_modes: Vec<u16>,
    pub supports_audio: bool,
    pub partial_or_missing_caps: bool,
}

impl MonitorCapabilities {
    /// Checks whether a discrete/high-impact VCP feature (`0x60`, `0x86`, `0xD6`) was explicitly reported.
    pub fn supports_vcp(&self, opcode: u8) -> bool {
        self.supported_vcp.contains(&opcode)
    }

    /// Validates that a discrete value is permitted by advertised capabilities for `opcode`.
    pub fn supports_discrete_value(&self, opcode: u8, value: u16) -> bool {
        if self.partial_or_missing_caps || !self.supports_vcp(opcode) {
            return false;
        }
        match opcode {
            VCP_INPUT_SOURCE => {
                !self.input_sources.is_empty()
                    && self.input_sources.iter().any(|(code, _)| *code == value)
            }
            VCP_SCALING_MODE => {
                self.scaling_modes.is_empty()
                    || self.scaling_modes.iter().any(|(code, _)| *code == value)
            }
            VCP_POWER_MODE => self.power_modes.is_empty() || self.power_modes.contains(&value),
            VCP_COLOR_PRESET => {
                self.color_presets.is_empty()
                    || self.color_presets.iter().any(|(code, _)| *code == value)
            }
            _ => true,
        }
    }
}

pub fn mccs_color_preset_name(code: u16) -> String {
    match code {
        0x01 => "sRGB".into(),
        0x02 => "Display Native".into(),
        0x03 => "4000K".into(),
        0x04 => "5000K".into(),
        0x05 => "6500K".into(),
        0x06 => "7500K".into(),
        0x07 => "8200K".into(),
        0x08 => "9300K".into(),
        0x09 => "10000K".into(),
        0x0a => "11500K".into(),
        0x0b => "User 1".into(),
        0x0c => "User 2".into(),
        0x0d => "User 3".into(),
        _ => format!("Preset 0x{code:02X}"),
    }
}

pub fn mccs_input_source_name(code: u16) -> String {
    match code {
        0x01 => "VGA-1".into(),
        0x02 => "VGA-2".into(),
        0x03 => "DVI-1".into(),
        0x04 => "DVI-2".into(),
        0x05 => "Composite-1".into(),
        0x06 => "Composite-2".into(),
        0x07 => "S-Video-1".into(),
        0x08 => "S-Video-2".into(),
        0x09 => "Tuner-1".into(),
        0x0a => "Tuner-2".into(),
        0x0b => "Tuner-3".into(),
        0x0c => "Component-1".into(),
        0x0d => "Component-2".into(),
        0x0e => "Component-3".into(),
        0x0f => "DisplayPort-1".into(),
        0x10 => "DisplayPort-2".into(),
        0x11 => "HDMI-1".into(),
        0x12 => "HDMI-2".into(),
        0x1b => "USB-C".into(),
        _ => format!("Input 0x{code:02X}"),
    }
}

pub fn mccs_scaling_mode_name(code: u16) -> String {
    match code {
        0x01 => "No scaling".into(),
        0x02 => "Max image, keep aspect".into(),
        0x03 => "Max vertical, keep aspect".into(),
        0x04 => "Max horizontal, keep aspect".into(),
        0x05 => "Max vertical (stretch)".into(),
        0x06 => "Max horizontal (stretch)".into(),
        0x07 => "Linear horizontal stretch".into(),
        0x08 => "Linear H/V stretch".into(),
        0x09 => "Squeeze mode".into(),
        0x0a => "Non-linear expansion".into(),
        _ => format!("Scaling 0x{code:02X}"),
    }
}

/// Parses a VESA MCCS capabilities string (`vcp(...)`), handling both standard spaced hex lists
/// and real-world vendor quirks (LG unspaced hex runs `0203(10 00)0405...` and ASUS unparenthesized `model LCDPB287`).
pub fn parse_mccs_capabilities(raw: &str) -> MonitorCapabilities {
    let mut caps = MonitorCapabilities {
        raw: raw.to_string(),
        ..Default::default()
    };
    caps.model_name = extract_section(raw, "model").map(str::to_string);
    caps.mccs_version = extract_section(raw, "mccs_ver").map(str::to_string);

    let Some(vcp_body) = extract_section(raw, "vcp") else {
        caps.partial_or_missing_caps = true;
        return caps;
    };
    parse_vcp_body(vcp_body, &mut caps);
    if caps.supported_vcp.is_empty() {
        caps.partial_or_missing_caps = true;
    }
    caps.supports_audio = caps.supported_vcp.contains(&VCP_AUDIO_VOLUME);
    caps
}

fn extract_section<'a>(raw: &'a str, target_key: &str) -> Option<&'a str> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let key = &raw[start..i];
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && bytes[i] == b'(' {
                i += 1;
                let body_start = i;
                let mut inner_depth = 1usize;
                while i < len && inner_depth > 0 {
                    match bytes[i] {
                        b'(' => inner_depth += 1,
                        b')' => inner_depth -= 1,
                        _ => {}
                    }
                    if inner_depth > 0 {
                        i += 1;
                    }
                }
                if key.eq_ignore_ascii_case(target_key) {
                    return Some(&raw[body_start..i]);
                }
                if i < len && bytes[i] == b')' {
                    i += 1;
                }
            } else if !key.eq_ignore_ascii_case("vcp") {
                // Handle vendor quirks like `model LCDPB287` missing outer parens.
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b')' {
                    i += 1;
                }
                if key.eq_ignore_ascii_case(target_key) && val_start < i {
                    return Some(&raw[val_start..i]);
                }
            }
            continue;
        }
        i += 1;
    }
    None
}

fn parse_vcp_body(body: &str, caps: &mut MonitorCapabilities) {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut last_feature: Option<u8> = None;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'(' {
            i += 1;
            let list_start = i;
            let mut inner = 1usize;
            while i < len && inner > 0 {
                match bytes[i] {
                    b'(' => inner += 1,
                    b')' => inner -= 1,
                    _ => {}
                }
                if inner > 0 {
                    i += 1;
                }
            }
            let inner_text = &body[list_start..i];
            if i < len && bytes[i] == b')' {
                i += 1;
            }
            if let Some(feature) = last_feature.take() {
                parse_discrete_values(feature, inner_text, caps);
            }
            continue;
        }
        if b == b')' {
            last_feature = None;
            i += 1;
            continue;
        }
        let start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'(' && bytes[i] != b')' {
            i += 1;
        }
        if let Some(tok) = body.get(start..i) {
            if let Some(last) = push_vcp_tokens(tok, &mut caps.supported_vcp) {
                last_feature = Some(last);
                continue;
            }
        }
        last_feature = None;
    }
}

fn push_vcp_tokens(tok: &str, dest: &mut Vec<u8>) -> Option<u8> {
    if (1..=2).contains(&tok.len()) {
        let code = u8::from_str_radix(tok, 16).ok()?;
        if !dest.contains(&code) {
            dest.push(code);
        }
        return Some(code);
    }
    // Real LG / Samsung monitors sometimes omit spaces between 2-hex-digit VCP opcodes: `0203(10 00)0405...`.
    if tok.len() >= 4 && tok.len().is_multiple_of(2) && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut last = None;
        for chunk in tok.as_bytes().chunks_exact(2) {
            let Ok(pair) = std::str::from_utf8(chunk) else {
                continue;
            };
            if let Ok(code) = u8::from_str_radix(pair, 16) {
                if !dest.contains(&code) {
                    dest.push(code);
                }
                last = Some(code);
            }
        }
        return last;
    }
    None
}

fn parse_discrete_values(feature: u8, inner_text: &str, caps: &mut MonitorCapabilities) {
    let mut push_val = |val: u16| match feature {
        VCP_COLOR_PRESET => {
            if !caps.color_presets.iter().any(|(c, _)| *c == val) {
                caps.color_presets.push((val, mccs_color_preset_name(val)));
            }
        }
        VCP_INPUT_SOURCE => {
            if !caps.input_sources.iter().any(|(c, _)| *c == val) {
                caps.input_sources.push((val, mccs_input_source_name(val)));
            }
        }
        VCP_SCALING_MODE => {
            if !caps.scaling_modes.iter().any(|(c, _)| *c == val) {
                caps.scaling_modes.push((val, mccs_scaling_mode_name(val)));
            }
        }
        VCP_POWER_MODE => {
            if !caps.power_modes.contains(&val) {
                caps.power_modes.push(val);
            }
        }
        _ => {}
    };

    for tok in inner_text.split(|c: char| c.is_ascii_whitespace() || c == '(' || c == ')') {
        if tok.is_empty() {
            continue;
        }
        if tok.len() <= 2 {
            if let Ok(val) = u16::from_str_radix(tok, 16) {
                push_val(val);
            }
        } else if tok.len() % 2 == 0 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
            // LG Ultra HD emits `60(3033 04)`; standard VCP 0x14/0x60/0x86/0xD6 SL codes are 1-byte pairs.
            if matches!(
                feature,
                VCP_COLOR_PRESET | VCP_INPUT_SOURCE | VCP_SCALING_MODE | VCP_POWER_MODE
            ) {
                for chunk in tok.as_bytes().chunks_exact(2) {
                    if let Ok(pair) = std::str::from_utf8(chunk) {
                        if let Ok(val) = u16::from_str_radix(pair, 16) {
                            push_val(val);
                        }
                    }
                }
            }
        }
    }
}
