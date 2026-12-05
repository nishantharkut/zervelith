use std::process::Command;

use ddcci_linux::{drm_edid_for_connector, MonitorHint};
use serde_json::Value;
use zbus::{Error, Result};

use super::topology::{
    compute_refresh_tiers, format_display_name, is_builtin_connector_name, Orientation,
    TopologyBackend, TopologyMode, TopologyMonitor, TopologySnapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WlrootsKind {
    Hyprland,
    Sway,
    WlrRandr,
}

/// Wayland wlroots compositor backend supporting Hyprland, Sway, COSMIC, river, and labwc.
pub struct WlrootsBackend(pub WlrootsKind);

impl WlrootsBackend {
    pub fn detect() -> Option<Self> {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
            && Command::new("hyprctl")
                .args(["monitors", "-j"])
                .output()
                .is_ok_and(|o| o.status.success())
        {
            return Some(Self(WlrootsKind::Hyprland));
        }
        if std::env::var_os("SWAYSOCK").is_some()
            && Command::new("swaymsg")
                .args(["-t", "get_outputs", "-r"])
                .output()
                .is_ok_and(|o| o.status.success())
        {
            return Some(Self(WlrootsKind::Sway));
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && Command::new("wlr-randr")
                .arg("--json")
                .output()
                .is_ok_and(|o| o.status.success())
        {
            return Some(Self(WlrootsKind::WlrRandr));
        }
        None
    }
}

impl TopologyBackend for WlrootsBackend {
    fn backend_name(&self) -> &'static str {
        match self.0 {
            WlrootsKind::Hyprland => "Hyprland",
            WlrootsKind::Sway => "Sway",
            WlrootsKind::WlrRandr => "wlroots (wlr-randr)",
        }
    }

    fn snapshot(&self) -> Result<TopologySnapshot> {
        let mut snap = match self.0 {
            WlrootsKind::Hyprland => {
                let out = Command::new("hyprctl")
                    .args(["monitors", "-j"])
                    .output()
                    .map_err(|e| Error::Failure(e.to_string()))?;
                parse_hyprctl_json(&String::from_utf8_lossy(&out.stdout))?
            }
            WlrootsKind::Sway => {
                let out = Command::new("swaymsg")
                    .args(["-t", "get_outputs", "-r"])
                    .output()
                    .map_err(|e| Error::Failure(e.to_string()))?;
                parse_wlr_outputs_json(&String::from_utf8_lossy(&out.stdout), "Sway")?
            }
            WlrootsKind::WlrRandr => {
                let out = Command::new("wlr-randr")
                    .arg("--json")
                    .output()
                    .map_err(|e| Error::Failure(e.to_string()))?;
                parse_wlr_outputs_json(
                    &String::from_utf8_lossy(&out.stdout),
                    "wlroots (wlr-randr)",
                )?
            }
        };
        for mon in snap.builtin.iter_mut().chain(snap.externals.iter_mut()) {
            if mon.hint.vendor.is_empty() {
                if let Some(edid) = drm_edid_for_connector(&mon.connector) {
                    mon.hint = MonitorHint::from_edid(&edid);
                }
            }
        }
        Ok(snap)
    }

    fn set_refresh_rate(
        &self,
        connector: Option<&str>,
        builtin: bool,
        selected_hz: i32,
    ) -> Result<()> {
        let snap = self.snapshot()?;
        let target = pick_target(&snap, connector, builtin)?;
        let mode = target
            .refresh_modes
            .iter()
            .find(|m| m.refresh_hz.round() as i32 == selected_hz)
            .ok_or_else(|| Error::Failure("Requested refresh rate unavailable".into()))?;
        let status = match self.0 {
            WlrootsKind::Hyprland => Command::new("hyprctl")
                .args([
                    "keyword",
                    "monitor",
                    &format!(
                        "{},{}x{}@{:.2},auto,auto",
                        target.connector, mode.width, mode.height, mode.refresh_hz
                    ),
                ])
                .status(),
            WlrootsKind::Sway => Command::new("swaymsg")
                .args([
                    "output",
                    &target.connector,
                    "mode",
                    &format!("{}x{}@{:.3}Hz", mode.width, mode.height, mode.refresh_hz),
                ])
                .status(),
            WlrootsKind::WlrRandr => Command::new("wlr-randr")
                .args([
                    "--output",
                    &target.connector,
                    "--mode",
                    &format!("{}x{}@{:.3}Hz", mode.width, mode.height, mode.refresh_hz),
                ])
                .status(),
        }
        .map_err(|e| Error::Failure(e.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Failure("Compositor rejected refresh rate change".into()))
        }
    }

    fn set_orientation(&self, connector: Option<&str>, orientation: Orientation) -> Result<()> {
        let snap = self.snapshot()?;
        let target = match connector {
            Some(c) => pick_target(&snap, Some(c), false)?,
            None => snap
                .externals
                .first()
                .or(snap.builtin.as_ref())
                .ok_or_else(|| Error::Failure("No display to rotate".into()))?,
        };
        let status = match self.0 {
            WlrootsKind::Hyprland => Command::new("hyprctl")
                .args([
                    "keyword",
                    "monitor",
                    &format!(
                        "{},preferred,auto,auto,transform,{}",
                        target.connector, orientation as u8
                    ),
                ])
                .status(),
            WlrootsKind::Sway => {
                let t = match orientation {
                    Orientation::Normal => "normal",
                    Orientation::Rotate90 => "90",
                    Orientation::Rotate180 => "180",
                    Orientation::Rotate270 => "270",
                };
                Command::new("swaymsg")
                    .args(["output", &target.connector, "transform", t])
                    .status()
            }
            WlrootsKind::WlrRandr => {
                let t = match orientation {
                    Orientation::Normal => "normal",
                    Orientation::Rotate90 => "90",
                    Orientation::Rotate180 => "180",
                    Orientation::Rotate270 => "270",
                };
                Command::new("wlr-randr")
                    .args(["--output", &target.connector, "--transform", t])
                    .status()
            }
        }
        .map_err(|e| Error::Failure(e.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Failure("Compositor rejected display rotation".into()))
        }
    }
}

pub fn parse_hyprctl_json(json_str: &str) -> Result<TopologySnapshot> {
    let list: Vec<Value> = serde_json::from_str(json_str)
        .map_err(|e| Error::Failure(format!("Invalid hyprctl JSON: {e}")))?;
    let mut snap = TopologySnapshot {
        backend_name: "Hyprland",
        supports_refresh_switch: true,
        supports_rotation: true,
        ..Default::default()
    };

    for item in list {
        if item.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let Some(conn) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let is_builtin = is_builtin_connector_name(conn);
        let w = item.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let h = item.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let cur_hz = item
            .get("refreshRate")
            .and_then(|v| v.as_f64())
            .filter(|hz| *hz > 0.0)
            .map(|hz| hz.round() as i32);
        let make = item.get("make").and_then(|v| v.as_str()).unwrap_or("");
        let model = item.get("model").and_then(|v| v.as_str()).unwrap_or("");
        let serial = item.get("serial").and_then(|v| v.as_str()).unwrap_or("");

        let mut all_modes = Vec::new();
        if let Some(modes) = item.get("availableModes").and_then(|v| v.as_array()) {
            for m in modes {
                if let Some(text) = m.as_str() {
                    if let Some((mw, mh, mhz)) = parse_mode_str(text) {
                        all_modes.push(TopologyMode {
                            id: text.to_string(),
                            width: mw,
                            height: mh,
                            refresh_hz: mhz,
                        });
                    }
                }
            }
        }
        let (low_hz, mid_hz, high_hz, refresh_modes) = compute_refresh_tiers(all_modes, w, h);
        let mon = TopologyMonitor {
            connector: conn.to_string(),
            drm_device: None,
            display_name: format_display_name(conn, None, make, model, is_builtin),
            is_builtin,
            hint: MonitorHint {
                vendor: make.to_string(),
                model: model.to_string(),
                serial: serial.to_string(),
                ..Default::default()
            },
            current_hz: cur_hz,
            low_hz,
            mid_hz,
            high_hz,
            current_mode_id: None,
            current_width: w,
            current_height: h,
            refresh_modes,
        };
        if is_builtin && snap.builtin.is_none() {
            snap.builtin = Some(mon);
        } else if !is_builtin {
            snap.externals.push(mon);
        }
    }
    Ok(snap)
}

pub fn parse_wlr_outputs_json(
    json_str: &str,
    backend_name: &'static str,
) -> Result<TopologySnapshot> {
    let list: Vec<Value> = serde_json::from_str(json_str)
        .map_err(|e| Error::Failure(format!("Invalid wlroots outputs JSON: {e}")))?;
    let mut snap = TopologySnapshot {
        backend_name,
        supports_refresh_switch: true,
        supports_rotation: true,
        ..Default::default()
    };

    for item in list {
        if item.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        let Some(conn) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let is_builtin = is_builtin_connector_name(conn);
        let make = item.get("make").and_then(|v| v.as_str()).unwrap_or("");
        let model = item.get("model").and_then(|v| v.as_str()).unwrap_or("");
        let serial = item.get("serial").and_then(|v| v.as_str()).unwrap_or("");

        let mut all_modes = Vec::new();
        let mut active_w = 0;
        let mut active_h = 0;
        let mut cur_hz = None;

        if let Some(modes) = item.get("modes").and_then(|v| v.as_array()) {
            for m in modes {
                let w = m.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let h = m.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let raw_r = m.get("refresh").and_then(|v| v.as_f64()).unwrap_or(0.0);
                // Sway uses integer millihertz (e.g. 60000); wlr-randr uses Hz (e.g. 60.0).
                let hz = if raw_r > 1_000.0 { raw_r / 1_000.0 } else { raw_r };
                if m.get("current").and_then(|v| v.as_bool()) == Some(true) {
                    active_w = w;
                    active_h = h;
                    if hz > 0.0 {
                        cur_hz = Some(hz.round() as i32);
                    }
                }
                all_modes.push(TopologyMode {
                    id: format!("{w}x{h}@{hz:.3}"),
                    width: w,
                    height: h,
                    refresh_hz: hz,
                });
            }
        }
        if active_w == 0 {
            if let Some(cur) = item.get("current_mode") {
                active_w = cur.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                active_h = cur.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let raw_r = cur.get("refresh").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let hz = if raw_r > 1_000.0 { raw_r / 1_000.0 } else { raw_r };
                if hz > 0.0 {
                    cur_hz = Some(hz.round() as i32);
                }
            }
        }

        let (low_hz, mid_hz, high_hz, refresh_modes) =
            compute_refresh_tiers(all_modes, active_w, active_h);
        let mon = TopologyMonitor {
            connector: conn.to_string(),
            drm_device: None,
            display_name: format_display_name(conn, None, make, model, is_builtin),
            is_builtin,
            hint: MonitorHint {
                vendor: make.to_string(),
                model: model.to_string(),
                serial: serial.to_string(),
                ..Default::default()
            },
            current_hz: cur_hz,
            low_hz,
            mid_hz,
            high_hz,
            current_mode_id: None,
            current_width: active_w,
            current_height: active_h,
            refresh_modes,
        };
        if is_builtin && snap.builtin.is_none() {
            snap.builtin = Some(mon);
        } else if !is_builtin {
            snap.externals.push(mon);
        }
    }
    Ok(snap)
}

fn parse_mode_str(s: &str) -> Option<(i32, i32, f64)> {
    let (res, rest) = s.split_once('@')?;
    let (w, h) = res.split_once('x')?;
    let hz_str = rest.trim_end_matches("Hz").trim();
    Some((w.parse().ok()?, h.parse().ok()?, hz_str.parse().ok()?))
}

fn pick_target<'a>(
    snap: &'a TopologySnapshot,
    connector: Option<&str>,
    builtin: bool,
) -> Result<&'a TopologyMonitor> {
    if let Some(conn) = connector {
        return snap
            .externals
            .iter()
            .find(|m| m.connector.eq_ignore_ascii_case(conn))
            .or_else(|| {
                snap.builtin
                    .as_ref()
                    .filter(|b| b.connector.eq_ignore_ascii_case(conn))
            })
            .ok_or_else(|| Error::Failure(format!("Display '{conn}' not found")));
    }
    if builtin {
        snap.builtin
            .as_ref()
            .ok_or_else(|| Error::Failure("Built-in display not found".into()))
    } else {
        snap.externals
            .first()
            .or(snap.builtin.as_ref())
            .ok_or_else(|| Error::Failure("No active display found".into()))
    }
}
