pub mod audio;
pub mod backlight;
pub mod drm_fallback;
pub mod kscreen;
pub mod mutter;
pub mod topology;
pub mod wlroots;
pub mod x11;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use ddcci_linux::{
    diagnose_connector_in, drm_bus_for_connector, has_ddcutil, parse_mccs_capabilities, DdcError,
    DdcTransport, DdcutilCliTransport, EdidSummary, LinuxI2cTransport, MccsMonitor, MonitorHint,
    VCP_AUDIO_MUTE, VCP_AUDIO_VOLUME, VCP_COLOR_PRESET, VCP_CONTRAST, VCP_INPUT_SOURCE,
    VCP_SCALING_MODE,
};
use zbus::blocking::{connection::Builder, Connection};
use zbus::{Error, Result};

use audio::{read_os_audio_volume, set_os_audio_mute, set_os_audio_volume, SAFE_UNMUTE_FLOOR_PERCENT};
use backlight::{discover_backlight, set_backlight_via_logind};
use drm_fallback::DrmFallbackBackend;
use kscreen::KScreenBackend;
use mutter::MutterBackend;
use topology::{Orientation, TopologyBackend, TopologySnapshot};
use wlroots::WlrootsBackend;
use x11::XrandrBackend;

pub use ddcci_linux::{DdcAccessStatus, MonitorCapabilities};
pub use topology::{Orientation as DisplayOrientation, TopologyMode, TopologyMonitor};

