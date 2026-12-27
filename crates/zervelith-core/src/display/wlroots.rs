use std::collections::HashMap;
use std::process::Command;

use ddcci_linux::{command::run_bounded, drm_edid_for_connector, MonitorHint};
use serde_json::Value;
use zbus::{Error, Result};

use super::tool::{run_change, selects_backend, COMPOSITOR_TIMEOUT};

use super::topology::{
    compute_refresh_tiers, format_display_name, is_builtin_connector_name, DisplayApplyStatus,
    Orientation, TopologyBackend, TopologyMode, TopologyMonitor, TopologySnapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WlrootsKind {
    Hyprland,
    Sway,
    WlrRandr,
}

#[derive(Debug, Clone, PartialEq)]
struct HyprPlacement {
    x: i32,
    y: i32,
    scale: f64,
    transform: u8,
    width: i32,
    height: i32,
    refresh_hz: f64,
    mirror_of: Option<String>,
}

pub(crate) trait WlrCommandRunner {
    fn query_outputs(&self, kind: WlrootsKind) -> Result<String>;
    fn apply_command(&self, prog: &str, args: &[String]) -> Result<()>;
}

struct RealWlrRunner;

impl WlrCommandRunner for RealWlrRunner {
    fn query_outputs(&self, kind: WlrootsKind) -> Result<String> {
        let (prog, args): (&str, &[&str]) = match kind {
            WlrootsKind::Hyprland => ("hyprctl", &["monitors", "-j"]),
            WlrootsKind::Sway => ("swaymsg", &["-t", "get_outputs", "-r"]),
            WlrootsKind::WlrRandr => ("wlr-randr", &["--json"]),
        };
        let out = run_bounded(Command::new(prog).args(args), COMPOSITOR_TIMEOUT)
            .map_err(|e| Error::Failure(format!("Failed to execute {prog}: {e}")))?;
        if !out.status.success() {
            return Err(Error::Failure(format!("{prog} query failed")));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn apply_command(&self, prog: &str, args: &[String]) -> Result<()> {
        let status = run_change(Command::new(prog).args(args), COMPOSITOR_TIMEOUT, |e| {
            format!("Failed to execute {prog}: {e}")
        })?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Failure(format!("{prog} rejected display change")))
        }
    }
}

/// Wayland wlroots compositor backend supporting Hyprland, Sway, COSMIC, river, and labwc.
pub struct WlrootsBackend(pub WlrootsKind);

impl WlrootsBackend {
    pub fn detect() -> Option<Self> {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
            && selects_backend(run_bounded(
                Command::new("hyprctl").args(["monitors", "-j"]),
                COMPOSITOR_TIMEOUT,
            ))
        {
            return Some(Self(WlrootsKind::Hyprland));
        }
        if std::env::var_os("SWAYSOCK").is_some()
            && selects_backend(run_bounded(
                Command::new("swaymsg").args(["-t", "get_outputs", "-r"]),
                COMPOSITOR_TIMEOUT,
            ))
        {
            return Some(Self(WlrootsKind::Sway));
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && selects_backend(run_bounded(
                Command::new("wlr-randr").arg("--json"),
                COMPOSITOR_TIMEOUT,
            ))
        {
            return Some(Self(WlrootsKind::WlrRandr));
        }
        None
    }

    fn apply_mode_with(
        &self,
        connector: Option<&str>,
        builtin: bool,
        selected_hz: Option<i32>,
        mode_id: Option<&str>,
        runner: &dyn WlrCommandRunner,
    ) -> Result<DisplayApplyStatus> {
        let raw = runner.query_outputs(self.0)?;
        let (snap, hypr_meta) = parse_for_kind(self.0, &raw)?;
        let target = pick_target(&snap, connector, builtin)?;

        let mode = if let Some(id) = mode_id {
            target
                .refresh_modes
                .iter()
                .find(|m| m.id == id)
                .ok_or_else(|| Error::Failure("Requested mode ID unavailable".into()))?
        } else if let Some(hz) = selected_hz {
            target
                .refresh_modes
                .iter()
                .find(|m| m.refresh_hz.round() as i32 == hz)
                .ok_or_else(|| Error::Failure("Requested refresh rate unavailable".into()))?
        } else {
            return Err(Error::Failure("No display mode specified".into()));
        };

        let (prog, args) = match self.0 {
            WlrootsKind::Hyprland => {
                let spec = build_hyprland_monitor_spec(
                    &target.connector,
                    hypr_meta.get(&target.connector),
                    Some(format!(
                        "{}x{}@{:.2}",
                        mode.width, mode.height, mode.refresh_hz
                    )),
                    None,
                );
                ("hyprctl", vec!["keyword".into(), "monitor".into(), spec])
            }
            WlrootsKind::Sway => (
                "swaymsg",
                vec![
                    "output".into(),
                    target.connector.clone(),
                    "mode".into(),
                    mode.id.clone(),
                ],
            ),
            WlrootsKind::WlrRandr => (
                "wlr-randr",
                vec![
                    "--output".into(),
                    target.connector.clone(),
                    "--mode".into(),
                    format!("{}x{}@{:.3}Hz", mode.width, mode.height, mode.refresh_hz),
                ],
            ),
        };
        runner.apply_command(prog, &args)?;

        let after_raw = runner.query_outputs(self.0)?;
        let (after_snap, _) = parse_for_kind(self.0, &after_raw)?;
        let updated = pick_target(&after_snap, Some(&target.connector), builtin)?;
        if updated.current_mode_id.as_deref() != Some(mode.id.as_str()) {
            return Err(Error::Failure(
                "Compositor rejected or reverted the display mode change".into(),
            ));
        }
        Ok(DisplayApplyStatus::Applied)
    }

    fn apply_orientation_with(
        &self,
        connector: Option<&str>,
        orientation: Orientation,
        runner: &dyn WlrCommandRunner,
    ) -> Result<DisplayApplyStatus> {
        let raw = runner.query_outputs(self.0)?;
        let (snap, hypr_meta) = parse_for_kind(self.0, &raw)?;
        let target = match connector {
            Some(c) => pick_target(&snap, Some(c), false)?,
            None => snap
                .externals
                .first()
                .or(snap.builtin.as_ref())
                .ok_or_else(|| Error::Failure("No display to rotate".into()))?,
        };
        let (prog, args) = match self.0 {
            WlrootsKind::Hyprland => {
                let spec = build_hyprland_monitor_spec(
                    &target.connector,
                    hypr_meta.get(&target.connector),
                    None,
                    Some(orientation as u8),
                );
                ("hyprctl", vec!["keyword".into(), "monitor".into(), spec])
            }
            WlrootsKind::Sway => (
                "swaymsg",
                vec![
                    "output".into(),
                    target.connector.clone(),
                    "transform".into(),
                    orientation_to_wlr_str(orientation).into(),
                ],
            ),
            WlrootsKind::WlrRandr => (
                "wlr-randr",
                vec![
                    "--output".into(),
                    target.connector.clone(),
                    "--transform".into(),
                    orientation_to_wlr_str(orientation).into(),
                ],
            ),
        };
        runner.apply_command(prog, &args)?;

        let after_raw = runner.query_outputs(self.0)?;
        let (after_snap, _) = parse_for_kind(self.0, &after_raw)?;
        let updated = pick_target(&after_snap, Some(&target.connector), target.is_builtin)?;
        if updated.orientation != Some(orientation) {
            return Err(Error::Failure(
                "Compositor rejected or reverted the orientation change".into(),
            ));
        }
        Ok(DisplayApplyStatus::Applied)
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
        let raw = RealWlrRunner.query_outputs(self.0)?;
        let (mut snap, _) = parse_for_kind(self.0, &raw)?;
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
    ) -> Result<DisplayApplyStatus> {
        self.apply_mode_with(connector, builtin, Some(selected_hz), None, &RealWlrRunner)
    }

    fn set_mode_by_id(
        &self,
        connector: Option<&str>,
        builtin: bool,
        mode_id: &str,
    ) -> Result<DisplayApplyStatus> {
        self.apply_mode_with(connector, builtin, None, Some(mode_id), &RealWlrRunner)
    }

    fn set_orientation(
        &self,
        connector: Option<&str>,
        orientation: Orientation,
    ) -> Result<DisplayApplyStatus> {
        self.apply_orientation_with(connector, orientation, &RealWlrRunner)
    }
}

fn parse_for_kind(
    kind: WlrootsKind,
    json_str: &str,
) -> Result<(TopologySnapshot, HashMap<String, HyprPlacement>)> {
    match kind {
        WlrootsKind::Hyprland => parse_hyprctl_with_meta(json_str),
        WlrootsKind::Sway => Ok((parse_sway_outputs_json(json_str)?, HashMap::new())),
        WlrootsKind::WlrRandr => Ok((parse_wlr_randr_json(json_str)?, HashMap::new())),
    }
}

fn build_hyprland_monitor_spec(
    connector: &str,
    meta: Option<&HyprPlacement>,
    new_mode: Option<String>,
    new_transform: Option<u8>,
) -> String {
    let Some(m) = meta else {
        let mode = new_mode.unwrap_or_else(|| "preferred".into());
        let mut s = format!("{connector},{mode},auto,auto");
        if let Some(tr) = new_transform {
            s.push_str(&format!(",transform,{tr}"));
        }
        return s;
    };
    let mode = new_mode.unwrap_or_else(|| format!("{}x{}@{:.2}", m.width, m.height, m.refresh_hz));
    let pos = format!("{}x{}", m.x, m.y);
    let scale = format!("{:.3}", m.scale)
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string();
    let tr = new_transform.unwrap_or(m.transform);
    let mut spec = format!("{connector},{mode},{pos},{scale},transform,{tr}");
    if let Some(ref master) = m.mirror_of {
        spec.push_str(&format!(",mirror,{master}"));
    }
    spec
}

fn orientation_to_wlr_str(orientation: Orientation) -> &'static str {
    match orientation {
        Orientation::Normal => "normal",
        Orientation::Rotate90 => "90",
        Orientation::Rotate180 => "180",
        Orientation::Rotate270 => "270",
    }
}

fn parse_wlr_transform(s: Option<&str>) -> Option<Orientation> {
    match s? {
        "normal" => Some(Orientation::Normal),
        "90" => Some(Orientation::Rotate90),
        "180" => Some(Orientation::Rotate180),
        "270" => Some(Orientation::Rotate270),
        _ => None,
    }
}

pub fn parse_hyprctl_json(json_str: &str) -> Result<TopologySnapshot> {
    parse_hyprctl_with_meta(json_str).map(|(snap, _)| snap)
}

fn parse_hyprctl_with_meta(
    json_str: &str,
) -> Result<(TopologySnapshot, HashMap<String, HyprPlacement>)> {
    let list: Vec<Value> = serde_json::from_str(json_str)
        .map_err(|e| Error::Failure(format!("Invalid hyprctl JSON: {e}")))?;
    let mut snap = TopologySnapshot {
        backend_name: "Hyprland",
        supports_refresh_switch: true,
        supports_rotation: true,
        ..Default::default()
    };
    let mut placements = HashMap::new();
    let mut mirror_masters: HashMap<String, Vec<String>> = HashMap::new();

    for item in &list {
        if item.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let Some(conn) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(master) = item
            .get("mirrorOf")
            .and_then(|v| v.as_str())
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("none"))
        {
            snap.mirrored = true;
            mirror_masters
                .entry(master.to_string())
                .or_insert_with(|| vec![master.to_string()])
                .push(conn.to_string());
        }
    }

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
        let raw_hz = item
            .get("refreshRate")
            .and_then(|v| v.as_f64())
            .filter(|hz| *hz > 0.0);
        let cur_hz = raw_hz.map(|hz| hz.round() as i32);
        let x = item.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let y = item.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let scale = item.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0);
        let transform = item.get("transform").and_then(|v| v.as_i64()).unwrap_or(0) as u8;
        let orientation = Orientation::from_id(i32::from(transform));
        let mirror_of = item
            .get("mirrorOf")
            .and_then(|v| v.as_str())
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("none"))
            .map(str::to_string);

        placements.insert(
            conn.to_string(),
            HyprPlacement {
                x,
                y,
                scale,
                transform,
                width: w,
                height: h,
                refresh_hz: raw_hz.unwrap_or(60.0),
                mirror_of: mirror_of.clone(),
            },
        );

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
        let current_mode_id = raw_hz.and_then(|hz| {
            refresh_modes
                .iter()
                .filter(|m| m.width == w && m.height == h)
                .min_by(|a, b| {
                    (a.refresh_hz - hz)
                        .abs()
                        .total_cmp(&(b.refresh_hz - hz).abs())
                })
                .filter(|m| (m.refresh_hz - hz).abs() < 0.05)
                .map(|m| m.id.clone())
        });
        let mirror_group = mirror_of
            .as_ref()
            .and_then(|master| mirror_masters.get(master))
            .or_else(|| mirror_masters.get(conn))
            .cloned()
            .unwrap_or_default();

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
            orientation,
            mirror_group,
            current_hz: cur_hz,
            low_hz,
            mid_hz,
            high_hz,
            current_mode_id,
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
    Ok((snap, placements))
}

