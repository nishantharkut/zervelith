use std::collections::HashSet;
use std::fs;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};

const I2C_SLAVE: libc::c_ulong = 0x0703;
const EDID_ADDR: libc::c_ulong = 0x50;

/// Decoded 128-byte EDID identity summary for monitor matching and disambiguation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct EdidSummary {
    pub vendor: String,
    pub product_code: u16,
    pub serial_binary: u32,
    pub model: String,
    pub serial: String,
}

impl EdidSummary {
    /// Parses a 128-byte VESA EDID block header, PNP manufacturer ID, product code, serials, and model descriptor.
    pub fn from_bytes(edid: &[u8; 128]) -> Option<Self> {
        if edid[..8] != [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00] {
            return None;
        }
        let raw_mfg = u16::from_be_bytes([edid[8], edid[9]]);
        let ch = |shift: u8| -> char {
            let v = ((raw_mfg >> shift) & 0x1f) as u8;
            if (1..=26).contains(&v) {
                (b'A' + v - 1) as char
            } else {
                '?'
            }
        };
        let vendor = format!("{}{}{}", ch(10), ch(5), ch(0));
        let product_code = u16::from_le_bytes([edid[10], edid[11]]);
        let serial_binary = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);

        let mut model = String::new();
        let mut serial = String::new();
        for start in [54, 72, 90, 108] {
            let block = &edid[start..start + 18];
            if block[0] == 0 && block[1] == 0 && block[2] == 0 {
                let text = String::from_utf8_lossy(&block[5..18])
                    .trim_end_matches(['\n', '\r', ' ', '\0'])
                    .trim()
                    .to_string();
                if block[3] == 0xfc && model.is_empty() {
                    model = text;
                } else if block[3] == 0xff && serial.is_empty() {
                    serial = text;
                }
            }
        }
        Some(Self {
            vendor,
            product_code,
            serial_binary,
            model,
            serial,
        })
    }

    /// Semantic EDID comparison ignoring mutable extension/display flags (e.g. DP phantom byte 24).
    pub fn matches_semantic(&self, other: &Self) -> bool {
        if !self.vendor.eq_ignore_ascii_case(&other.vendor) {
            return false;
        }
        if self.product_code != 0
            && other.product_code != 0
            && self.product_code != other.product_code
        {
            return false;
        }
        if !self.model.is_empty()
            && !other.model.is_empty()
            && !self.model.eq_ignore_ascii_case(&other.model)
            && !self.model.contains(&other.model)
            && !other.model.contains(&self.model)
        {
            return false;
        }
        if !self.serial.is_empty() && !other.serial.is_empty() && self.serial != other.serial {
            return false;
        }
        if self.serial_binary != 0
            && other.serial_binary != 0
            && self.serial_binary != other.serial_binary
        {
            return false;
        }
        true
    }

    /// Strict physical identity check requiring product code and serial fields to match when known.
    pub fn matches_strict(&self, other: &Self) -> bool {
        self.matches_semantic(other)
            && self.product_code == other.product_code
            && self.serial_binary == other.serial_binary
            && self.serial == other.serial
    }

    /// Returns `true` when either text serial or binary EDID serial identifies a unit within a model line.
    pub fn has_distinguishing_serial(&self) -> bool {
        !self.serial.is_empty() || self.serial_binary != 0
    }

    /// Encodes a 128-byte raw EDID block as a 256-character lowercase hex string (`ddcutil --edid`).
    pub fn encode_hex(bytes: &[u8; 128]) -> String {
        let mut out = String::with_capacity(256);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    /// Returns a combined EDID ID string (`VEN0xPROD`, e.g. `DEL41D9`) useful for monitor quirk tables.
    pub fn pnp_product_id(&self) -> String {
        format!(
            "{}{:04X}",
            self.vendor.to_ascii_uppercase(),
            self.product_code
        )
    }

    /// Privacy-sanitized display identifier omitting serial numbers.
    pub fn redacted_label(&self) -> String {
        let model = if self.model.is_empty() {
            format!("0x{:04X}", self.product_code)
        } else {
            self.model.clone()
        };
        format!("{} {}", self.vendor, model).trim().to_string()
    }
}

