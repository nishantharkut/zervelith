use std::process::Command;

use ddcci_linux::{drm_edid_for_connector, MonitorHint};
use zbus::{Error, Result};

use super::topology::{
    compute_refresh_tiers, format_display_name, is_builtin_connector_name, Orientation,
    TopologyBackend, TopologyMode, TopologyMonitor, TopologySnapshot,
};

/// Universal X11 fallback using `xrandr` (i3, XFCE, MATE, Cinnamon).
pub struct XrandrBackend;

impl XrandrBackend {
    pub fn is_available() -> bool {
        std::env::var_os("DISPLAY").is_some()
            && std::env::var_os("WAYLAND_DISPLAY").is_none()
            && Command::new("xrandr")
                .arg("--query")
                .output()
                .is_ok_and(|o| o.status.success())
    }
}

impl TopologyBackend for XrandrBackend {
    fn backend_name(&self) -> &'static str {
        "X11 (xrandr)"
    }

    fn snapshot(&self) -> Result<TopologySnapshot> {
        let out = Command::new("xrandr")
            .arg("--query")
            .output()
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
    ) -> Result<()> {
        let snap = self.snapshot()?;
        let target = if let Some(conn) = connector {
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
        .ok_or_else(|| Error::Failure("Display target not found in xrandr".into()))?;

        let mode = target
            .refresh_modes
            .iter()
            .find(|m| m.refresh_hz.round() as i32 == selected_hz)
            .ok_or_else(|| Error::Failure("Requested refresh rate unavailable".into()))?;
        let status = Command::new("xrandr")
            .args([
                "--output",
                &target.connector,
                "--mode",
                &mode.id,
                "--rate",
                &format!("{:.2}", mode.refresh_hz),
            ])
            .status()
            .map_err(|e| Error::Failure(e.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Failure("xrandr failed to set refresh rate".into()))
        }
    }

    fn set_orientation(&self, connector: Option<&str>, orientation: Orientation) -> Result<()> {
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
        let status = Command::new("xrandr")
            .args(["--output", &target.connector, "--rotate", rot])
            .status()
            .map_err(|e| Error::Failure(e.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Failure("xrandr rotation failed".into()))
        }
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
        active_w: i32,
        active_h: i32,
        active_hz: Option<i32>,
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
            current_hz: p.active_hz,
            low_hz,
            mid_hz,
            high_hz,
            current_mode_id: None,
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
            if state == "connected" && line.contains('+') {
                cur = Some(Pending {
                    connector: name.to_string(),
                    active_w: 0,
                    active_h: 0,
                    active_hz: None,
                    modes: Vec::new(),
                });
            }
        } else if let Some(ref mut pending) = cur {
            let mut parts = line.split_whitespace();
            let Some(res) = parts.next() else { continue };
            let Some((w, h)) = res.split_once('x').and_then(|(a, b)| {
                Some((a.parse::<i32>().ok()?, b.parse::<i32>().ok()?))
            }) else {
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
                        if is_cur {
                            pending.active_w = w;
                            pending.active_h = h;
                            pending.active_hz = Some(hz.round() as i32);
                        }
                        pending.modes.push(TopologyMode {
                            id: res.to_string(),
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