/// Parses `swaymsg -t get_outputs -r` using Sway's `active` flag and `current_mode` object.
pub fn parse_sway_outputs_json(json_str: &str) -> Result<TopologySnapshot> {
    let list: Vec<Value> = serde_json::from_str(json_str)
        .map_err(|e| Error::Failure(format!("Invalid swaymsg outputs JSON: {e}")))?;
    let mut snap = TopologySnapshot {
        backend_name: "Sway",
        supports_refresh_switch: true,
        supports_rotation: true,
        ..Default::default()
    };

    for item in list {
        if item.get("active").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        let Some(conn) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let is_builtin = is_builtin_connector_name(conn);
        let make = item.get("make").and_then(|v| v.as_str()).unwrap_or("");
        let model = item.get("model").and_then(|v| v.as_str()).unwrap_or("");
        let serial = item.get("serial").and_then(|v| v.as_str()).unwrap_or("");
        let orientation = parse_wlr_transform(item.get("transform").and_then(|v| v.as_str()));

        let cur_obj = item.get("current_mode");
        let cur_w = cur_obj
            .and_then(|c| c.get("width"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;
        let cur_h = cur_obj
            .and_then(|c| c.get("height"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;
        let cur_mhz = cur_obj
            .and_then(|c| c.get("refresh"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let cur_hz_f64 = cur_mhz as f64 / 1_000.0;
        let cur_hz = (cur_hz_f64 > 0.0).then(|| cur_hz_f64.round() as i32);
        let current_mode_id = (cur_w > 0 && cur_h > 0 && cur_mhz > 0)
            .then(|| format!("{cur_w}x{cur_h}@{cur_hz_f64:.3}Hz"));

        let mut all_modes = Vec::new();
        if let Some(modes) = item.get("modes").and_then(|v| v.as_array()) {
            for m in modes {
                let w = m.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let h = m.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let r_mhz = m.get("refresh").and_then(|v| v.as_i64()).unwrap_or(0);
                let hz = r_mhz as f64 / 1_000.0;
                if w > 0 && h > 0 && hz > 0.0 {
                    all_modes.push(TopologyMode {
                        id: format!("{w}x{h}@{hz:.3}Hz"),
                        width: w,
                        height: h,
                        refresh_hz: hz,
                    });
                }
            }
        }

        let (low_hz, mid_hz, high_hz, refresh_modes) =
            compute_refresh_tiers(all_modes, cur_w, cur_h);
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
            orientation,
            mirror_group: Vec::new(),
            current_hz: cur_hz,
            low_hz,
            mid_hz,
            high_hz,
            current_mode_id,
            current_width: cur_w,
            current_height: cur_h,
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

/// Parses `wlr-randr --json` independently using `enabled` and `modes[].current`.
pub fn parse_wlr_randr_json(json_str: &str) -> Result<TopologySnapshot> {
    let list: Vec<Value> = serde_json::from_str(json_str)
        .map_err(|e| Error::Failure(format!("Invalid wlr-randr JSON: {e}")))?;
    let mut snap = TopologySnapshot {
        backend_name: "wlroots (wlr-randr)",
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
        let orientation = parse_wlr_transform(item.get("transform").and_then(|v| v.as_str()));

        let mut all_modes = Vec::new();
        let mut active_w = 0;
        let mut active_h = 0;
        let mut cur_hz = None;
        let mut current_mode_id = None;

        if let Some(modes) = item.get("modes").and_then(|v| v.as_array()) {
            for m in modes {
                let w = m.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let h = m.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let hz = m.get("refresh").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let id = format!("{w}x{h}@{hz:.3}Hz");
                if m.get("current").and_then(|v| v.as_bool()) == Some(true) {
                    active_w = w;
                    active_h = h;
                    if hz > 0.0 {
                        cur_hz = Some(hz.round() as i32);
                        current_mode_id = Some(id.clone());
                    }
                }
                if w > 0 && h > 0 && hz > 0.0 {
                    all_modes.push(TopologyMode {
                        id,
                        width: w,
                        height: h,
                        refresh_hz: hz,
                    });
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
            orientation,
            mirror_group: Vec::new(),
            current_hz: cur_hz,
            low_hz,
            mid_hz,
            high_hz,
            current_mode_id,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct SpyWlrRunner {
        queries: RefCell<Vec<String>>,
        commands: RefCell<Vec<(String, Vec<String>)>>,
    }

    impl WlrCommandRunner for SpyWlrRunner {
        fn query_outputs(&self, _kind: WlrootsKind) -> Result<String> {
            Ok(self.queries.borrow_mut().remove(0))
        }

        fn apply_command(&self, prog: &str, args: &[String]) -> Result<()> {
            self.commands
                .borrow_mut()
                .push((prog.into(), args.to_vec()));
            Ok(())
        }
    }

    #[test]
    fn hyprland_preserves_placement_scale_transform_and_rejects_reverts() {
        let initial = r#"[
            {
                "name": "DP-2",
                "width": 2560, "height": 1440, "refreshRate": 59.95,
                "x": 1920, "y": 120, "scale": 1.25, "transform": 1,
                "mirrorOf": "none", "disabled": false,
                "make": "DEL", "model": "U2723QE", "serial": "S1",
                "availableModes": ["2560x1440@59.95Hz", "2560x1440@60.00Hz", "2560x1440@120.00Hz"]
            }
        ]"#;
        let updated = r#"[
            {
                "name": "DP-2",
                "width": 2560, "height": 1440, "refreshRate": 120.00,
                "x": 1920, "y": 120, "scale": 1.25, "transform": 1,
                "mirrorOf": "none", "disabled": false,
                "make": "DEL", "model": "U2723QE", "serial": "S1",
                "availableModes": ["2560x1440@59.95Hz", "2560x1440@60.00Hz", "2560x1440@120.00Hz"]
            }
        ]"#;
        let runner = SpyWlrRunner {
            queries: RefCell::new(vec![initial.into(), updated.into()]),
            commands: RefCell::new(Vec::new()),
        };
        WlrootsBackend(WlrootsKind::Hyprland)
            .apply_mode_with(Some("DP-2"), false, Some(120), None, &runner)
            .unwrap();
        let cmds = runner.commands.borrow();
        assert_eq!(cmds[0].0, "hyprctl");
        assert_eq!(
            cmds[0].1[2],
            "DP-2,2560x1440@120.00,1920x120,1.25,transform,1"
        );

        // Preserves mode, position, scale, and mirror while updating transform only!
        let rotated = updated.replace(r#""transform": 1"#, r#""transform": 3"#);
        let runner_rot = SpyWlrRunner {
            queries: RefCell::new(vec![updated.into(), rotated]),
            commands: RefCell::new(Vec::new()),
        };
        WlrootsBackend(WlrootsKind::Hyprland)
            .apply_orientation_with(Some("DP-2"), Orientation::Rotate270, &runner_rot)
            .unwrap();
        assert_eq!(
            runner_rot.commands.borrow()[0].1[2],
            "DP-2,2560x1440@120.00,1920x120,1.25,transform,3"
        );

        // Detects compositor revert cleanly when post-apply query returns old state.
        let revert_runner = SpyWlrRunner {
            queries: RefCell::new(vec![initial.into(), initial.into()]),
            commands: RefCell::new(Vec::new()),
        };
        let err = WlrootsBackend(WlrootsKind::Hyprland)
            .apply_mode_with(Some("DP-2"), false, Some(120), None, &revert_runner)
            .unwrap_err();
        assert!(err.to_string().contains("reverted"));

        // A high-precision mode can differ from the active one by less than
        // 1 Hz; an unchanged rounded rate is insufficient for confirmation.
        let same_hz_revert = SpyWlrRunner {
            queries: RefCell::new(vec![initial.into(), initial.into()]),
            commands: RefCell::new(Vec::new()),
        };
        assert!(WlrootsBackend(WlrootsKind::Hyprland)
            .apply_mode_with(
                Some("DP-2"),
                false,
                None,
                Some("2560x1440@60.00Hz"),
                &same_hz_revert
            )
            .is_err());
    }
}
