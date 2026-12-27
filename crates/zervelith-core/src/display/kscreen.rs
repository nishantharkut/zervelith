use std::process::Command;

use ddcci_linux::{command::run_bounded, drm_edid_for_connector, MonitorHint};
use serde_json::Value;
use zbus::{Error, Result};

use super::tool::{run_change, selects_backend, COMPOSITOR_TIMEOUT};

use super::topology::{
    compute_refresh_tiers, format_display_name, is_builtin_connector_name, DisplayApplyStatus,
    Orientation, TopologyBackend, TopologyMode, TopologyMonitor, TopologySnapshot,
};

/// KDE Plasma (`kscreen-doctor -j`) display discovery, refresh rate, and rotation backend.
pub struct KScreenBackend;

impl KScreenBackend {
    pub fn is_available() -> bool {
        let kde_env = std::env::var("XDG_CURRENT_DESKTOP")
            .ok()
            .is_some_and(|v| v.to_ascii_uppercase().contains("KDE"))
            || std::env::var("KDE_FULL_SESSION").is_ok();
        if !kde_env {
            return false;
        }
        selects_backend(run_bounded(
            Command::new("kscreen-doctor").arg("-j"),
            COMPOSITOR_TIMEOUT,
        ))
    }
}

impl TopologyBackend for KScreenBackend {
    fn backend_name(&self) -> &'static str {
        "KDE Plasma (KScreen)"
    }

    fn snapshot(&self) -> Result<TopologySnapshot> {
        let out = run_bounded(Command::new("kscreen-doctor").arg("-j"), COMPOSITOR_TIMEOUT)
            .map_err(|e| Error::Failure(format!("Failed to execute kscreen-doctor: {e}")))?;
        if !out.status.success() {
            return Err(Error::Failure("kscreen-doctor -j failed".into()));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut snap = parse_kscreen_json(&text)?;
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
        let snap = self.snapshot()?;
        let target = select_target(&snap, connector, builtin)?;
        let mode = target
            .refresh_modes
            .iter()
            .find(|m| m.refresh_hz.round() as i32 == selected_hz)
            .ok_or_else(|| {
                Error::Failure("Requested refresh rate unavailable in KScreen".into())
            })?;
        self.set_mode_by_id(Some(&target.connector), builtin, &mode.id)
    }

    fn set_mode_by_id(
        &self,
        connector: Option<&str>,
        builtin: bool,
        mode_id: &str,
    ) -> Result<DisplayApplyStatus> {
        let snap = self.snapshot()?;
        let target = select_target(&snap, connector, builtin)?;
        let mode = target
            .refresh_modes
            .iter()
            .find(|m| m.id == mode_id)
            .ok_or_else(|| Error::Failure("Requested mode ID unavailable in KScreen".into()))?;
        let arg = format!("output.{}.mode.{}", target.connector, mode.id);
        let status = run_change(
            Command::new("kscreen-doctor").arg(&arg),
            COMPOSITOR_TIMEOUT,
            |e| format!("kscreen-doctor failed: {e}"),
        )?;
        if !status.success() {
            return Err(Error::Failure("kscreen-doctor rejected mode change".into()));
        }
        let updated = self.snapshot()?;
        if select_target(&updated, Some(&target.connector), builtin)?
            .current_mode_id
            .as_deref()
            != Some(mode_id)
        {
            return Err(Error::Failure(
                "KScreen display mode could not be verified".into(),
            ));
        }
        Ok(DisplayApplyStatus::Applied)
    }

    fn set_orientation(
        &self,
        connector: Option<&str>,
        orientation: Orientation,
    ) -> Result<DisplayApplyStatus> {
        let snap = self.snapshot()?;
        let target = match connector {
            Some(c) => select_target(&snap, Some(c), false)?,
            None => snap
                .externals
                .first()
                .or(snap.builtin.as_ref())
                .ok_or_else(|| Error::Failure("No active display to rotate".into()))?,
        };
        let rot = match orientation {
            Orientation::Normal => "normal",
            Orientation::Rotate90 => "left",
            Orientation::Rotate180 => "inverted",
            Orientation::Rotate270 => "right",
        };
        let arg = format!("output.{}.rotation.{rot}", target.connector);
        let status = run_change(
            Command::new("kscreen-doctor").arg(&arg),
            COMPOSITOR_TIMEOUT,
            |e| format!("kscreen-doctor rotation failed: {e}"),
        )?;
        if !status.success() {
            return Err(Error::Failure("kscreen-doctor rejected rotation".into()));
        }
        let updated = self.snapshot()?;
        if select_target(&updated, Some(&target.connector), false)?.orientation != Some(orientation)
        {
            return Err(Error::Failure(
                "KScreen display rotation could not be verified".into(),
            ));
        }
        Ok(DisplayApplyStatus::Applied)
    }
}

pub fn parse_kscreen_json(json_str: &str) -> Result<TopologySnapshot> {
    let val: Value = serde_json::from_str(json_str)
        .map_err(|e| Error::Failure(format!("Invalid kscreen-doctor JSON: {e}")))?;
    let outputs = val
        .get("outputs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| Error::Failure("kscreen-doctor JSON missing outputs array".into()))?;

    let mut snap = TopologySnapshot {
        backend_name: "KDE Plasma (KScreen)",
        supports_refresh_switch: true,
        supports_rotation: true,
        ..Default::default()
    };

    for out in outputs {
        if out.get("connected").and_then(|v| v.as_bool()) != Some(true)
            || out.get("enabled").and_then(|v| v.as_bool()) != Some(true)
        {
            continue;
        }
        let Some(connector) = out.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let is_builtin = is_builtin_connector_name(connector)
            || out.get("type").and_then(|v| v.as_i64()) == Some(14);
        let current_mode_id = out.get("currentModeId").and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        });

        let mut all_modes = Vec::new();
        let mut active_w = 0i32;
        let mut active_h = 0i32;
        let mut active_hz = None;

        if let Some(modes) = out.get("modes").and_then(|v| v.as_array()) {
            for mode in modes {
                let Some(id) = mode.get("id").and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                }) else {
                    continue;
                };
                let w = mode
                    .get("size")
                    .and_then(|s| s.get("width"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                let h = mode
                    .get("size")
                    .and_then(|s| s.get("height"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                let hz = mode
                    .get("refreshRate")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                if Some(&id) == current_mode_id.as_ref() {
                    active_w = w;
                    active_h = h;
                    if hz > 0.0 {
                        active_hz = Some(hz.round() as i32);
                    }
                }
                all_modes.push(TopologyMode {
                    id,
                    width: w,
                    height: h,
                    refresh_hz: hz,
                });
            }
        }

        let orientation = out
            .get("rotation")
            .and_then(|v| v.as_i64())
            .and_then(|r| match r {
                1 => Some(Orientation::Normal),
                2 => Some(Orientation::Rotate90),
                4 => Some(Orientation::Rotate180),
                8 => Some(Orientation::Rotate270),
                _ => None,
            });
        let (low_hz, mid_hz, high_hz, refresh_modes) =
            compute_refresh_tiers(all_modes, active_w, active_h);
        let display_name = format_display_name(connector, None, "", "", is_builtin);
        let mon = TopologyMonitor {
            connector: connector.to_string(),
            drm_device: None,
            display_name,
            is_builtin,
            hint: MonitorHint::default(),
            orientation,
            mirror_group: Vec::new(),
            current_hz: active_hz,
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

fn select_target<'a>(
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
