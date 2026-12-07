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

    pub fn raw_for_percent(&self, percent: i32) -> u32 {
        let clamped = percent.clamp(5, 100);
        let scaled =
            (f64::from(self.max_brightness) * f64::from(clamped) / 100.0).round() as u32;
        scaled.clamp(1, self.max_brightness)
    }
}

pub fn discover_backlight() -> Option<BacklightDevice> {
    discover_backlight_in(Path::new("/sys/class/backlight"))
}

pub fn discover_backlight_in(root: &Path) -> Option<BacklightDevice> {
    let entries = fs::read_dir(root).ok()?;
    let mut best: Option<(u8, BacklightDevice)> = None;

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
        let actual_brightness = read_u32(&path.join("actual_brightness"))
            .map(|value| value.min(max_brightness));
        let kind = fs::read_to_string(path.join("type"))
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        let priority = match kind.as_str() {
            "firmware" => 0,
            "platform" => 1,
            _ => 2,
        };
        let dev = BacklightDevice {
            dir_name,
            kind,
            max_brightness,
            current_brightness,
            actual_brightness,
        };
        let replace = match &best {
            None => true,
            Some((best_prio, best_dev)) => {
                (priority, &dev.dir_name) < (*best_prio, &best_dev.dir_name)
            }
        };
        if replace {
            best = Some((priority, dev));
        }
    }

    best.map(|(_, dev)| dev)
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
