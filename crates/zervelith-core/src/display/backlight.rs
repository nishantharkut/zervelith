use ddcci_linux::connector_matches_drm;
use std::fs;
use std::path::Path;
use zbus::blocking::Connection;
use zbus::{Error, Result};

/// Discovered kernel backlight sysfs entry ranked safely (`firmware` > `platform` > `raw`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklightDevice {
    pub dir_name: String,
    pub kind: String,
    pub max_brightness: u32,
    /// Requested level used by the kernel control.
    pub current_brightness: u32,
    /// Hardware-reported output, which can use a nonlinear response.
    pub actual_brightness: Option<u32>,
    pub matched_connector: Option<String>,
}

impl BacklightDevice {
    pub fn percent(&self) -> i32 {
        if self.max_brightness == 0 {
            return 0;
        }
        (((f64::from(self.current_brightness) / f64::from(self.max_brightness)) * 100.0).round()
            as i32)
            .clamp(0, 100)
    }

    pub fn actual_percent(&self) -> Option<i32> {
        let actual = self.actual_brightness?;
        if self.max_brightness == 0 {
            return None;
        }
        Some(
            (((f64::from(actual) / f64::from(self.max_brightness)) * 100.0).round() as i32)
                .clamp(0, 100),
        )
    }

    pub fn raw_for_percent(&self, percent: i32) -> u32 {
        let clamped = percent.clamp(5, 100);
        let scaled = (f64::from(self.max_brightness) * f64::from(clamped) / 100.0).round() as u32;
        scaled.clamp(1, self.max_brightness)
    }
}

pub fn discover_backlight() -> Option<BacklightDevice> {
    discover_backlight_for(None).ok()
}

pub fn discover_backlight_in(root: &Path) -> Option<BacklightDevice> {
    discover_backlight_for_in(root, Path::new("/sys/class/drm"), None).ok()
}

/// Resolves the built-in laptop backlight device, tying it to `connector` when known and rejecting unlinked ambiguity.
pub fn discover_backlight_for(
    connector: Option<&str>,
) -> std::result::Result<BacklightDevice, String> {
    discover_backlight_for_in(
        Path::new("/sys/class/backlight"),
        Path::new("/sys/class/drm"),
        connector,
    )
}

pub fn discover_backlight_for_in(
    root: &Path,
    drm_root: &Path,
    connector: Option<&str>,
) -> std::result::Result<BacklightDevice, String> {
    let entries = fs::read_dir(root)
        .map_err(|_| "No laptop backlight sysfs directory available".to_string())?;
    let active_drm_card =
        connector.and_then(|c| ddcci_linux::drm_card_for_connector_in(drm_root, c));
    let mut candidates: Vec<(bool, u8, BacklightDevice)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(dir_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(max_brightness) = read_u32(&path.join("max_brightness")).filter(|&v| v > 0) else {
            continue;
        };
        let Some(current_brightness) = read_u32(&path.join("brightness")) else {
            continue;
        };
        let current_brightness = current_brightness.min(max_brightness);
        let actual_brightness =
            read_u32(&path.join("actual_brightness")).map(|value| value.min(max_brightness));
        let kind = fs::read_to_string(path.join("type"))
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        let priority = match kind.as_str() {
            "firmware" => 0,
            "platform" => 1,
            _ => 2,
        };
        let (matched, matched_connector) =
            backlight_matches_connector(&path, connector, active_drm_card.as_deref());
        let dev = BacklightDevice {
            dir_name,
            kind,
            max_brightness,
            current_brightness,
            actual_brightness,
            matched_connector,
        };
        candidates.push((matched, priority, dev));
    }

    if candidates.is_empty() {
        return Err("No laptop backlight device found".into());
    }

    let pool: Vec<(u8, BacklightDevice)> =
        if connector.is_some() && candidates.iter().any(|(matched, _, _)| *matched) {
            candidates
                .into_iter()
                .filter(|(matched, _, _)| *matched)
                .map(|(_, prio, dev)| (prio, dev))
                .collect()
        } else {
            candidates
                .into_iter()
                .map(|(_, prio, dev)| (prio, dev))
                .collect()
        };

    let min_prio = pool.iter().map(|(p, _)| *p).min().unwrap_or(u8::MAX);
    let mut top: Vec<BacklightDevice> = pool
        .into_iter()
        .filter(|(p, _)| *p == min_prio)
        .map(|(_, d)| d)
        .collect();
    if top.len() > 1 {
        let names: Vec<&str> = top.iter().map(|d| d.dir_name.as_str()).collect();
        return Err(format!(
            "Ambiguous laptop backlight devices ({}); cannot determine active panel",
            names.join(", ")
        ));
    }
    Ok(top.remove(0))
}

fn backlight_matches_connector(
    bl_path: &Path,
    connector: Option<&str>,
    active_drm_card: Option<&str>,
) -> (bool, Option<String>) {
    let Some(conn) = connector else {
        return (false, None);
    };
    let device_link = bl_path.join("device");
    let resolved = fs::canonicalize(&device_link)
        .or_else(|_| fs::read_link(&device_link))
        .ok();
    let Some(target) = resolved else {
        return (false, None);
    };
    for comp in target.components().rev() {
        let s = comp.as_os_str().to_string_lossy();
        if let Some((_, suffix)) = s.split_once('-') {
            if (connector_matches_drm(conn, suffix) || suffix.eq_ignore_ascii_case(conn))
                && active_drm_card.is_none_or(|card| s.starts_with(&format!("{card}-")))
            {
                return (true, Some(conn.to_string()));
            }
        }
    }
    if let Some(card) = active_drm_card {
        if target
            .components()
            .any(|c| c.as_os_str().to_string_lossy() == card)
        {
            return (true, Some(conn.to_string()));
        }
    }
    (false, None)
}

/// Writes laptop panel brightness unprivileged via `org.freedesktop.login1.Session.SetBrightness`.
pub fn set_backlight_via_logind(dir_name: &str, raw_value: u32) -> Result<()> {
    let conn = Connection::system()?;
    set_backlight_via_logind_on(&conn, dir_name, raw_value)
}

pub fn set_backlight_via_logind_on(
    conn: &Connection,
    dir_name: &str,
    raw_value: u32,
) -> Result<()> {
    let proxy: zbus::blocking::Proxy<'_> = zbus::blocking::proxy::Builder::new(conn)
        .destination("org.freedesktop.login1")?
        .path("/org/freedesktop/login1/session/auto")?
        .interface("org.freedesktop.login1.Session")?
        .build()?;
    proxy
        .call::<_, _, ()>("SetBrightness", &("backlight", dir_name, raw_value))
        .map_err(|e| Error::Failure(format!("logind SetBrightness failed: {e}")))
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}