#[derive(Default, Debug, Clone)]
pub struct DisplaySnapshot {
    pub topology_backend: &'static str,
    pub supports_refresh_switch: bool,
    pub supports_rotation: bool,
    pub builtin_available: bool,
    pub builtin_name: Option<String>,
    pub builtin_brightness: Option<i32>,
    pub builtin_refresh: Option<(i32, i32, i32)>,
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
    pub external_displays: Vec<ExternalDisplaySnapshot>,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct ExternalDisplaySnapshot {
    pub id: String,
    pub name: String,
    pub edid_vendor: String,
    pub edid_model: String,
    pub edid_serial: String,
    pub edid_product_code: u16,
    pub edid_serial_binary: u32,
    pub bus: Option<u8>,
    pub ddc_available: bool,
    pub ddc_status: Option<DdcAccessStatus>,
    pub brightness: Option<i32>,
    pub contrast: Option<i32>,
    pub color_preset: Option<u16>,
    pub rgb_gain: Option<(i32, i32, i32)>,
    pub input_source: Option<u16>,
    pub scaling_mode: Option<u16>,
    pub refresh: Option<(i32, i32, i32)>,
    pub refresh_mid: Option<i32>,
    pub capabilities: Option<MonitorCapabilities>,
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
pub struct DisplayClient(Connection);

impl DisplayClient {
    pub fn new() -> Result<Self> {
        Ok(Self(
            Builder::session()?
                .method_timeout(Duration::from_secs(2))
                .build()?,
        ))
    }

    pub fn from_connection(conn: Connection) -> Self {
        Self(conn)
    }

    pub fn snapshot(&self, read_slow_ddc: bool) -> Result<DisplaySnapshot> {
        let topo = self.discover_topology()?;
        let mut out = DisplaySnapshot {
            topology_backend: topo.backend_name,
            supports_refresh_switch: topo.supports_refresh_switch,
            supports_rotation: topo.supports_rotation,
            mirrored: topo.mirrored,
            ..Default::default()
        };

        let mut builtin_name = topo.builtin.as_ref().map(|b| b.display_name.clone());
        let mut builtin_brightness = MutterBackend(&self.0).read_builtin_brightness();
        if builtin_brightness.is_none() {
            if let Some(bl) = discover_backlight() {
                builtin_brightness = Some(bl.percent());
                if builtin_name.is_none() {
                    builtin_name = Some("Laptop Display".into());
                }
            }
        }
        if topo.builtin.is_some() || builtin_brightness.is_some() {
            out.builtin_available = true;
            out.builtin_name = builtin_name.or_else(|| Some("Laptop Display".into()));
            out.builtin_brightness = builtin_brightness;
            if let Some(b) = &topo.builtin {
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

        let mut external_displays: Vec<ExternalDisplaySnapshot> = topo
            .externals
            .iter()
            .map(|ext| ExternalDisplaySnapshot {
                id: ext.connector.clone(),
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
                ..Default::default()
            })
            .collect();

        if !read_slow_ddc {
            for ext_snap in &mut external_displays {
                let key = edid_from_snapshot(ext_snap);
                ext_snap.capabilities = get_cached_capabilities(&key);
            }
        } else if !external_displays.is_empty() {
            for (idx, (ext, ext_snap)) in topo
                .externals
                .iter()
                .zip(external_displays.iter_mut())
                .enumerate()
            {
                let access = diagnose_connector_in(
                    Path::new("/sys/class/drm"),
                    Path::new("/sys/class/i2c-dev"),
                    Path::new("/dev"),
                    Some(&ext.connector),
                );
                ext_snap.ddc_status = Some(access.clone());

                match self.open_monitor_for(Some(&ext.connector), Some(&ext.hint)) {
                    Ok((mut mon, bus)) => {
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
                        ext_snap.brightness = mon.get_scaled_percent(mon.brightness_opcode()).ok();
                        ext_snap.contrast = mon.get_scaled_percent(VCP_CONTRAST).ok();
                        ext_snap.color_preset = mon.get_vcp(VCP_COLOR_PRESET).ok().map(|v| v.current);
                        let r = mon.get_scaled_percent(0x16).unwrap_or(100);
                        let g = mon.get_scaled_percent(0x18).unwrap_or(100);
                        let b = mon.get_scaled_percent(0x1a).unwrap_or(100);
                        ext_snap.rgb_gain = Some((r, g, b));
                        ext_snap.input_source =
                            mon.get_vcp(VCP_INPUT_SOURCE).ok().map(|v| v.current);
                        ext_snap.scaling_mode =
                            mon.get_vcp(VCP_SCALING_MODE).ok().map(|v| v.current);

                        if idx == 0 {
                            match mon.get_vcp(VCP_AUDIO_VOLUME) {
                                Ok(vol) => {
                                    set_cached_ddc_audio_for(&edid_key, true);
                                    out.ddc_audio_supported = true;
                                    let muted = mon
                                        .get_vcp(VCP_AUDIO_MUTE)
                                        .ok()
                                        .is_some_and(|v| v.current == 1);
                                    out.volume = Some((
                                        ddcci_linux::raw_to_percent(vol.current, vol.max),
                                        muted,
                                    ));
                                }
                                Err(DdcError::Unsupported(_) | DdcError::FeatureUnsupported(_)) => {
                                    set_cached_ddc_audio_for(&edid_key, false);
                                    out.ddc_audio_supported = false;
                                    out.volume = read_os_audio_volume().ok();
                                }
                                Err(_) => {
                                    out.volume = read_os_audio_volume().ok();
                                }
                            }
                        }
                    }
                    Err(_) if idx == 0 => {
                        out.volume = read_os_audio_volume().ok();
                    }
                    Err(_) => {}
                }
            }

            if let Some(primary) = external_displays.first() {
                out.external_ddc_available = primary.ddc_available;
                out.external_brightness = primary.brightness;
                out.contrast = primary.contrast;
                out.color_preset = primary.color_preset.map(vcp_preset_to_ui);
                out.rgb_gain = primary.rgb_gain;
            }
        } else {
            out.volume = read_os_audio_volume().ok();
        }

        out.external_displays = external_displays;
        Ok(out)
    }

    pub fn set_builtin_brightness(&self, percent: i32) -> Result<()> {
        if !(5..=100).contains(&percent) {
            return Err(Error::Failure(
                "Laptop brightness must be between 5% and 100%".into(),
            ));
        }
        let mutter = MutterBackend(&self.0);
        if mutter.read_builtin_brightness().is_some() {
            return mutter.set_builtin_brightness(percent);
        }
        let bl = discover_backlight()
            .ok_or_else(|| Error::Failure("No laptop backlight device found".into()))?;
        let raw = bl.raw_for_percent(percent);
        if raw != bl.current_brightness {
            set_backlight_via_logind(&bl.dir_name, raw)?;
        }
        Ok(())
    }

    pub fn step_builtin_brightness(&self, delta: i32) -> Result<i32> {
        let current = MutterBackend(&self.0)
            .read_builtin_brightness()
            .or_else(|| discover_backlight().map(|b| b.percent()))
            .ok_or_else(|| Error::Failure("Built-in laptop brightness is unavailable".into()))?;
        let target = (current.saturating_add(delta)).clamp(5, 100);
        self.set_builtin_brightness(target)?;
        Ok(target)
    }

    pub fn set_external_brightness(&self, percent: i32) -> Result<()> {
        self.set_external_brightness_for(None, percent)
    }

    pub fn set_external_brightness_for(
        &self,
        connector: Option<&str>,
        percent: i32,
    ) -> Result<()> {
        if !(0..=100).contains(&percent) {
            return Err(Error::Failure(
                "Monitor brightness must be between 0% and 100%".into(),
            ));
        }
        let (conn, hint) = self.resolve_target(connector)?;
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        mon.set_brightness(percent, true)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn step_external_brightness(&self, delta: i32) -> Result<i32> {
        self.step_external_brightness_for(None, delta)
    }

    pub fn step_external_brightness_for(
        &self,
        connector: Option<&str>,
        delta: i32,
    ) -> Result<i32> {
        let (conn, hint) = self.resolve_target(connector)?;
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        let op = mon.brightness_opcode();
        let current = mon
            .get_scaled_percent(op)
            .map_err(|e| Error::Failure(e.to_string()))?;
        let target = current.saturating_add(delta.clamp(-100, 100)).clamp(0, 100);
        mon.set_scaled_percent(op, target, true)
            .map_err(|e| Error::Failure(e.to_string()))?;
        Ok(target)
    }

    pub fn set_brightness(&self, percent: i32) -> Result<()> {
        let topo = self.discover_topology()?;
        if topo.primary_external().is_some() {
            return self.set_external_brightness(percent);
        }
        self.set_builtin_brightness(percent)
    }

    pub fn set_contrast(&self, percent: i32) -> Result<()> {
        self.set_contrast_for(None, percent)
    }

    pub fn set_contrast_for(&self, connector: Option<&str>, percent: i32) -> Result<()> {
        if !(0..=100).contains(&percent) {
            return Err(Error::Failure(
                "Monitor contrast must be between 0% and 100%".into(),
            ));
        }
        let (conn, hint) = self.resolve_target(connector)?;
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        mon.set_contrast(percent)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_color_preset(&self, preset_ui: i32) -> Result<()> {
        let primary_vcp = ui_to_vcp_preset(preset_ui);
        let (conn, hint) = self.resolve_target(None)?;
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        mon.set_color_preset(primary_vcp)
            .map_err(|e| Error::Failure(e.to_string()))?;
        if preset_ui == 0 {
            if let Ok(actual) = mon.get_vcp(VCP_COLOR_PRESET) {
                if actual.current != 0x06 && actual.current != 0x05 {
                    let _ = mon.set_color_preset(0x05);
                }
            }
        }
        Ok(())
    }

    pub fn set_color_preset_raw_for(
        &self,
        connector: Option<&str>,
        vcp_val: u16,
    ) -> Result<()> {
        let (conn, hint) = self.resolve_target(connector)?;
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        mon.set_color_preset(vcp_val)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_input_source(&self, connector: Option<&str>, vcp_val: u16) -> Result<()> {
        let (conn, hint) = self.resolve_target(connector)?;
        let caps = hint
            .as_ref()
            .and_then(|h| get_cached_capabilities(&edid_from_hint(h)));
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        mon.set_input_source(caps.as_ref(), vcp_val)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_scaling_mode(&self, connector: Option<&str>, vcp_val: u16) -> Result<()> {
        let (conn, hint) = self.resolve_target(connector)?;
        let caps = hint
            .as_ref()
            .and_then(|h| get_cached_capabilities(&edid_from_hint(h)));
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        mon.set_scaling_mode(caps.as_ref(), vcp_val)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_rgb_gain(&self, r: i32, g: i32, b: i32) -> Result<()> {
        self.set_rgb_gain_for(None, r, g, b)
    }

    pub fn set_rgb_gain_for(
        &self,
        connector: Option<&str>,
        r: i32,
        g: i32,
        b: i32,
    ) -> Result<()> {
        let (conn, hint) = self.resolve_target(connector)?;
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        mon.set_rgb_gain(r, g, b)
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_volume(&self, percent: i32) -> Result<()> {
        let clamped = percent.clamp(0, 100);
        let (conn, hint) = self.resolve_target(None)?;
        if hint
            .as_ref()
            .and_then(|h| ddc_audio_known_supported_for(&edid_from_hint(h)))
            != Some(false)
        {
            if let Ok((mut mon, _)) = self.open_monitor_for(conn.as_deref(), hint.as_ref()) {
                let key = mon
                    .transport()
                    .edid()
                    .cloned()
                    .or_else(|| hint.as_ref().map(edid_from_hint));
                if key.as_ref().and_then(ddc_audio_known_supported_for) != Some(false) {
                    match mon.set_volume(clamped) {
                        Ok(()) => {
                            if let Some(k) = key {
                                set_cached_ddc_audio_for(&k, true);
                            }
                            return Ok(());
                        }
                        Err(DdcError::FeatureUnsupported(_) | DdcError::Unsupported(_)) => {
                            if let Some(k) = key {
                                set_cached_ddc_audio_for(&k, false);
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        set_os_audio_volume(clamped)
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        let (conn, hint) = self.resolve_target(None)?;
        if hint
            .as_ref()
            .and_then(|h| ddc_audio_known_supported_for(&edid_from_hint(h)))
            != Some(false)
        {
            if let Ok((mut mon, _)) = self.open_monitor_for(conn.as_deref(), hint.as_ref()) {
                let key = mon
                    .transport()
                    .edid()
                    .cloned()
                    .or_else(|| hint.as_ref().map(edid_from_hint));
                if key.as_ref().and_then(ddc_audio_known_supported_for) != Some(false) {
                    if !muted {
                        if let Ok(cur) = mon.get_scaled_percent(VCP_AUDIO_VOLUME) {
                            if cur == 0 {
                                let _ = mon.set_volume(SAFE_UNMUTE_FLOOR_PERCENT);
                            }
                        }
                    }
                    match mon.set_mute(muted) {
                        Ok(()) => {
                            if let Some(k) = key {
                                set_cached_ddc_audio_for(&k, true);
                            }
                            return Ok(());
                        }
                        Err(DdcError::FeatureUnsupported(_) | DdcError::Unsupported(_)) => {
                            if let Some(k) = key {
                                set_cached_ddc_audio_for(&k, false);
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        set_os_audio_mute(muted)
    }

    pub fn sleep_display(&self) -> Result<()> {
        self.sleep_display_for(None)
    }

    pub fn sleep_display_for(&self, connector: Option<&str>) -> Result<()> {
        let (conn, hint) = self.resolve_target(connector)?;
        let caps = hint
            .as_ref()
            .and_then(|h| get_cached_capabilities(&edid_from_hint(h)));
        let (mut mon, _) = self.open_monitor_for(conn.as_deref(), hint.as_ref())?;
        mon.set_standby(caps.as_ref())
            .map_err(|e| Error::Failure(e.to_string()))
    }

    pub fn set_orientation(&self, orient_id: i32) -> Result<()> {
        self.set_orientation_for(None, orient_id)
    }

    pub fn set_orientation_for(&self, connector: Option<&str>, orient_id: i32) -> Result<()> {
        let orient = Orientation::from_id(orient_id)
            .ok_or_else(|| Error::Failure("Invalid display orientation".into()))?;
        self.topology_backend()
            .set_orientation(connector, orient)
    }

    pub fn set_refresh_rate(&self, selected: i32) -> Result<()> {
        self.set_refresh_rate_target(false, selected)
    }

    pub fn set_external_refresh_rate_for(
        &self,
        connector: Option<&str>,
        selected: i32,
    ) -> Result<()> {
        self.topology_backend()
            .set_refresh_rate(connector, false, selected)
    }

    pub fn set_refresh_rate_target(&self, builtin: bool, selected: i32) -> Result<()> {
        self.topology_backend()
            .set_refresh_rate(None, builtin, selected)
    }

    pub fn is_mutter_available(&self) -> bool {
        MutterBackend(&self.0).is_available()
    }

    fn topology_backend(&self) -> Box<dyn TopologyBackend + '_> {
        let mutter = MutterBackend(&self.0);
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
        self.topology_backend().snapshot()
    }

    fn open_monitor_for(
        &self,
        connector: Option<&str>,
        hint: Option<&MonitorHint>,
    ) -> Result<(MccsMonitor<AnyTransport>, Option<u8>)> {
        match LinuxI2cTransport::open_target(connector, hint) {
            Ok(i2c) => {
                let bus = i2c.bus();
                Ok((MccsMonitor::new(AnyTransport::I2c(i2c)), Some(bus)))
            }
            Err(first_err) if has_ddcutil() => {
                let bus = connector.and_then(drm_bus_for_connector);
                let edid = hint.map(edid_from_hint);
                let cli = DdcutilCliTransport::new(bus, hint.cloned(), edid);
                let mut mon = MccsMonitor::new(AnyTransport::Cli(cli));
                let op = mon.brightness_opcode();
                if mon.get_vcp(op).is_ok() {
                    Ok((mon, bus))
                } else {
                    Err(Error::Failure(first_err.to_string()))
                }
            }
            Err(err) => Err(Error::Failure(err.to_string())),
        }
    }

    fn resolve_target(
        &self,
        connector: Option<&str>,
    ) -> Result<(Option<String>, Option<MonitorHint>)> {
        if let Ok(topo) = self.discover_topology() {
            if let Some(conn) = connector {
                let target = topo
                    .externals
                    .iter()
                    .find(|t| t.connector.eq_ignore_ascii_case(conn))
                    .ok_or_else(|| {
                        Error::Failure(format!("External display '{conn}' is not connected"))
                    })?;
                return Ok((Some(target.connector.clone()), Some(target.hint.clone())));
            }
            return Ok((
                topo.externals.first().map(|e| e.connector.clone()),
                topo.externals.first().map(|e| e.hint.clone()),
            ));
        }
        if let Some(conn) = connector {
            if let Some(edid) = ddcci_linux::drm_edid_for_connector(conn) {
                return Ok((Some(conn.to_string()), Some(MonitorHint::from_edid(&edid))));
            }
            if drm_bus_for_connector(conn).is_some() {
                return Ok((Some(conn.to_string()), None));
            }
            return Err(Error::Failure(format!("External display '{conn}' not found")));
        }
        Ok((None, None))
    }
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
    if edid.vendor.is_empty() && edid.model.is_empty() && edid.serial.is_empty() {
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
    if !parsed.supported_vcp.is_empty()
        && !(edid.vendor.is_empty() && edid.model.is_empty() && edid.serial.is_empty())
    {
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
