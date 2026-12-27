use std::env;

use zervelith_core::ddcci_linux::{drm_bus_for_connector, drm_edid_for_connector};
use zervelith_core::display::backlight::discover_backlight;
use zervelith_core::display::{DdcAccessStatus, DisplayClient};
use zervelith_core::graphics::NvidiaRuntime;
use zervelith_core::{
    evaluate_fan_verification_state, format_asusd_layer_status, format_kernel_layer_status,
    kernel_fan_modes, thermal_diagnostics::read_cpu_boost_enabled, AsusDbusClient, BatteryScanner,
    DiagnosticsStore, HwmonScanner, PowerProfilesClient, SystemCapabilities, UserCurveBackupStore,
};

/// Builds a privacy-sanitized Markdown hardware and compositor compatibility report for bug reports.
pub fn build_diagnostic_report() -> String {
    let mut lines = Vec::new();
    lines.push("### Zervelith System & Display Diagnostic Report".to_string());
    lines.push(String::new());

    let commit = option_env!("ZERVELITH_BUILD_COMMIT")
        .or(option_env!("TUF_HELPER_BUILD_COMMIT"))
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .unwrap_or("unrecorded");
    lines.push(format!(
        "- **Build:** `{}` (revision `{commit}`)",
        env!("CARGO_PKG_VERSION")
    ));

    let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
    let session_type = env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
    lines.push(format!(
        "- **Desktop / Session:** `{desktop}` (`{session_type}`)"
    ));

    let asus = AsusDbusClient::new().ok();
    let ppd = PowerProfilesClient::new().ok();
    let caps = SystemCapabilities::detect(asus.as_ref(), ppd.as_ref());
    lines.push(format!(
        "- **Platform Backend:** `{}` (asusd={}, UPower.PowerProfiles={}, battery={}, fan_curves={}, armoury={}, aura={})",
        caps.backend_name,
        caps.asusd_available,
        caps.power_profiles_available,
        caps.battery_present,
        caps.fan_curves_available,
        caps.armoury_available,
        caps.aura_available
    ));

    if let Some(bl) = discover_backlight() {
        lines.push(format!(
            "- **Backlight:** `{}` (`type={}`, `{}%`, max={})",
            bl.dir_name,
            bl.kind,
            bl.percent(),
            bl.max_brightness
        ));
    } else {
        lines.push("- **Backlight:** none detected in `/sys/class/backlight`".into());
    }

    if let Some(nv) = NvidiaRuntime::read() {
        lines.push(format!(
            "- **NVIDIA dGPU Runtime:** `{}` (outputs={})",
            nv.state.as_deref().unwrap_or("unknown"),
            nv.outputs.map_or_else(
                || "unknown".into(),
                |o| if o.is_empty() {
                    "none".into()
                } else {
                    o.join(", ")
                }
            )
        ));
    }

    let sensors = HwmonScanner::new().read_sensors();
    lines.push(format!(
        "- **Sensors:** cpu_temp={:?}, amd_gpu_temp={:?}, fans={:?}/{:?}",
        sensors.cpu_temp, sensors.amd_gpu_temp, sensors.cpu_fan_rpm, sensors.gpu_fan_rpm
    ));

    let kernel_modes = kernel_fan_modes().ok();
    let active_profile = asus.as_ref().and_then(|c| c.get_active_profile().ok());
    let fan_curves = asus
        .as_ref()
        .zip(active_profile)
        .and_then(|(c, p)| c.get_fan_curves(p as u32).ok());
    let store = DiagnosticsStore::default();
    let user_backups = UserCurveBackupStore::load(&store.user_curves_path());
    let has_backup = active_profile
        .and_then(|p| user_backups.get(p as u32))
        .is_some();
    let fan_state = evaluate_fan_verification_state(
        false,
        false,
        false,
        fan_curves.as_deref(),
        kernel_modes,
        has_backup,
    );
    lines.push(format!(
        "- **Cooling Verification:** `{}` (profile={:?}, asusd={}, kernel={})",
        fan_state.label(),
        active_profile.map(|p| p.as_str()),
        format_asusd_layer_status(fan_curves.as_deref()),
        format_kernel_layer_status(kernel_modes)
    ));
    if let Some(ref c) = asus {
        lines.push(format!(
            "- **CPU Power & Boost:** ppt_enabled={:?}, spl={:?}W, sppt={:?}W, fppt={:?}W, boost={:?}",
            c.ppt_enabled().ok(),
            c.get_spl_limit().ok(),
            c.get_sppt_limit().ok(),
            c.get_fppt_limit().ok(),
            read_cpu_boost_enabled()
        ));
    }
    let recent_ops = store.recent_fan_ops(5);
    let recent_inc = store.recent_incidents(5);
    lines.push(format!(
        "- **Thermal Logs:** {} recent fan ops, {} recorded >90°C incidents",
        recent_ops.len(),
        recent_inc.len()
    ));
    if let Some(last) = recent_inc.last() {
        let top = last
            .top_processes
            .iter()
            .take(3)
            .map(|p| format!("{} ({:.0}%)", p.name, p.cpu_percent))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "- **Latest >90°C Incident:** `{}` peak={:.1}°C recovery_to_<75C={:?}s top_procs=[{}]",
            last.incident_id, last.peak_temp_c, last.recovery_seconds_to_below_75c, top
        ));
    }

    if let Some(bat) = BatteryScanner::new().read_battery() {
        lines.push(format!(
            "- **Battery:** charge={:?}%, limit={:?}%, health={:?}%",
            bat.capacity_percent,
            bat.charge_limit_percent,
            bat.health_percent.map(|h| h.round() as u32)
        ));
    }

    match DisplayClient::new().and_then(|c| c.snapshot(true)) {
        Ok(disp) => {
            lines.push(format!(
                "- **Display Topology:** `{}` (refresh_switch={}, rotation={}, mirrored={})",
                disp.topology_backend,
                disp.supports_refresh_switch,
                disp.supports_rotation,
                disp.mirrored
            ));
            if disp.external_displays.is_empty() {
                lines.push("- **External Monitors:** none connected".into());
            } else {
                for ext in disp.external_displays {
                    let edid_redacted = drm_edid_for_connector(&ext.id)
                        .map(|e| format!("{} (pnp={})", e.redacted_label(), e.pnp_product_id()))
                        .unwrap_or_else(|| format!("{} {}", ext.edid_vendor, ext.edid_model));
                    let bus = ext.bus.or_else(|| drm_bus_for_connector(&ext.id));
                    let status_label = match &ext.ddc_status {
                        Some(DdcAccessStatus::Available { bus, .. }) => {
                            format!("Available(bus={bus})")
                        }
                        Some(DdcAccessStatus::PermissionDenied { dev_path }) => {
                            format!("PermissionDenied({})", dev_path.display())
                        }
                        Some(DdcAccessStatus::KernelModuleMissing) => "KernelModuleMissing".into(),
                        Some(DdcAccessStatus::MonitorAsleep { connector }) => {
                            format!("MonitorAsleep({connector})")
                        }
                        Some(DdcAccessStatus::OsdDisabledOrNoAck { connector, bus }) => {
                            format!("OsdDisabledOrNoAck({connector}, bus={bus:?})")
                        }
                        Some(DdcAccessStatus::NoExternalMonitor) => "NoExternalMonitor".into(),
                        None => "Unknown".into(),
                    };
                    let vcp_list = ext
                        .capabilities
                        .as_ref()
                        .map(|c| {
                            c.supported_vcp
                                .iter()
                                .map(|code| format!("0x{code:02X}"))
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_else(|| "unavailable".into());
                    lines.push(format!(
                        "- **External (`{}`):** `{}` | bus={:?} | ddc={} | status=`{}` | vcp=[{}]",
                        ext.id,
                        redact_sensitive_text(&edid_redacted),
                        bus,
                        ext.ddc_available,
                        status_label,
                        vcp_list
                    ));
                }
            }
        }
        Err(err) => {
            lines.push(format!(
                "- **Display Discovery Error:** {}",
                redact_sensitive_text(&err.to_string())
            ));
        }
    }

    redact_sensitive_text(&lines.join("\n"))
}

/// Scrubs user `$HOME`, usernames, and hostname strings cleanly before printing bug-report diagnostics.
pub fn redact_sensitive_text(input: &str) -> String {
    let mut out = input.to_string();
    if let Ok(home) = env::var("HOME") {
        if !home.is_empty() && home != "/" {
            out = out.replace(&home, "~");
        }
    }
    if let Ok(user) = env::var("USER") {
        if user.len() >= 3 {
            out = out.replace(&format!("/home/{user}"), "/home/<user>");
        }
    }
    if let Ok(host) = env::var("HOSTNAME") {
        if host.len() >= 3 {
            out = out.replace(&host, "<host>");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_home_and_user_paths_from_diagnostics() {
        let home = env::var("HOME").unwrap_or_else(|_| "/home/sampleuser".into());
        let sample = format!("Opened {home}/.config/zervelith/config.json with EDID SN=XYZ");
        let redacted = redact_sensitive_text(&sample);
        if home != "/" {
            assert!(!redacted.contains(&home));
        }
        assert!(redacted.contains("~/.config/zervelith/config.json"));
    }
}
