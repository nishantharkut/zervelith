use std::process::Command;

use ddcci_linux::{command::run_bounded, drm_edid_for_connector, MonitorHint};
use zbus::{Error, Result};

use super::tool::{run_change, selects_backend, COMPOSITOR_TIMEOUT};

use super::topology::{
    compute_refresh_tiers, format_display_name, is_builtin_connector_name, DisplayApplyStatus,
    Orientation, TopologyBackend, TopologyMode, TopologyMonitor, TopologySnapshot,
};

/// Universal X11 fallback using `xrandr` (i3, XFCE, MATE, Cinnamon).
pub struct XrandrBackend;

impl XrandrBackend {
    pub fn is_available() -> bool {
        std::env::var_os("DISPLAY").is_some()
            && std::env::var_os("WAYLAND_DISPLAY").is_none()
            && selects_backend(run_bounded(
                Command::new("xrandr").arg("--query"),
                COMPOSITOR_TIMEOUT,
            ))
    }
}

impl TopologyBackend for XrandrBackend {
    fn backend_name(&self) -> &'static str {
        "X11 (xrandr)"
    }

    fn snapshot(&self) -> Result<TopologySnapshot> {
        let out = run_bounded(Command::new("xrandr").arg("--query"), COMPOSITOR_TIMEOUT)
            .map_err(|e| Error::Failure(format!("Failed to run xrandr: {e}")))?;
        if !out.status.success() {
            return Err(Error::Failure("xrandr --query failed".into()));
        }
        let mut snap = parse_xrandr_output(&String::from_utf8_lossy(&out.stdout));
        for mon in snap.builtin.iter_mut().chain(snap.externals.iter_mut()) {
            if let Some(edid) = drm_edid_for_connector(&mon.connector) {
                mon.hint = MonitorHint::from_edid(&edid);
                if !mon.is_builtin {
                    mon.display_name =
                        format_display_name(&mon.connector, None, &edid.vendor, &edid.model, false);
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
        let target = select_x11_target(&snap, connector, builtin)?;
        let mode = target
            .refresh_modes
            .iter()
            .find(|m| m.refresh_hz.round() as i32 == selected_hz)
            .ok_or_else(|| Error::Failure("Requested refresh rate unavailable".into()))?;
        self.apply_xrandr_mode(&target.connector, mode)
    }

    fn set_mode_by_id(
        &self,
        connector: Option<&str>,
        builtin: bool,
        mode_id: &str,
    ) -> Result<DisplayApplyStatus> {
        let snap = self.snapshot()?;
        let target = select_x11_target(&snap, connector, builtin)?;
        let mode = target
            .refresh_modes
            .iter()
            .find(|m| m.id == mode_id)
            .ok_or_else(|| Error::Failure("Requested mode ID unavailable".into()))?;
        self.apply_xrandr_mode(&target.connector, mode)
    }

    fn set_orientation(
        &self,
        connector: Option<&str>,
        orientation: Orientation,
    ) -> Result<DisplayApplyStatus> {
        let snap = self.snapshot()?;
        let target = match connector {
            Some(c) => snap
                .externals
                .iter()
                .find(|m| m.connector.eq_ignore_ascii_case(c))
                .or_else(|| {
                    snap.builtin
                        .as_ref()
                        .filter(|b| b.connector.eq_ignore_ascii_case(c))
                }),
            None => snap.externals.first().or(snap.builtin.as_ref()),
        }
        .ok_or_else(|| Error::Failure("No display found to rotate".into()))?;

        let rot = match orientation {
            Orientation::Normal => "normal",
            Orientation::Rotate90 => "left",
            Orientation::Rotate180 => "inverted",
            Orientation::Rotate270 => "right",
        };
        let status = run_change(
            Command::new("xrandr").args(["--output", &target.connector, "--rotate", rot]),
            COMPOSITOR_TIMEOUT,
            |e| e.to_string(),
        )?;
        if !status.success() {
            return Err(Error::Failure("xrandr rotation failed".into()));
        }
        let updated = self.snapshot()?;
        if select_x11_target(&updated, Some(&target.connector), false)?.orientation
            != Some(orientation)
        {
            return Err(Error::Failure(
                "X11 display rotation could not be verified".into(),
            ));
        }
        Ok(DisplayApplyStatus::Applied)
    }
}

fn select_x11_target<'a>(
    snap: &'a TopologySnapshot,
    connector: Option<&str>,
    builtin: bool,
) -> Result<&'a TopologyMonitor> {
    if let Some(conn) = connector {
        snap.externals
            .iter()
            .find(|m| m.connector.eq_ignore_ascii_case(conn))
            .or_else(|| {
                snap.builtin
                    .as_ref()
                    .filter(|b| b.connector.eq_ignore_ascii_case(conn))
            })
    } else if builtin {
        snap.builtin.as_ref()
    } else {
        snap.externals.first().or(snap.builtin.as_ref())
    }
    .ok_or_else(|| Error::Failure("Display target not found in xrandr".into()))
}