/// Hint fields from compositor / topology discovery used to match an EDID safely.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct MonitorHint {
    pub vendor: String,
    pub model: String,
    pub serial: String,
    pub product_code: u16,
    pub serial_binary: u32,
}

impl MonitorHint {
    pub fn from_edid(edid: &EdidSummary) -> Self {
        Self {
            vendor: edid.vendor.clone(),
            model: edid.model.clone(),
            serial: edid.serial.clone(),
            product_code: edid.product_code,
            serial_binary: edid.serial_binary,
        }
    }

    pub fn matches_edid(&self, edid: &EdidSummary) -> bool {
        if self.vendor.is_empty() || !edid.vendor.eq_ignore_ascii_case(&self.vendor) {
            return false;
        }
        let model_matches = self.model.is_empty()
            || edid.model.eq_ignore_ascii_case(&self.model)
            || edid.model.contains(&self.model)
            || (!edid.model.is_empty() && self.model.contains(&edid.model));
        if !model_matches {
            return false;
        }
        if self.product_code != 0
            && edid.product_code != 0
            && self.product_code != edid.product_code
        {
            return false;
        }
        if !self.serial.is_empty() && edid.serial != self.serial {
            return false;
        }
        if self.serial_binary != 0
            && edid.serial_binary != 0
            && self.serial_binary != edid.serial_binary
        {
            return false;
        }
        true
    }
}

/// Validates that an un-reprobed cached `(edid, hint)` matches live EDID identity semantically.
pub fn cached_edid_valid(
    actual: Option<&EdidSummary>,
    cached: &EdidSummary,
    hint: Option<&MonitorHint>,
) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    actual.matches_semantic(cached) && hint.is_none_or(|h| h.matches_edid(actual))
}

/// Reads the 128-byte base EDID over I2C slave `0x50` from an already-open `/dev/i2c-N` fd.
pub fn read_edid_over_i2c(fd: RawFd) -> Option<EdidSummary> {
    unsafe {
        if libc::ioctl(fd, I2C_SLAVE, EDID_ADDR) < 0 {
            return None;
        }
    }
    let offset = [0x00u8];
    let w = unsafe { libc::write(fd, offset.as_ptr() as *const libc::c_void, offset.len()) };
    if w != 1 {
        return None;
    }
    let mut edid = [0u8; 128];
    let r = unsafe { libc::read(fd, edid.as_mut_ptr() as *mut libc::c_void, edid.len()) };
    if r != 128 {
        return None;
    }
    EdidSummary::from_bytes(&edid)
}

/// Checks whether a compositor connector name (e.g. `HDMI-1`, `DVI-1`) matches a DRM suffix (`HDMI-A-1`).
pub fn connector_matches_drm(compositor_conn: &str, drm_suffix: &str) -> bool {
    if drm_suffix.eq_ignore_ascii_case(compositor_conn) {
        return true;
    }
    if let Some(num) = compositor_conn.strip_prefix("HDMI-") {
        return drm_suffix.eq_ignore_ascii_case(&format!("HDMI-A-{num}"));
    }
    if let Some(num) = compositor_conn.strip_prefix("DVI-") {
        return drm_suffix.eq_ignore_ascii_case(&format!("DVI-D-{num}"))
            || drm_suffix.eq_ignore_ascii_case(&format!("DVI-I-{num}"))
            || drm_suffix.eq_ignore_ascii_case(&format!("DVI-A-{num}"));
    }
    false
}

/// Resolves `/sys/class/drm/card*-<CONNECTOR>`, ranking active connected DRM connectors above disconnected phantom entries.
pub fn find_drm_connector_dir_in(drm_root: &Path, connector: &str) -> Option<PathBuf> {
    find_drm_target_dir(drm_root, connector, None)
}

