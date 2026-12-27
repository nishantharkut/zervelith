use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use zbus::blocking::{connection::Builder, Proxy};
use zbus::proxy::CacheProperties;

use crate::models::BatteryInfo;

const UPOWER_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub struct BatteryScanner {
    root: PathBuf,
}

impl BatteryScanner {
    pub fn new() -> Self {
        Self::at("/sys/class/power_supply")
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn read_battery(&self) -> Option<BatteryInfo> {
        let mut paths: Vec<_> = fs::read_dir(&self.root)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        for path in paths {
            let read = |name: &str| {
                fs::read_to_string(path.join(name))
                    .ok()
                    .map(|v| v.trim().to_string())
            };
            if read("type").as_deref() != Some("Battery")
                || read("scope").as_deref() == Some("Device")
                || read("present").as_deref() == Some("0")
            {
                continue;
            }

            let percent = |name| read(name)?.parse::<u8>().ok().filter(|p| *p <= 100);
            let number = |name| read(name)?.parse::<i64>().ok().map(|v| v as f64);
            let status = read("status");
            let watts = number("power_now").map(|p| p / 1_000_000.0).or_else(|| {
                Some(number("current_now")? * number("voltage_now")? / 1_000_000_000_000.0)
            });
            let power_watts = match (status.as_deref(), watts) {
                (Some("Charging"), Some(w)) => Some(w.abs() as f32),
                (Some("Discharging"), Some(w)) => Some(-w.abs() as f32),
                _ => None,
            };

            let health = |full, design| {
                let full = number(full)?;
                let design = number(design)?;
                (full > 0.0 && design > 0.0).then_some((100.0 * full / design) as f32)
            };

            return Some(BatteryInfo {
                capacity_percent: percent("capacity"),
                charge_limit_percent: percent("charge_control_end_threshold"),
                status,
                power_watts,
                health_percent: health("energy_full", "energy_full_design")
                    .or_else(|| health("charge_full", "charge_full_design")),
                cycle_count: read("cycle_count").and_then(|value| value.parse().ok()),
            });
        }
        None
    }

    /// Reads external power state from sysfs (`Mains` + external USB-C PD chargers),
    /// returning `None` (`Unknown`) if absent, unreadable, or inputs disagree.
    pub fn ac_online(&self) -> Option<bool> {
        let mut paths: Vec<_> = fs::read_dir(&self.root)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .collect();
        paths.sort();

        let mut external_seen = false;
        let mut any_online = false;
        let mut unknown = false;
        for path in paths {
            let read = |name: &str| {
                fs::read_to_string(path.join(name))
                    .ok()
                    .map(|v| v.trim().to_string())
            };
            if read("scope").as_deref() == Some("Device") || read("present").as_deref() == Some("0")
            {
                continue;
            }
            let kind = read("type");
            let is_external = match kind.as_deref() {
                Some("Mains") => true,
                Some("USB_PD" | "USB_PD_DRP" | "USB_PD_PPS" | "USB_C") => true,
                Some(k) if k.starts_with("USB") => {
                    read("usb_type").as_deref().is_some_and(is_active_pd_type)
                }
                _ => false,
            };
            if !is_external {
                continue;
            }
            external_seen = true;
            match read("online").as_deref() {
                // Linux reports 2 for an online programmable voltage supply.
                Some("1" | "2") => any_online = true,
                Some("0") => {}
                _ => unknown = true,
            }
        }
        if any_online {
            return Some(true);
        }
        (external_seen && !unknown).then_some(false)
    }
}

fn is_active_pd_type(usb_type: &str) -> bool {
    let mut listed = usb_type.split_whitespace();
    let selected = listed.find_map(|entry| entry.strip_prefix('[')?.strip_suffix(']'));
    matches!(
        selected.unwrap_or(usb_type),
        "PD" | "PD_DRP" | "PD_PPS" | "PPS"
    )
}

impl Default for BatteryScanner {
    fn default() -> Self {
        Self::new()
    }
}

/// Combines UPower `OnBattery` (preferred) with sysfs external power, preserving `Unknown` (`None`) on disagreement.
pub fn combine_power_sources(
    upower_on_battery: Option<bool>,
    sysfs_ac_online: Option<bool>,
) -> Option<bool> {
    match (upower_on_battery.map(|on_bat| !on_bat), sysfs_ac_online) {
        (Some(up), Some(sys)) => (up == sys).then_some(up),
        (Some(up), None) => Some(up),
        (None, sys) => sys,
    }
}

/// Reads UPower `OnBattery` from the system bus and reconciles it with sysfs external power.
pub fn system_ac_online() -> Option<bool> {
    let sysfs = BatteryScanner::new().ac_online();
    let upower = read_upower_on_battery_default();
    combine_power_sources(upower, sysfs)
}

fn read_upower_on_battery_default() -> Option<bool> {
    let conn = Builder::system()
        .ok()?
        .method_timeout(UPOWER_TIMEOUT)
        .build()
        .ok()?;
    read_upower_on_battery_on(&conn)
}

pub fn read_upower_on_battery_on(conn: &zbus::blocking::Connection) -> Option<bool> {
    let proxy: Proxy<'_> = zbus::blocking::proxy::Builder::new(conn)
        .destination("org.freedesktop.UPower")
        .ok()?
        .path("/org/freedesktop/UPower")
        .ok()?
        .interface("org.freedesktop.UPower")
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .ok()?;
    proxy.get_property::<bool>("OnBattery").ok()
}
