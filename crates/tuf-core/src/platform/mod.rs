pub mod power_profiles;

pub use power_profiles::{profile_from_ppd_name, profile_to_ppd_name, PowerProfilesClient};

use crate::battery::BatteryScanner;
use crate::dbus::AsusDbusClient;

/// Summarizes detected laptop/desktop firmware capabilities so UI and CLI adapt without fake errors.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SystemCapabilities {
    pub backend_name: &'static str,
    pub asusd_available: bool,
    pub power_profiles_available: bool,
    pub fan_curves_available: bool,
    pub armoury_available: bool,
    pub aura_available: bool,
    pub charge_limit_available: bool,
    pub one_shot_charge_available: bool,
    pub battery_present: bool,
}

impl SystemCapabilities {
    pub fn detect(asus: Option<&AsusDbusClient>, ppd: Option<&PowerProfilesClient>) -> Self {
        let battery = BatteryScanner::new().read_battery();
        let battery_present = battery.is_some();

        if let Some(client) = asus.filter(|c| c.get_active_profile().is_ok()) {
            return Self {
                backend_name: "asusd",
                asusd_available: true,
                power_profiles_available: ppd.is_some_and(PowerProfilesClient::is_available),
                fan_curves_available: client.active_custom_fans().is_ok(),
                armoury_available: client.get_spl_limit().is_ok()
                    || client.gpu_state().is_ok()
                    || client.get_panel_overdrive().is_ok(),
                aura_available: client.keyboard_state().is_ok(),
                charge_limit_available: client.get_charge_limit().is_ok(),
                one_shot_charge_available: true,
                battery_present,
            };
        }

        if ppd.is_some_and(PowerProfilesClient::is_available) {
            return Self {
                backend_name: "UPower PowerProfiles",
                power_profiles_available: true,
                battery_present,
                ..Default::default()
            };
        }

        Self {
            backend_name: "Linux sysfs (read-only)",
            battery_present,
            ..Default::default()
        }
    }
}