pub(crate) fn find_drm_target_dir(
    drm_root: &Path,
    connector: &str,
    drm_device: Option<&str>,
) -> Option<PathBuf> {
    let mut candidates: Vec<(u8, PathBuf)> = Vec::new();
    for entry in fs::read_dir(drm_root).ok()?.flatten() {
        let path = entry.path();
        let Some(name_str) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some((card, suffix)) = name_str.split_once('-') else {
            continue;
        };
        if drm_device.is_some_and(|expected| expected != card)
            || !connector_matches_drm(connector, suffix)
        {
            continue;
        }
        let status = read_trimmed(&path.join("status"));
        let enabled = read_trimmed(&path.join("enabled"));
        let rank = match (status.as_deref(), enabled.as_deref()) {
            (Some("connected"), Some("enabled")) => 0,
            (Some("connected"), _) => 1,
            (Some("disconnected"), _) => 4,
            _ => 2,
        };
        if rank < 4 {
            candidates.push((rank, path));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut candidates = candidates.into_iter();
    let (best_rank, path) = candidates.next()?;
    if candidates.next().is_some_and(|(rank, _)| rank == best_rank) {
        return None;
    }
    Some(path)
}

pub fn drm_bus_for_connector(connector: &str) -> Option<u8> {
    drm_bus_for_connector_in(Path::new("/sys/class/drm"), connector)
}

pub fn drm_bus_for_connector_in(drm_root: &Path, connector: &str) -> Option<u8> {
    let dir = find_drm_connector_dir_in(drm_root, connector)?;
    drm_bus_for_dir(&dir)
}

pub(crate) fn drm_bus_for_dir(dir: &Path) -> Option<u8> {
    let link = fs::read_link(dir.join("ddc")).ok()?;
    let leaf = Path::new(&link).file_name()?.to_str()?;
    leaf.strip_prefix("i2c-")?.parse::<u8>().ok()
}

pub fn drm_card_for_connector(connector: &str) -> Option<String> {
    drm_card_for_connector_in(Path::new("/sys/class/drm"), connector)
}

pub fn drm_card_for_connector_in(drm_root: &Path, connector: &str) -> Option<String> {
    let dir = find_drm_connector_dir_in(drm_root, connector)?;
    let leaf = dir.file_name()?.to_str()?;
    let (card, _) = leaf.split_once('-')?;
    Some(card.to_string())
}

pub fn drm_edid_bytes_for_connector(connector: &str) -> Option<[u8; 128]> {
    drm_edid_bytes_for_connector_in(Path::new("/sys/class/drm"), connector)
}

pub fn drm_edid_bytes_for_connector_in(drm_root: &Path, connector: &str) -> Option<[u8; 128]> {
    let dir = find_drm_connector_dir_in(drm_root, connector)?;
    drm_edid_bytes_for_dir(&dir)
}

pub(crate) fn drm_edid_bytes_for_dir(dir: &Path) -> Option<[u8; 128]> {
    let bytes = fs::read(dir.join("edid")).ok()?;
    bytes.get(..128)?.try_into().ok()
}

pub fn drm_edid_for_connector(connector: &str) -> Option<EdidSummary> {
    drm_edid_for_connector_in(Path::new("/sys/class/drm"), connector)
}

pub fn drm_edid_for_connector_in(drm_root: &Path, connector: &str) -> Option<EdidSummary> {
    let block = drm_edid_bytes_for_connector_in(drm_root, connector)?;
    EdidSummary::from_bytes(&block)
}

/// Returns `false` only when DRM explicitly reports DPMS Standby/Suspend/Off for this connector.
pub fn drm_connector_dpms_on(connector: &str) -> bool {
    drm_connector_dpms_on_in(Path::new("/sys/class/drm"), connector)
}

pub fn drm_connector_dpms_on_in(drm_root: &Path, connector: &str) -> bool {
    let Some(dir) = find_drm_connector_dir_in(drm_root, connector) else {
        return true;
    };
    !matches!(
        read_trimmed(&dir.join("dpms")).as_deref(),
        Some("Standby" | "Suspend" | "Off")
    )
}

/// Enumerates likely GPU display `/dev/i2c-N` buses without waking a suspended (D3cold) GPU.
pub fn candidate_i2c_buses() -> Vec<u8> {
    candidate_i2c_buses_in(Path::new("/sys/class/i2c-dev"), Path::new("/sys/class/drm"))
}

pub fn candidate_i2c_buses_in(i2c_dev_root: &Path, drm_root: &Path) -> Vec<u8> {
    let Ok(entries) = fs::read_dir(i2c_dev_root) else {
        return Vec::new();
    };
    let suspended_cards = suspended_disconnected_drm_cards(drm_root);

    let mut preferred = Vec::new();
    let mut secondary_nvidia = Vec::new();

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(bus_name) = name.to_str() else {
            continue;
        };
        let Some(num) = bus_name
            .strip_prefix("i2c-")
            .and_then(|s| s.parse::<u8>().ok())
        else {
            continue;
        };
        let sys = entry.path();
        let adapter = fs::read_to_string(sys.join("name")).unwrap_or_default();
        let dev_path = fs::canonicalize(sys.join("device"))
            .unwrap_or_else(|_| sys.join("device"))
            .to_string_lossy()
            .into_owned();

        // Skip internal laptop eDP/LVDS panels and non-display motherboard adapters.
        if dev_path.contains("-eDP-") || dev_path.contains("-LVDS-") {
            continue;
        }
        let lower = adapter.to_ascii_lowercase();
        if lower.contains("smbus")
            || lower.contains("piix4")
            || lower.contains("i801")
            || lower.contains("spd")
            || lower.contains("tpm")
            || lower.contains("ucsi")
        {
            continue;
        }
        if is_under_suspended_card(&sys, &dev_path, &suspended_cards) {
            continue;
        }

        if lower.contains("amdgpu")
            || lower.contains("i915")
            || lower.contains("xe")
            || lower.contains("radeon")
            || lower.contains("nouveau")
            || dev_path.contains("/drm/")
        {
            preferred.push(num);
        } else if lower.contains("nvidia") {
            secondary_nvidia.push(num);
        }
    }

    preferred.sort_unstable();
    secondary_nvidia.sort_unstable();
    // Probe awake iGPU/DRM adapters first so idle systems never touch dGPU I2C unnecessarily.
    preferred.extend(secondary_nvidia);
    preferred
}

fn suspended_disconnected_drm_cards(drm_root: &Path) -> HashSet<String> {
    let mut result = HashSet::new();
    let Ok(entries) = fs::read_dir(drm_root) else {
        return result;
    };
    let entries: Vec<_> = entries.flatten().collect();

    for entry in &entries {
        let name = entry.file_name();
        let Some(card) = name.to_str() else { continue };
        let Some(num) = card.strip_prefix("card") else {
            continue;
        };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let status = read_trimmed(&entry.path().join("device/power/runtime_status"));
        if status.as_deref() != Some("suspended") {
            continue;
        }
        let prefix = format!("{card}-");
        let any_connected = entries.iter().any(|conn| {
            let cname = conn.file_name();
            cname.to_str().is_some_and(|n| n.starts_with(&prefix))
                && read_trimmed(&conn.path().join("status")).as_deref() == Some("connected")
        });
        if !any_connected {
            result.insert(card.to_string());
        }
    }
    result
}

fn is_under_suspended_card(
    i2c_sys_dir: &Path,
    dev_path: &str,
    suspended_cards: &HashSet<String>,
) -> bool {
    if suspended_cards.is_empty() {
        return false;
    }
    for card in suspended_cards {
        if dev_path.contains(&format!("/{card}")) || dev_path.contains(&format!("/{card}-")) {
            return true;
        }
        if let Ok(entries) = fs::read_dir(i2c_sys_dir.join("device/drm")) {
            for e in entries.flatten() {
                if e.file_name().to_str() == Some(card.as_str()) {
                    return true;
                }
            }
        }
    }
    false
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}
