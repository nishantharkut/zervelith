use std::env;

use tuf_core::ddcci_linux::{drm_bus_for_connector, drm_edid_for_connector};
use tuf_core::display::backlight::discover_backlight;
use tuf_core::display::DisplayClient;
use tuf_core::graphics::NvidiaRuntime;
use tuf_core::{
    AsusDbusClient, BatteryScanner, HwmonScanner, PowerProfilesClient, SystemCapabilities,
};

/// Builds a privacy-sanitized Markdown hardware and compositor compatibility report for bug reports.
pub fn build_diagnostic_report() -> String {
    let mut lines = Vec::new();
    lines.push("### TUF-Helper System & Display Diagnostic Report".to_string());
    lines.push(String::new());

    let commit = option_env!("TUF_HELPER_BUILD_COMMIT")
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
                        Some(tuf_core::display::DdcAccessStatus::Available { bus, .. }) => {
                            format!("Available(bus={bus})")
                        }
                        Some(tuf_core::display::DdcAccessStatus::PermissionDenied { dev_path }) => {
                            format!("PermissionDenied({})", dev_path.display())
                        }
                        Some(tuf_core::display::DdcAccessStatus::KernelModuleMissing) => {
                            "KernelModuleMissing".into()
                        }
                        Some(tuf_core::display::DdcAccessStatus::MonitorAsleep { connector }) => {
                            format!("MonitorAsleep({connector})")
                        }
                        Some(tuf_core::display::DdcAccessStatus::OsdDisabledOrNoAck {
                            connector,
                            bus,
                        }) => format!("OsdDisabledOrNoAck({connector}, bus={bus:?})"),
                        Some(tuf_core::display::DdcAccessStatus::NoExternalMonitor) => {
                            "NoExternalMonitor".into()
                        }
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
        let sample = format!("Opened {home}/.config/tuf-helper/config.json with EDID SN=XYZ");
        let redacted = redact_sensitive_text(&sample);
        if home != "/" {
            assert!(!redacted.contains(&home));
        }
        assert!(redacted.contains("~/.config/tuf-helper/config.json"));
    }
}
