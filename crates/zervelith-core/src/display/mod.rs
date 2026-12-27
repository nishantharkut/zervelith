pub mod audio;
pub mod backlight;
pub mod drm_fallback;
pub mod kscreen;
pub mod mutter;
pub(crate) mod tool;
pub mod topology;
pub mod wlroots;
pub mod x11;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use ddcci_linux::{
    diagnose_connector_in, drm_bus_for_connector, drm_card_for_connector, drm_edid_for_connector,
    has_ddcutil, parse_mccs_capabilities, DdcError, DdcTransport, DdcutilCliTransport, EdidSummary,
    LinuxI2cTransport, MccsMonitor, MonitorHint, RgbBatchOutcome, VCP_AUDIO_MUTE, VCP_AUDIO_VOLUME,
    VCP_COLOR_PRESET, VCP_CONTRAST, VCP_GAIN_B, VCP_GAIN_G, VCP_GAIN_R, VCP_INPUT_SOURCE,
    VCP_POWER_MODE, VCP_SCALING_MODE,
};
use zbus::blocking::{connection::Builder, Connection};
use zbus::{Error, Result};

pub use tool::change_result_is_unknown;

use audio::{
    read_os_audio_volume, set_os_audio_mute, set_os_audio_volume, SAFE_UNMUTE_FLOOR_PERCENT,
};
use backlight::{discover_backlight_for, set_backlight_via_logind};
use drm_fallback::DrmFallbackBackend;
use kscreen::KScreenBackend;
use mutter::MutterBackend;
use topology::{DisplayApplyStatus, Orientation, TopologyBackend, TopologySnapshot};
use wlroots::WlrootsBackend;
use x11::XrandrBackend;

pub use ddcci_linux::{
    DdcAccessStatus, EdidSummary as DisplayEdidSummary, MonitorCapabilities,
    MonitorHint as DisplayMonitorHint, RgbBatchOutcome as DisplayRgbBatchOutcome, RgbChannel,
    RgbChannel as DisplayRgbChannel,
};
pub use topology::{
    DisplayApplyStatus as TopologyApplyStatus, Orientation as DisplayOrientation, TopologyMode,
    TopologyMonitor,
};

/// Verified physical monitor identity pinning display actions across reconnects and swaps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct DisplayTarget {
    pub connector: String,
    pub drm_device: Option<String>,
    pub revision: u64,
    pub edid: Option<EdidSummary>,
}

impl DisplayTarget {
    pub fn hint(&self) -> Option<MonitorHint> {
        self.edid.as_ref().map(MonitorHint::from_edid)
    }

    pub fn display_label(&self) -> String {
        match &self.edid {
            Some(edid) if !edid.redacted_label().is_empty() => {
                format!("{} ({})", edid.redacted_label(), self.connector)
            }
            _ => self.connector.clone(),
        }
    }

    pub fn matches_identity(
        &self,
        connector: &str,
        drm_device: Option<&str>,
        live_edid: Option<&EdidSummary>,
    ) -> bool {
        if !self.connector.eq_ignore_ascii_case(connector) {
            return false;
        }
        if let Some(expected_drm) = self.drm_device.as_deref() {
            if drm_device != Some(expected_drm) {
                return false;
            }
        }
        match (&self.edid, live_edid) {
            (Some(exp), Some(act)) => exp.matches_strict(act),
            (Some(_), None) => false,
            (None, _) => true,
        }
    }
}

