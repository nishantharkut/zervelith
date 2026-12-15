use std::fs;
use std::path::Path;

use ddcci_linux::{EdidSummary, MonitorHint};
use zbus::{Error, Result};

use super::topology::{
    format_display_name, is_builtin_connector_name, DisplayApplyStatus, Orientation,
    TopologyBackend, TopologyMonitor, TopologySnapshot,
};

/// Compositor-agnostic `/sys/class/drm` fallback guaranteeing external monitor & DDC/CI control on any Linux desktop/WM.
pub struct DrmFallbackBackend;

impl TopologyBackend for DrmFallbackBackend {
    fn backend_name(&self) -> &'static str {
        "Linux DRM sysfs"
    }

    fn snapshot(&self) -> Result<TopologySnapshot> {
        Ok(snapshot_drm_in(Path::new("/sys/class/drm")))
    }

    fn set_refresh_rate(
        &self,
        _connector: Option<&str>,
        _builtin: bool,
        _hz: i32,
    ) -> Result<DisplayApplyStatus> {
        Err(Error::Failure(
            "Per-display refresh switching requires GNOME, KDE, Hyprland, Sway, wlr-randr, or X11"
                .into(),
        ))
    }

    fn set_orientation(
        &self,
        _connector: Option<&str>,
        _orientation: Orientation,
    ) -> Result<DisplayApplyStatus> {
        Err(Error::Failure(
            "Display rotation requires GNOME, KDE, Hyprland, Sway, wlr-randr, or X11".into(),
        ))
    }
}

pub fn snapshot_drm_in(drm_root: &Path) -> TopologySnapshot {
    let mut snap = TopologySnapshot {
        backend_name: "Linux DRM sysfs",
        supports_refresh_switch: false,
        supports_rotation: false,
        ..Default::default()
    };
    let Ok(entries) = fs::read_dir(drm_root) else {
        return snap;
    };
    let mut paths: Vec<_> = entries.flatten().collect();
    paths.sort_by_key(|e| e.file_name());

    for entry in paths {
        let dir = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some((card, raw_suffix)) = name.split_once('-') else {
            continue;
        };
        let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
        if status.trim() != "connected" {
            continue;
        }
        let enabled = fs::read_to_string(dir.join("enabled")).unwrap_or_default();
        if enabled.trim() == "disabled" {
            continue;
        }
        let connector = normalize_drm_connector(raw_suffix);
        let is_builtin = is_builtin_connector_name(&connector);

        let edid = fs::read(dir.join("edid"))
            .ok()
            .and_then(|bytes| bytes.get(..128).and_then(|b| b.try_into().ok()))
            .and_then(|arr: [u8; 128]| EdidSummary::from_bytes(&arr));

        let hint = edid
            .as_ref()
            .map(MonitorHint::from_edid)
            .unwrap_or_default();
        let display_name =
            format_display_name(&connector, None, &hint.vendor, &hint.model, is_builtin);
        let mon = TopologyMonitor {
            connector,
            drm_device: Some(card.to_string()),
            display_name,
            is_builtin,
            hint,
            orientation: None,
            mirror_group: Vec::new(),
            current_hz: None,
            low_hz: None,
            mid_hz: None,
            high_hz: None,
            current_mode_id: None,
            current_width: 0,
            current_height: 0,
            refresh_modes: Vec::new(),
        };

        if is_builtin && snap.builtin.is_none() {
            snap.builtin = Some(mon);
        } else if !is_builtin && !snap.externals.iter().any(|e| e.connector == mon.connector) {
            snap.externals.push(mon);
        }
    }
    snap
}

fn normalize_drm_connector(raw: &str) -> String {
    if let Some(num) = raw.strip_prefix("HDMI-A-") {
        return format!("HDMI-{num}");
    }
    raw.to_string()
}