impl XrandrBackend {
    fn apply_xrandr_mode(
        &self,
        connector: &str,
        mode: &TopologyMode,
    ) -> Result<DisplayApplyStatus> {
        let res = format!("{}x{}", mode.width, mode.height);
        let status = run_change(
            Command::new("xrandr").args([
                "--output",
                connector,
                "--mode",
                &res,
                "--rate",
                &format!("{:.2}", mode.refresh_hz),
            ]),
            COMPOSITOR_TIMEOUT,
            |e| e.to_string(),
        )?;
        if !status.success() {
            return Err(Error::Failure("xrandr failed to set refresh rate".into()));
        }
        let updated = self.snapshot()?;
        if select_x11_target(&updated, Some(connector), false)?
            .current_mode_id
            .as_deref()
            != Some(mode.id.as_str())
        {
            return Err(Error::Failure(
                "X11 display mode could not be verified".into(),
            ));
        }
        Ok(DisplayApplyStatus::Applied)
    }
}

pub fn parse_xrandr_output(text: &str) -> TopologySnapshot {
    let mut snap = TopologySnapshot {
        backend_name: "X11 (xrandr)",
        supports_refresh_switch: true,
        supports_rotation: true,
        ..Default::default()
    };

    struct Pending {
        connector: String,
        orientation: Option<Orientation>,
        active_w: i32,
        active_h: i32,
        active_hz: Option<i32>,
        current_mode_id: Option<String>,
        modes: Vec<TopologyMode>,
    }

    let mut cur: Option<Pending> = None;
    let flush = |p: Pending, snap: &mut TopologySnapshot| {
        if p.active_w == 0 {
            return;
        }
        let is_builtin = is_builtin_connector_name(&p.connector);
        let (low_hz, mid_hz, high_hz, refresh_modes) =
            compute_refresh_tiers(p.modes, p.active_w, p.active_h);
        let mon = TopologyMonitor {
            display_name: format_display_name(&p.connector, None, "", "", is_builtin),
            connector: p.connector,
            drm_device: None,
            is_builtin,
            hint: MonitorHint::default(),
            orientation: p.orientation,
            mirror_group: Vec::new(),
            current_hz: p.active_hz,
            low_hz,
            mid_hz,
            high_hz,
            current_mode_id: p.current_mode_id,
            current_width: p.active_w,
            current_height: p.active_h,
            refresh_modes,
        };
        if is_builtin && snap.builtin.is_none() {
            snap.builtin = Some(mon);
        } else if !is_builtin {
            snap.externals.push(mon);
        }
    };

    for line in text.lines() {
        if !line.starts_with(' ') && !line.starts_with('\t') {
            if let Some(prev) = cur.take() {
                flush(prev, &mut snap);
            }
            let mut parts = line.split_whitespace();
            let Some(name) = parts.next() else { continue };
            let Some(state) = parts.next() else { continue };
            let has_geometry = line
                .split_whitespace()
                .any(|part| part.contains('x') && (part.contains('+') || part.contains('-')));
            if state == "connected" && has_geometry {
                let orientation = if line.contains(" left (") {
                    Some(Orientation::Rotate90)
                } else if line.contains(" inverted (") {
                    Some(Orientation::Rotate180)
                } else if line.contains(" right (") {
                    Some(Orientation::Rotate270)
                } else if line.contains(" (normal ") || line.contains(" normal (") {
                    Some(Orientation::Normal)
                } else {
                    None
                };
                cur = Some(Pending {
                    connector: name.to_string(),
                    orientation,
                    active_w: 0,
                    active_h: 0,
                    active_hz: None,
                    current_mode_id: None,
                    modes: Vec::new(),
                });
            }
        } else if let Some(ref mut pending) = cur {
            let mut parts = line.split_whitespace();
            let Some(res) = parts.next() else { continue };
            let Some((w, h)) = res
                .split_once('x')
                .and_then(|(a, b)| Some((a.parse::<i32>().ok()?, b.parse::<i32>().ok()?)))
            else {
                continue;
            };
            for tok in parts {
                let is_cur = tok.contains('*');
                let num_str: String = tok
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.')
                    .collect();
                if let Ok(hz) = num_str.parse::<f64>() {
                    if hz > 0.0 {
                        let id = format!("{w}x{h}@{hz:.2}");
                        if is_cur {
                            pending.active_w = w;
                            pending.active_h = h;
                            pending.active_hz = Some(hz.round() as i32);
                            pending.current_mode_id = Some(id.clone());
                        }
                        pending.modes.push(TopologyMode {
                            id,
                            width: w,
                            height: h,
                            refresh_hz: hz,
                        });
                    }
                }
            }
        }
    }
    if let Some(last) = cur.take() {
        flush(last, &mut snap);
    }
    snap
}