/// Outcome of a discrete VCP write that may interrupt DDC/CI communication (e.g. input/standby).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VcpWriteStatus {
    Verified,
    AcceptedUnverified { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedAttachment {
    connector: String,
    drm_device: Option<String>,
    edid: Option<EdidSummary>,
    revision: u64,
}

/// Tracks stable monitor attachment revisions, bumping on reconnect, swap, or invalidation.
#[derive(Debug, Default)]
pub struct AttachmentTracker {
    next_revision: u64,
    active: HashMap<String, TrackedAttachment>,
}

impl AttachmentTracker {
    fn key(connector: &str) -> String {
        connector.to_ascii_lowercase()
    }

    /// Synchronizes active external monitors, keeping revisions steady on unchanged polls.
    pub fn sync_externals(&mut self, externals: &TopologySnapshot) -> Vec<u64> {
        let mut seen = HashSet::with_capacity(externals.externals.len());
        let mut revisions = Vec::with_capacity(externals.externals.len());
        for mon in &externals.externals {
            let key = Self::key(&mon.connector);
            seen.insert(key);
            let edid = non_empty_edid_from_hint(&mon.hint);
            let rev = self.observe(&mon.connector, mon.drm_device.as_deref(), edid.as_ref());
            revisions.push(rev);
        }
        self.active.retain(|k, _| seen.contains(k));
        revisions
    }

    pub fn observe(
        &mut self,
        connector: &str,
        drm_device: Option<&str>,
        edid: Option<&EdidSummary>,
    ) -> u64 {
        let key = Self::key(connector);
        if let Some(prev) = self.active.get(&key) {
            let drm_same = prev.drm_device.as_deref() == drm_device;
            let edid_same = match (&prev.edid, edid) {
                (Some(a), Some(b)) => a.matches_strict(b),
                (None, None) => true,
                _ => false,
            };
            if drm_same && edid_same {
                return prev.revision;
            }
        }
        self.next_revision += 1;
        let revision = self.next_revision;
        self.active.insert(
            key,
            TrackedAttachment {
                connector: connector.to_string(),
                drm_device: drm_device.map(str::to_string),
                edid: edid.cloned(),
                revision,
            },
        );
        revision
    }

    pub fn invalidate(&mut self, connector: &str) {
        self.active.remove(&Self::key(connector));
    }

    pub fn revision_for(&self, connector: &str) -> Option<u64> {
        self.active.get(&Self::key(connector)).map(|t| t.revision)
    }
}

#[derive(Default, Debug, Clone)]
pub struct DisplaySnapshot {
    pub topology_backend: &'static str,
    pub supports_refresh_switch: bool,
    pub supports_rotation: bool,
    pub builtin_available: bool,
    pub builtin_name: Option<String>,
    pub builtin_brightness: Option<i32>,
    pub builtin_brightness_actual: Option<i32>,
    pub builtin_brightness_note: Option<String>,
    pub builtin_mirror_group: Vec<String>,
    pub builtin_refresh: Option<(i32, i32, i32)>,
    pub builtin_current_mode_id: Option<String>,
    pub builtin_available_modes: Vec<TopologyMode>,
    pub external_available: bool,
    pub external_name: Option<String>,
    pub external_ddc_available: bool,
    pub external_brightness: Option<i32>,
    pub external_refresh: Option<(i32, i32, i32)>,
    pub external_refresh_mid: Option<i32>,
    pub mirrored: bool,
    pub contrast: Option<i32>,
    pub color_preset: Option<i32>,
    pub rgb_gain: Option<(i32, i32, i32)>,
    pub volume: Option<(i32, bool)>,
    pub ddc_audio_supported: bool,
    pub system_audio: Option<(i32, bool)>,
    pub external_displays: Vec<ExternalDisplaySnapshot>,
}

#[derive(Default, Debug, Clone, PartialEq)]
pub struct ExternalDisplaySnapshot {
    pub id: String,
    pub drm_device: Option<String>,
    pub attachment_revision: u64,
    pub name: String,
    pub edid_vendor: String,
    pub edid_model: String,
    pub edid_serial: String,
    pub edid_product_code: u16,
    pub edid_serial_binary: u32,
    pub bus: Option<u8>,
    pub ddc_available: bool,
    pub ddc_status: Option<DdcAccessStatus>,
    pub ddc_audio_supported: Option<bool>,
    pub ddc_volume: Option<(i32, bool)>,
    pub brightness: Option<i32>,
    pub contrast: Option<i32>,
    pub color_preset: Option<u16>,
    pub rgb_gain: Option<(i32, i32, i32)>,
    pub rgb_gain_channels: (Option<i32>, Option<i32>, Option<i32>),
    pub input_source: Option<u16>,
    pub scaling_mode: Option<u16>,
    pub refresh: Option<(i32, i32, i32)>,
    pub refresh_mid: Option<i32>,
    pub orientation: Option<Orientation>,
    pub current_mode_id: Option<String>,
    pub available_modes: Vec<TopologyMode>,
    pub mirror_group: Vec<String>,
    pub capabilities: Option<MonitorCapabilities>,
}

impl ExternalDisplaySnapshot {
    pub fn target(&self) -> DisplayTarget {
        let edid = EdidSummary {
            vendor: self.edid_vendor.clone(),
            product_code: self.edid_product_code,
            serial_binary: self.edid_serial_binary,
            model: self.edid_model.clone(),
            serial: self.edid_serial.clone(),
        };
        let has_id = !edid_is_empty(&edid);
        DisplayTarget {
            connector: self.id.clone(),
            drm_device: self.drm_device.clone(),
            revision: self.attachment_revision,
            edid: has_id.then_some(edid),
        }
    }
}

static DDC_AUDIO_CACHE: Mutex<Vec<(EdidSummary, bool)>> = Mutex::new(Vec::new());
static CAPABILITIES_CACHE: OnceLock<Mutex<HashMap<EdidSummary, MonitorCapabilities>>> =
    OnceLock::new();

fn capabilities_cache() -> &'static Mutex<HashMap<EdidSummary, MonitorCapabilities>> {
    CAPABILITIES_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

enum AnyTransport {
    I2c(LinuxI2cTransport),
    Cli(DdcutilCliTransport),
}

impl DdcTransport for AnyTransport {
    fn read_vcp_raw(&mut self, opcode: u8) -> std::result::Result<ddcci_linux::VcpValue, DdcError> {
        match self {
            Self::I2c(t) => t.read_vcp_raw(opcode),
            Self::Cli(t) => t.read_vcp_raw(opcode),
        }
    }

    fn write_vcp_raw(&mut self, opcode: u8, value: u16) -> std::result::Result<(), DdcError> {
        match self {
            Self::I2c(t) => t.write_vcp_raw(opcode, value),
            Self::Cli(t) => t.write_vcp_raw(opcode, value),
        }
    }

    fn read_capabilities_raw(&mut self) -> std::result::Result<String, DdcError> {
        match self {
            Self::I2c(t) => t.read_capabilities_raw(),
            Self::Cli(t) => t.read_capabilities_raw(),
        }
    }

    fn edid(&self) -> Option<&EdidSummary> {
        match self {
            Self::I2c(t) => t.edid(),
            Self::Cli(t) => t.edid(),
        }
    }
}

/// Cross-compositor display & DDC/CI monitor orchestrator.
pub struct DisplayClient {
    conn: Connection,
    attachments: Mutex<AttachmentTracker>,
}

impl DisplayClient {
    pub fn new() -> Result<Self> {
        Ok(Self {
            conn: Builder::session()?
                .method_timeout(Duration::from_secs(2))
                .build()?,
            attachments: Mutex::new(AttachmentTracker::default()),
        })
    }

    pub fn from_connection(conn: Connection) -> Self {
        Self {
            conn,
            attachments: Mutex::new(AttachmentTracker::default()),
        }
    }

    pub fn snapshot(&self, read_slow_ddc: bool) -> Result<DisplaySnapshot> {
        let topo = self.discover_topology()?;
        let mut out = DisplaySnapshot {
            topology_backend: topo.backend_name,
            supports_refresh_switch: topo.supports_refresh_switch,
            supports_rotation: topo.supports_rotation,
            mirrored: topo.mirrored,
            system_audio: read_os_audio_volume().ok(),
            ..Default::default()
        };

        let builtin_conn = topo.builtin.as_ref().map(|b| b.connector.as_str());
        let mut builtin_name = topo.builtin.as_ref().map(|b| b.display_name.clone());
        let mut builtin_brightness = None;
        let mut builtin_brightness_actual = None;
        let mut builtin_brightness_note = None;

        if let Some(panel) = MutterBackend(&self.conn).read_backlight_panel() {
            builtin_brightness = Some(panel.percent);
            if let Ok(bl) = discover_backlight_for(Some(&panel.connector)) {
                builtin_brightness_actual = bl.actual_percent();
                if (bl.percent() - panel.percent).abs() > 1 {
                    builtin_brightness_note = Some(format!(
                        "Desktop request: {}%. Kernel request: {}%. Hardware output: {}.",
                        panel.percent,
                        bl.percent(),
                        bl.actual_percent()
                            .map_or_else(|| "unavailable".into(), |value| format!("{value}%"))
                    ));
                }
            }
        } else {
            match discover_backlight_for(builtin_conn) {
                Ok(bl) => {
                    builtin_brightness = Some(bl.percent());
                    builtin_brightness_actual = bl.actual_percent();
                    if builtin_name.is_none() {
                        builtin_name = Some("Laptop Display".into());
                    }
                }
                Err(reason) => {
                    if topo.builtin.is_some() {
                        builtin_brightness_note = Some(reason);
                    }
                }
            }
        }

        if topo.builtin.is_some() || builtin_brightness.is_some() {
            out.builtin_available = true;
            out.builtin_name = builtin_name.or_else(|| Some("Laptop Display".into()));
            out.builtin_brightness = builtin_brightness;
            out.builtin_brightness_actual = builtin_brightness_actual;
            out.builtin_brightness_note = builtin_brightness_note;
            if let Some(b) = &topo.builtin {
                out.builtin_mirror_group = b.mirror_group.clone();
                out.builtin_current_mode_id = b.current_mode_id.clone();
                out.builtin_available_modes = b.refresh_modes.clone();
                if let (Some(c), Some(l), Some(h)) = (b.current_hz, b.low_hz, b.high_hz) {
                    out.builtin_refresh = Some((c, l, h));
                }
            }
        }

        if let Some(ext) = topo.primary_external() {
            out.external_available = true;
            out.external_name = Some(ext.display_name.clone());
            if let (Some(c), Some(l), Some(h)) = (ext.current_hz, ext.low_hz, ext.high_hz) {
                out.external_refresh = Some((c, l, h));
            }
            out.external_refresh_mid = ext.mid_hz;
        }

        let revisions = self
            .attachments
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sync_externals(&topo);

        let mut external_displays: Vec<ExternalDisplaySnapshot> = topo
            .externals
            .iter()
            .zip(revisions)
            .map(|(ext, revision)| ExternalDisplaySnapshot {
                id: ext.connector.clone(),
                drm_device: ext.drm_device.clone(),
                attachment_revision: revision,
                name: ext.display_name.clone(),
                edid_vendor: ext.hint.vendor.clone(),
                edid_model: ext.hint.model.clone(),
                edid_serial: ext.hint.serial.clone(),
                edid_product_code: ext.hint.product_code,
                edid_serial_binary: ext.hint.serial_binary,
                refresh: match (ext.current_hz, ext.low_hz, ext.high_hz) {
                    (Some(c), Some(l), Some(h)) => Some((c, l, h)),
                    _ => None,
                },
                refresh_mid: ext.mid_hz,
                orientation: ext.orientation,
                current_mode_id: ext.current_mode_id.clone(),
                available_modes: ext.refresh_modes.clone(),
                mirror_group: ext.mirror_group.clone(),
                ..Default::default()
            })
            .collect();

        if !read_slow_ddc {
            for ext_snap in &mut external_displays {
                let key = edid_from_snapshot(ext_snap);
                ext_snap.capabilities = get_cached_capabilities(&key);
            }
        } else if !external_displays.is_empty() {
            for (ext, ext_snap) in topo.externals.iter().zip(external_displays.iter_mut()) {
                let access = diagnose_connector_in(
                    Path::new("/sys/class/drm"),
                    Path::new("/sys/class/i2c-dev"),
                    Path::new("/dev"),
                    Some(&ext.connector),
                );
                ext_snap.ddc_status = Some(access.clone());

                if let Ok((mut mon, bus)) = self.open_monitor_for(
                    Some(&ext.connector),
                    ext.drm_device.as_deref(),
                    Some(&ext.hint),
                    false,
                ) {
                    ext_snap.bus = bus;
                    ext_snap.ddc_available = true;
                    let edid_key = mon
                        .transport()
                        .edid()
                        .cloned()
                        .unwrap_or_else(|| edid_from_snapshot(ext_snap));
                    ext_snap.ddc_status = Some(DdcAccessStatus::Available {
                        bus: bus.unwrap_or(0),
                        edid: Some(edid_key.clone()),
                    });
                    ext_snap.capabilities = get_or_fetch_capabilities(&edid_key, || {
                        mon.read_capabilities().ok().map(|c| c.raw)
                    });
                    let caps = ext_snap.capabilities.as_ref();
                    let supports_or_unknown = |op: u8| {
                        caps.is_none_or(|c| c.partial_or_missing_caps || c.supports_vcp(op))
                    };

                    ext_snap.brightness = mon.get_scaled_percent(mon.brightness_opcode()).ok();
                    ext_snap.contrast = if supports_or_unknown(VCP_CONTRAST) {
                        mon.get_scaled_percent(VCP_CONTRAST).ok()
                    } else {
                        None
                    };
                    ext_snap.color_preset = if supports_or_unknown(VCP_COLOR_PRESET) {
                        mon.get_vcp(VCP_COLOR_PRESET).ok().map(|v| v.current)
                    } else {
                        None
                    };

                    let r = supports_or_unknown(VCP_GAIN_R)
                        .then(|| mon.get_scaled_percent(VCP_GAIN_R).ok())
                        .flatten();
                    let g = supports_or_unknown(VCP_GAIN_G)
                        .then(|| mon.get_scaled_percent(VCP_GAIN_G).ok())
                        .flatten();
                    let b = supports_or_unknown(VCP_GAIN_B)
                        .then(|| mon.get_scaled_percent(VCP_GAIN_B).ok())
                        .flatten();
                    ext_snap.rgb_gain_channels = (r, g, b);
                    ext_snap.rgb_gain = match (r, g, b) {
                        (Some(r), Some(g), Some(b)) => Some((r, g, b)),
                        _ => None,
                    };

                    ext_snap.input_source = if supports_or_unknown(VCP_INPUT_SOURCE) {
                        mon.get_vcp(VCP_INPUT_SOURCE).ok().map(|v| v.current)
                    } else {
                        None
                    };
                    ext_snap.scaling_mode = if supports_or_unknown(VCP_SCALING_MODE) {
                        mon.get_vcp(VCP_SCALING_MODE).ok().map(|v| v.current)
                    } else {
                        None
                    };

                    if !supports_or_unknown(VCP_AUDIO_VOLUME) {
                        set_cached_ddc_audio_for(&edid_key, false);
                        ext_snap.ddc_audio_supported = Some(false);
                    } else {
                        match mon.get_vcp(VCP_AUDIO_VOLUME) {
                            Ok(vol) => {
                                set_cached_ddc_audio_for(&edid_key, true);
                                ext_snap.ddc_audio_supported = Some(true);
                                let muted = mon
                                    .get_vcp(VCP_AUDIO_MUTE)
                                    .ok()
                                    .is_some_and(|v| v.current == 1);
                                ext_snap.ddc_volume = Some((
                                    ddcci_linux::raw_to_percent(vol.current, vol.max),
                                    muted,
                                ));
                            }
                            Err(DdcError::Unsupported(_) | DdcError::FeatureUnsupported(_)) => {
                                set_cached_ddc_audio_for(&edid_key, false);
                                ext_snap.ddc_audio_supported = Some(false);
                            }
                            Err(_) => {
                                ext_snap.ddc_audio_supported = None;
                            }
                        }
                    }
                }
            }

            if let Some(primary) = external_displays.first() {
                out.external_ddc_available = primary.ddc_available;
                out.external_brightness = primary.brightness;
                out.contrast = primary.contrast;
                out.color_preset = primary.color_preset.map(vcp_preset_to_ui);
                out.rgb_gain = primary.rgb_gain;
                out.ddc_audio_supported = primary.ddc_audio_supported == Some(true);
            }
        }
        out.volume = external_displays
            .first()
            .and_then(|p| p.ddc_volume)
            .or(out.system_audio);

        out.external_displays = external_displays;
        Ok(out)
    }

    fn resolve_builtin_brightness_target(&self) -> Result<BuiltinBrightnessTarget> {
        let active_conn = self
            .discover_topology()
            .ok()
            .and_then(|t| t.builtin.map(|b| b.connector));
        if let Some(panel) = MutterBackend(&self.conn).read_backlight_panel() {
            return Ok(BuiltinBrightnessTarget::Mutter {
                connector: panel.connector,
                requested_percent: panel.percent,
            });
        }
        let bl = discover_backlight_for(active_conn.as_deref()).map_err(Error::Failure)?;
        Ok(BuiltinBrightnessTarget::Logind {
            dir_name: bl.dir_name.clone(),
            requested_percent: bl.percent(),
            connector: active_conn.or(bl.matched_connector),
        })
    }

    fn write_builtin_brightness_target(
        &self,
        resolved: &BuiltinBrightnessTarget,
        percent: i32,
    ) -> Result<()> {
        if !(5..=100).contains(&percent) {
            return Err(Error::Failure(
                "Laptop brightness must be between 5% and 100%".into(),
            ));
        }
        match resolved {
            BuiltinBrightnessTarget::Mutter { connector, .. } => {
                MutterBackend(&self.conn).set_builtin_brightness_for_connector(connector, percent)
            }
            BuiltinBrightnessTarget::Logind {
                dir_name,
                connector,
                ..
            } => {
                let revalidated =
                    discover_backlight_for(connector.as_deref()).map_err(Error::Failure)?;
                if revalidated.dir_name != *dir_name {
                    return Err(Error::Failure(format!(
                        "Laptop backlight device changed from '{}' to '{}' before write",
                        dir_name, revalidated.dir_name
                    )));
                }
                let raw = revalidated.raw_for_percent(percent);
                if raw != revalidated.current_brightness {
                    set_backlight_via_logind(&revalidated.dir_name, raw)?;
                    let observed = discover_backlight_for(connector.as_deref()).ok();
                    if !observed.is_some_and(|device| {
                        device.dir_name == *dir_name && device.current_brightness == raw
                    }) {
                        return Err(Error::Failure(
                            "Laptop backlight write could not be verified in sysfs".into(),
                        ));
                    }
                }
                Ok(())
            }
        }
    }

    pub fn set_builtin_brightness(&self, percent: i32) -> Result<()> {
        let resolved = self.resolve_builtin_brightness_target()?;
        self.write_builtin_brightness_target(&resolved, percent)
    }

    pub fn step_builtin_brightness(&self, delta: i32) -> Result<i32> {
        let resolved = self.resolve_builtin_brightness_target()?;
        let target = resolved
            .requested_percent()
            .saturating_add(delta)
            .clamp(5, 100);
        self.write_builtin_brightness_target(&resolved, target)?;
        Ok(target)
    }

    pub fn set_external_brightness(&self, percent: i32) -> Result<()> {
        let target = self.resolve_display_target(None)?;
        self.set_external_brightness_targeted(&target, percent)
    }

    pub fn set_external_brightness_for(&self, connector: Option<&str>, percent: i32) -> Result<()> {
        let target = self.resolve_display_target(connector)?;
        self.set_external_brightness_targeted(&target, percent)
    }

    pub fn set_external_brightness_targeted(
        &self,
        target: &DisplayTarget,
        percent: i32,
    ) -> Result<()> {
        if !(0..=100).contains(&percent) {
            return Err(Error::Failure(
                "Monitor brightness must be between 0% and 100%".into(),
            ));
        }
        let (mut mon, _) = self.open_verified_target(target)?;
        mon.set_brightness(percent, true)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn step_external_brightness(&self, delta: i32) -> Result<i32> {
        self.step_external_brightness_for(None, delta)
    }

    pub fn step_external_brightness_for(&self, connector: Option<&str>, delta: i32) -> Result<i32> {
        let target = self.resolve_display_target(connector)?;
        let (_, _, hw) = self.step_external_brightness_with_floor(&target, delta, 0)?;
        Ok(hw)
    }

    /// Steps brightness in calibrated UI scale `0..=100%` above `min_floor` and verifies readback.
    pub fn step_external_brightness_with_floor(
        &self,
        target: &DisplayTarget,
        delta: i32,
        min_floor: i32,
    ) -> Result<(DisplayTarget, i32, i32)> {
        let (mut mon, _) = self.open_verified_target(target)?;
        let op = mon.brightness_opcode();
        let current_hw = mon
            .get_scaled_percent(op)
            .map_err(|e| Error::Failure(e.to_string()))?;
        let floor = min_floor.clamp(0, 80);
        let current_ui = ddc_to_ui_brightness_core(current_hw, floor);
        let next_ui = current_ui
            .saturating_add(delta.clamp(-100, 100))
            .clamp(0, 100);
        let next_hw = ui_to_ddc_brightness_core(next_ui, floor);
        mon.set_scaled_percent(op, next_hw, true)
            .map_err(|e| Error::Failure(e.to_string()))?;
        Ok((target.clone(), next_ui, next_hw))
    }

    pub fn set_brightness(&self, percent: i32) -> Result<()> {
        let topo = self.discover_topology()?;
        if topo.primary_external().is_some() {
            return self.set_external_brightness(percent);
        }
        self.set_builtin_brightness(percent)
    }

    pub fn set_contrast(&self, percent: i32) -> Result<()> {
        let target = self.resolve_display_target(None)?;
        self.set_contrast_targeted(&target, percent)
    }

    pub fn set_contrast_for(&self, connector: Option<&str>, percent: i32) -> Result<()> {
        let target = self.resolve_display_target(connector)?;
        self.set_contrast_targeted(&target, percent)
    }

    pub fn set_contrast_targeted(&self, target: &DisplayTarget, percent: i32) -> Result<()> {
        if !(0..=100).contains(&percent) {
            return Err(Error::Failure(
                "Monitor contrast must be between 0% and 100%".into(),
            ));
        }
        let (mut mon, caps) = self.open_verified_target(target)?;
        if let Some(c) = caps.as_ref().filter(|c| !c.partial_or_missing_caps) {
            if !c.supports_vcp(VCP_CONTRAST) {
                return Err(Error::Failure(
                    "Contrast control (VCP 0x12) is not supported by this monitor".into(),
                ));
            }
        }
        mon.set_contrast(percent)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_color_preset(&self, preset_ui: i32) -> Result<()> {
        let primary_vcp = ui_to_vcp_preset(preset_ui);
        let target = self.resolve_display_target(None)?;
        let (mut mon, caps) = self.open_verified_target(&target)?;
        if let Some(c) = caps.as_ref().filter(|c| !c.partial_or_missing_caps) {
            if !(c.supports_discrete_value(VCP_COLOR_PRESET, primary_vcp)
                || preset_ui == 0 && c.supports_discrete_value(VCP_COLOR_PRESET, 0x05))
            {
                return Err(Error::Failure(
                    "Selected color preset is not advertised by this monitor".into(),
                ));
            }
        }
        mon.set_color_preset(primary_vcp)
            .map_err(|e| Error::Failure(e.to_string()))?;
        if preset_ui == 0 {
            if let Ok(actual) = mon.get_vcp(VCP_COLOR_PRESET) {
                if actual.current != 0x06 && actual.current != 0x05 {
                    if let Err(err @ DdcError::ToolTimeout(_)) = mon.set_color_preset(0x05) {
                        return Err(Error::Failure(err.to_string()));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn set_color_preset_raw_for(&self, connector: Option<&str>, vcp_val: u16) -> Result<()> {
        let target = self.resolve_display_target(connector)?;
        self.set_color_preset_raw_targeted(&target, vcp_val)
    }

    pub fn set_color_preset_raw_targeted(
        &self,
        target: &DisplayTarget,
        vcp_val: u16,
    ) -> Result<()> {
        let (mut mon, caps) = self.open_verified_target(target)?;
        if let Some(c) = caps.as_ref().filter(|c| !c.partial_or_missing_caps) {
            if !c.supports_discrete_value(VCP_COLOR_PRESET, vcp_val) {
                return Err(Error::Failure(format!(
                    "Color preset 0x{vcp_val:02X} is not supported by {}",
                    target.display_label()
                )));
            }
        }
        mon.set_color_preset(vcp_val)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_input_source(&self, connector: Option<&str>, vcp_val: u16) -> Result<()> {
        let target = self.resolve_display_target(connector)?;
        let _ = self.set_input_source_targeted(&target, vcp_val)?;
        Ok(())
    }

    pub fn set_input_source_targeted(
        &self,
        target: &DisplayTarget,
        vcp_val: u16,
    ) -> Result<VcpWriteStatus> {
        let (mut mon, caps) = self.open_verified_target(target)?;
        let caps = self.ensure_capabilities_for(&mut mon, target, caps)?;
        mon.set_input_source(Some(&caps), vcp_val)
            .map_err(|e| Error::Failure(e.to_string()))?;
        match mon.get_vcp(VCP_INPUT_SOURCE) {
            Ok(actual) if actual.current == vcp_val => Ok(VcpWriteStatus::Verified),
            Ok(actual) => Err(Error::Failure(format!(
                "Input switch verification failed on {}: read 0x{:02X} instead of 0x{vcp_val:02X}",
                target.display_label(),
                actual.current
            ))),
            Err(err) => Ok(VcpWriteStatus::AcceptedUnverified {
                detail: format!(
                    "Input switch accepted on {}; readback unavailable ({err})",
                    target.display_label()
                ),
            }),
        }
    }

    pub fn set_scaling_mode(&self, connector: Option<&str>, vcp_val: u16) -> Result<()> {
        let target = self.resolve_display_target(connector)?;
        self.set_scaling_mode_targeted(&target, vcp_val)
    }

    pub fn set_scaling_mode_targeted(&self, target: &DisplayTarget, vcp_val: u16) -> Result<()> {
        let (mut mon, caps) = self.open_verified_target(target)?;
        let caps = self.ensure_capabilities_for(&mut mon, target, caps)?;
        mon.set_scaling_mode(Some(&caps), vcp_val)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_rgb_gain(&self, r: i32, g: i32, b: i32) -> Result<()> {
        self.set_rgb_gain_for(None, r, g, b)
    }

    pub fn set_rgb_gain_for(&self, connector: Option<&str>, r: i32, g: i32, b: i32) -> Result<()> {
        let target = self.resolve_display_target(connector)?;
        let _ = self.set_rgb_gains_targeted(&target, Some(r), Some(g), Some(b))?;
        Ok(())
    }

    pub fn set_rgb_channel_targeted(
        &self,
        target: &DisplayTarget,
        channel: RgbChannel,
        percent: i32,
    ) -> Result<bool> {
        let (mut mon, caps) = self.open_verified_target(target)?;
        if let Some(c) = caps.as_ref().filter(|c| !c.partial_or_missing_caps) {
            if !c.supports_vcp(channel.opcode()) {
                return Err(Error::Failure(format!(
                    "{} gain is not advertised by {}",
                    channel.label(),
                    target.display_label()
                )));
            }
        }
        mon.set_rgb_channel_gain(channel, percent)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_rgb_gains_targeted(
        &self,
        target: &DisplayTarget,
        r: Option<i32>,
        g: Option<i32>,
        b: Option<i32>,
    ) -> Result<RgbBatchOutcome> {
        let (mut mon, _) = self.open_verified_target(target)?;
        let mut req = Vec::new();
        if let Some(v) = r {
            req.push((RgbChannel::Red, v));
        }
        if let Some(v) = g {
            req.push((RgbChannel::Green, v));
        }
        if let Some(v) = b {
            req.push((RgbChannel::Blue, v));
        }
        mon.set_rgb_gains_partial(&req)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_monitor_volume_targeted(&self, target: &DisplayTarget, percent: i32) -> Result<()> {
        let clamped = percent.clamp(0, 100);
        let (mut mon, caps) = self.open_verified_target(target)?;
        if let Some(c) = caps.as_ref().filter(|c| !c.partial_or_missing_caps) {
            if !c.supports_vcp(VCP_AUDIO_VOLUME) {
                return Err(Error::Failure(format!(
                    "Monitor speaker volume (DDC) is unsupported on {}",
                    target.display_label()
                )));
            }
        }
        let key = mon
            .transport()
            .edid()
            .cloned()
            .or_else(|| target.edid.clone());
        match mon.set_volume(clamped) {
            Ok(()) => {
                if let Some(k) = key {
                    set_cached_ddc_audio_for(&k, true);
                }
                Ok(())
            }
            Err(DdcError::FeatureUnsupported(_) | DdcError::Unsupported(_)) => {
                if let Some(k) = key {
                    set_cached_ddc_audio_for(&k, false);
                }
                Err(Error::Failure(format!(
                    "Monitor speaker volume (DDC) is unsupported on {}",
                    target.display_label()
                )))
            }
            Err(err) => Err(Error::Failure(err.to_string())),
        }
    }

    pub fn set_monitor_mute_targeted(&self, target: &DisplayTarget, muted: bool) -> Result<()> {
        let (mut mon, caps) = self.open_verified_target(target)?;
        if let Some(c) = caps.as_ref().filter(|c| !c.partial_or_missing_caps) {
            if !c.supports_vcp(VCP_AUDIO_MUTE) {
                return Err(Error::Failure(format!(
                    "Monitor audio mute (DDC) is unsupported on {}",
                    target.display_label()
                )));
            }
        }
        let key = mon
            .transport()
            .edid()
            .cloned()
            .or_else(|| target.edid.clone());
        if !muted {
            if let Ok(cur) = mon.get_scaled_percent(VCP_AUDIO_VOLUME) {
                if cur == 0 {
                    if let Err(err @ DdcError::ToolTimeout(_)) =
                        mon.set_volume(SAFE_UNMUTE_FLOOR_PERCENT)
                    {
                        return Err(Error::Failure(err.to_string()));
                    }
                }
            }
        }
        match mon.set_mute(muted) {
            Ok(()) => {
                if let Some(k) = key {
                    set_cached_ddc_audio_for(&k, true);
                }
                Ok(())
            }
            Err(DdcError::FeatureUnsupported(_) | DdcError::Unsupported(_)) => {
                if let Some(k) = key {
                    set_cached_ddc_audio_for(&k, false);
                }
                Err(Error::Failure(format!(
                    "Monitor audio mute (DDC) is unsupported on {}",
                    target.display_label()
                )))
            }
            Err(err) => Err(Error::Failure(err.to_string())),
        }
    }

    pub fn set_system_volume(&self, percent: i32) -> Result<()> {
        set_os_audio_volume(percent.clamp(0, 100))
    }

    pub fn set_system_mute(&self, muted: bool) -> Result<()> {
        set_os_audio_mute(muted)
    }

    pub fn set_volume(&self, percent: i32) -> Result<()> {
        if let Ok(target) = self.resolve_display_target(None) {
            if target.edid.as_ref().and_then(ddc_audio_known_supported_for) == Some(true) {
                return self.set_monitor_volume_targeted(&target, percent);
            }
        }
        self.set_system_volume(percent)
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        if let Ok(target) = self.resolve_display_target(None) {
            if target.edid.as_ref().and_then(ddc_audio_known_supported_for) == Some(true) {
                return self.set_monitor_mute_targeted(&target, muted);
            }
        }
        self.set_system_mute(muted)
    }

    pub fn sleep_display(&self) -> Result<()> {
        let target = self.resolve_display_target(None)?;
        let _ = self.sleep_display_targeted(&target)?;
        Ok(())
    }

    pub fn sleep_display_for(&self, connector: Option<&str>) -> Result<()> {
        let target = self.resolve_display_target(connector)?;
        let _ = self.sleep_display_targeted(&target)?;
        Ok(())
    }

    pub fn sleep_display_targeted(&self, target: &DisplayTarget) -> Result<VcpWriteStatus> {
        let (mut mon, caps) = self.open_verified_target(target)?;
        let caps = self.ensure_capabilities_for(&mut mon, target, caps)?;
        mon.set_standby(Some(&caps))
            .map_err(|e| Error::Failure(e.to_string()))?;
        match mon.get_vcp(VCP_POWER_MODE) {
            Ok(v) if v.current == 4 => Ok(VcpWriteStatus::Verified),
            Ok(v) => Ok(VcpWriteStatus::AcceptedUnverified {
                detail: format!(
                    "Standby command accepted on {}; reported power state 0x{:02X}",
                    target.display_label(),
                    v.current
                ),
            }),
            Err(_) => Ok(VcpWriteStatus::AcceptedUnverified {
                detail: format!(
                    "Standby command accepted on {} (panel unreachable for readback)",
                    target.display_label()
                ),
            }),
        }
    }

    pub fn set_orientation(&self, orient_id: i32) -> Result<DisplayApplyStatus> {
        self.set_orientation_for(None, orient_id)
    }

    pub fn set_orientation_for(
        &self,
        connector: Option<&str>,
        orient_id: i32,
    ) -> Result<DisplayApplyStatus> {
        let orient = Orientation::from_id(orient_id)
            .ok_or_else(|| Error::Failure("Invalid display orientation".into()))?;
        self.topology_backend().set_orientation(connector, orient)
    }

    pub fn set_orientation_targeted(
        &self,
        target: &DisplayTarget,
        orient_id: i32,
    ) -> Result<DisplayApplyStatus> {
        let orient = Orientation::from_id(orient_id)
            .ok_or_else(|| Error::Failure("Invalid display orientation".into()))?;
        let backend = self.topology_backend();
        self.verify_topology_target(backend.as_ref(), target)?;
        backend.set_orientation(Some(&target.connector), orient)
    }

    pub fn set_refresh_rate(&self, selected: i32) -> Result<DisplayApplyStatus> {
        self.set_refresh_rate_target(false, selected)
    }

    pub fn set_external_refresh_rate_for(
        &self,
        connector: Option<&str>,
        selected: i32,
    ) -> Result<DisplayApplyStatus> {
        self.topology_backend()
            .set_refresh_rate(connector, false, selected)
    }

    pub fn set_external_refresh_rate_targeted(
        &self,
        target: &DisplayTarget,
        selected: i32,
    ) -> Result<DisplayApplyStatus> {
        let backend = self.topology_backend();
        self.verify_topology_target(backend.as_ref(), target)?;
        backend.set_refresh_rate(Some(&target.connector), false, selected)
    }

    pub fn set_external_mode_by_id_for(
        &self,
        connector: Option<&str>,
        mode_id: &str,
    ) -> Result<DisplayApplyStatus> {
        self.topology_backend()
            .set_mode_by_id(connector, false, mode_id)
    }

    pub fn set_external_mode_targeted(
        &self,
        target: &DisplayTarget,
        mode_id: &str,
    ) -> Result<DisplayApplyStatus> {
        let backend = self.topology_backend();
        self.verify_topology_target(backend.as_ref(), target)?;
        backend.set_mode_by_id(Some(&target.connector), false, mode_id)
    }

    pub fn set_refresh_rate_target(
        &self,
        builtin: bool,
        selected: i32,
    ) -> Result<DisplayApplyStatus> {
        self.topology_backend()
            .set_refresh_rate(None, builtin, selected)
    }

    pub fn set_builtin_mode_by_id(&self, mode_id: &str) -> Result<DisplayApplyStatus> {
        self.topology_backend().set_mode_by_id(None, true, mode_id)
    }

    pub fn is_mutter_available(&self) -> bool {
        MutterBackend(&self.conn).is_available()
    }

    fn topology_backend(&self) -> Box<dyn TopologyBackend + '_> {
        let mutter = MutterBackend(&self.conn);
        if mutter.is_available() {
            return Box::new(mutter);
        }
        if KScreenBackend::is_available() {
            return Box::new(KScreenBackend);
        }
        if let Some(wlr) = WlrootsBackend::detect() {
            return Box::new(wlr);
        }
        if XrandrBackend::is_available() {
            return Box::new(XrandrBackend);
        }
        Box::new(DrmFallbackBackend)
    }

    fn discover_topology(&self) -> Result<TopologySnapshot> {
        Self::read_topology(self.topology_backend().as_ref())
    }

    fn read_topology(backend: &dyn TopologyBackend) -> Result<TopologySnapshot> {
        let mut topo = backend.snapshot()?;
        for mon in &mut topo.externals {
            if mon.drm_device.is_none() {
                mon.drm_device = drm_card_for_connector(&mon.connector);
            }
            if let Some(drm_edid) = drm_edid_for_connector(&mon.connector) {
                enrich_hint_from_edid(&mut mon.hint, &drm_edid);
            }
        }
        Ok(topo)
    }

    fn verify_topology_target(
        &self,
        backend: &dyn TopologyBackend,
        target: &DisplayTarget,
    ) -> Result<()> {
        let topo = Self::read_topology(backend)?;
        let revisions = self
            .attachments
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sync_externals(&topo);
        verify_target_against_topology(&topo, &revisions, target)
    }

    pub fn resolve_display_target(&self, connector: Option<&str>) -> Result<DisplayTarget> {
        let topo = self.discover_topology()?;
        let revisions = self
            .attachments
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sync_externals(&topo);
        if let Some(conn) = connector {
            let (pos, ext) = topo
                .externals
                .iter()
                .enumerate()
                .find(|(_, t)| t.connector.eq_ignore_ascii_case(conn))
                .ok_or_else(|| {
                    Error::Failure(format!("External display '{conn}' is not connected"))
                })?;
            return Ok(DisplayTarget {
                connector: ext.connector.clone(),
                drm_device: ext.drm_device.clone(),
                revision: revisions[pos],
                edid: non_empty_edid_from_hint(&ext.hint),
            });
        }
        let ext = topo
            .primary_external()
            .ok_or_else(|| Error::Failure("No connected external monitor found".into()))?;
        Ok(DisplayTarget {
            connector: ext.connector.clone(),
            drm_device: ext.drm_device.clone(),
            revision: revisions.first().copied().unwrap_or(0),
            edid: non_empty_edid_from_hint(&ext.hint),
        })
    }

    fn open_verified_target(
        &self,
        target: &DisplayTarget,
    ) -> Result<(MccsMonitor<AnyTransport>, Option<MonitorCapabilities>)> {
        self.verify_topology_target(self.topology_backend().as_ref(), target)?;

        let hint = target.hint();
        let (mon, _) = self
            .open_monitor_for(
                Some(&target.connector),
                target.drm_device.as_deref(),
                hint.as_ref(),
                true,
            )
            .inspect_err(|err| {
                let lower = err.to_string().to_ascii_lowercase();
                if lower.contains("changed") || lower.contains("mismatch") {
                    if let Ok(mut tracker) = self.attachments.lock() {
                        tracker.invalidate(&target.connector);
                    }
                }
            })?;
        let edid_key = mon
            .transport()
            .edid()
            .cloned()
            .or_else(|| target.edid.clone())
            .unwrap_or_default();
        let caps = get_cached_capabilities(&edid_key);
        Ok((mon, caps))
    }

    fn ensure_capabilities_for(
        &self,
        mon: &mut MccsMonitor<AnyTransport>,
        target: &DisplayTarget,
        cached: Option<MonitorCapabilities>,
    ) -> Result<MonitorCapabilities> {
        if let Some(c) = cached.filter(|c| !c.partial_or_missing_caps) {
            return Ok(c);
        }
        let edid_key = mon
            .transport()
            .edid()
            .cloned()
            .or_else(|| target.edid.clone())
            .unwrap_or_default();
        let mut timeout = None;
        get_or_fetch_capabilities(&edid_key, || match mon.read_capabilities() {
            Ok(c) => Some(c.raw),
            Err(err) => {
                timeout = matches!(err, DdcError::ToolTimeout(_)).then_some(err);
                None
            }
        })
        .filter(|c| !c.partial_or_missing_caps)
        .ok_or_else(|| {
            Error::Failure(timeout.map_or_else(
                || {
                    format!(
                        "Monitor capabilities on {} could not be verified",
                        target.display_label()
                    )
                },
                |err| err.to_string(),
            ))
        })
    }

    fn open_monitor_for(
        &self,
        connector: Option<&str>,
        drm_device: Option<&str>,
        hint: Option<&MonitorHint>,
        for_write: bool,
    ) -> Result<(MccsMonitor<AnyTransport>, Option<u8>)> {
        match LinuxI2cTransport::open_verified_target(connector, drm_device, hint) {
            Ok(i2c) => {
                let bus = i2c.bus();
                Ok((MccsMonitor::new(AnyTransport::I2c(i2c)), Some(bus)))
            }
            Err(first_err)
                if has_ddcutil()
                    && !matches!(
                        first_err,
                        DdcError::TargetMismatch(_) | DdcError::AmbiguousTarget(_)
                    ) =>
            {
                let cli = if let Some(conn) = connector {
                    match DdcutilCliTransport::from_drm_target_in(
                        Path::new("/sys/class/drm"),
                        conn,
                        drm_device,
                        hint,
                    ) {
                        Ok(c) => c,
                        Err(_) if !for_write => DdcutilCliTransport::new(
                            drm_bus_for_connector(conn),
                            hint.cloned(),
                            hint.map(edid_from_hint),
                        ),
                        Err(e) => return Err(Error::Failure(e.to_string())),
                    }
                } else if !for_write {
                    DdcutilCliTransport::new(None, hint.cloned(), hint.map(edid_from_hint))
                } else {
                    return Err(Error::Failure(first_err.to_string()));
                };
                let bus = cli.bus;
                let mut mon = MccsMonitor::new(AnyTransport::Cli(cli));
                let op = mon.brightness_opcode();
                match mon.get_vcp(op) {
                    Ok(_) => Ok((mon, bus)),
                    Err(err @ DdcError::ToolTimeout(_)) => Err(Error::Failure(err.to_string())),
                    Err(_) => Err(Error::Failure(first_err.to_string())),
                }
            }
            Err(err) => Err(Error::Failure(err.to_string())),
        }
    }
}

pub(crate) fn verify_target_against_topology(
    topo: &TopologySnapshot,
    revisions: &[u64],
    target: &DisplayTarget,
) -> Result<()> {
    let Some((pos, live)) = topo
        .externals
        .iter()
        .enumerate()
        .find(|(_, e)| e.connector.eq_ignore_ascii_case(&target.connector))
    else {
        return Err(Error::Failure(format!(
            "External display '{}' is no longer connected",
            target.display_label()
        )));
    };
    let live_rev = revisions.get(pos).copied().unwrap_or(0);
    if target.revision != 0 && live_rev != target.revision {
        return Err(Error::Failure(format!(
            "Target display '{}' changed attachment revision; refresh before writing",
            target.display_label()
        )));
    }
    let live_edid = non_empty_edid_from_hint(&live.hint);
    if !target.matches_identity(
        &live.connector,
        live.drm_device.as_deref(),
        live_edid.as_ref(),
    ) {
        return Err(Error::Failure(format!(
            "Physical display identity on {} no longer matches {}",
            live.connector,
            target.display_label()
        )));
    }
    Ok(())
}

fn enrich_hint_from_edid(hint: &mut MonitorHint, edid: &EdidSummary) {
    if hint.vendor.is_empty() {
        hint.vendor = edid.vendor.clone();
    }
    if hint.model.is_empty() {
        hint.model = edid.model.clone();
    }
    if hint.serial.is_empty() {
        hint.serial = edid.serial.clone();
    }
    if hint.product_code == 0 {
        hint.product_code = edid.product_code;
    }
    if hint.serial_binary == 0 {
        hint.serial_binary = edid.serial_binary;
    }
}

fn non_empty_edid_from_hint(hint: &MonitorHint) -> Option<EdidSummary> {
    let edid = edid_from_hint(hint);
    (!edid_is_empty(&edid)).then_some(edid)
}

fn edid_is_empty(edid: &EdidSummary) -> bool {
    edid.vendor.is_empty()
        && edid.model.is_empty()
        && edid.serial.is_empty()
        && edid.product_code == 0
        && edid.serial_binary == 0
}

fn ui_to_ddc_brightness_core(ui_pct: i32, min_floor: i32) -> i32 {
    let floor = min_floor.clamp(0, 80);
    let ui = ui_pct.clamp(0, 100);
    if floor == 0 {
        return ui;
    }
    let span = 100 - floor;
    floor + ((f64::from(ui) * f64::from(span)) / 100.0).round() as i32
}

fn ddc_to_ui_brightness_core(hw_pct: i32, min_floor: i32) -> i32 {
    let floor = min_floor.clamp(0, 80);
    if floor == 0 {
        return hw_pct.clamp(0, 100);
    }
    let hw = hw_pct.clamp(0, 100);
    if hw <= floor {
        return 0;
    }
    let span = 100 - floor;
    ((f64::from(hw - floor) * 100.0) / f64::from(span))
        .round()
        .clamp(0.0, 100.0) as i32
}

fn edid_from_snapshot(snap: &ExternalDisplaySnapshot) -> EdidSummary {
    EdidSummary {
        vendor: snap.edid_vendor.clone(),
        product_code: snap.edid_product_code,
        serial_binary: snap.edid_serial_binary,
        model: snap.edid_model.clone(),
        serial: snap.edid_serial.clone(),
    }
}

fn edid_from_hint(hint: &MonitorHint) -> EdidSummary {
    EdidSummary {
        vendor: hint.vendor.clone(),
        product_code: hint.product_code,
        serial_binary: hint.serial_binary,
        model: hint.model.clone(),
        serial: hint.serial.clone(),
    }
}

fn ui_to_vcp_preset(preset_ui: i32) -> u16 {
    match preset_ui {
        1 => 0x05, // 6500K
        2 => 0x01, // sRGB
        3 => 0x08, // 9300K
        4 => 0x0b, // User 1
        _ => 0x06, // 7500K Standard
    }
}

fn vcp_preset_to_ui(vcp: u16) -> i32 {
    match vcp {
        0x05 => 1,
        0x01 => 2,
        0x08 => 3,
        0x0b => 4,
        _ => 0,
    }
}

fn get_cached_capabilities(edid: &EdidSummary) -> Option<MonitorCapabilities> {
    if edid_is_empty(edid) {
        return None;
    }
    capabilities_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(edid).cloned())
}

fn get_or_fetch_capabilities<F>(edid: &EdidSummary, fetch: F) -> Option<MonitorCapabilities>
where
    F: FnOnce() -> Option<String>,
{
    if let Some(cached) = get_cached_capabilities(edid) {
        return Some(cached);
    }
    let raw = fetch()?;
    let parsed = parse_mccs_capabilities(&raw);
    if !parsed.supported_vcp.is_empty() && !edid_is_empty(edid) {
        if let Ok(mut map) = capabilities_cache().lock() {
            map.insert(edid.clone(), parsed.clone());
        }
    }
    Some(parsed)
}

fn ddc_audio_known_supported_for(edid: &EdidSummary) -> Option<bool> {
    DDC_AUDIO_CACHE
        .lock()
        .ok()
        .and_then(|g| g.iter().find(|(e, _)| e == edid).map(|(_, s)| *s))
}

fn set_cached_ddc_audio_for(edid: &EdidSummary, supported: bool) {
    if let Ok(mut g) = DDC_AUDIO_CACHE.lock() {
        if let Some((_, existing)) = g.iter_mut().find(|(e, _)| e == edid) {
            *existing = supported;
        } else {
            g.push((edid.clone(), supported));
        }
    }
}

enum BuiltinBrightnessTarget {
    Mutter {
        connector: String,
        requested_percent: i32,
    },
    Logind {
        dir_name: String,
        requested_percent: i32,
        connector: Option<String>,
    },
}

impl BuiltinBrightnessTarget {
    fn requested_percent(&self) -> i32 {
        match self {
            Self::Mutter {
                requested_percent, ..
            }
            | Self::Logind {
                requested_percent, ..
            } => *requested_percent,
        }
    }
}
