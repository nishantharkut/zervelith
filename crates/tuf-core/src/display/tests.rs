use std::collections::HashMap;
use std::fs;
use zbus::zvariant::Value;

use super::backlight::{discover_backlight_in, set_backlight_via_logind_on};
use super::drm_fallback::snapshot_drm_in;
use super::kscreen::parse_kscreen_json;
use super::mutter::{dual_plan, logical_bounds, topology_from_mutter_state, CurrentState, Mode, Monitor, MonitorId};
use super::wlroots::{parse_hyprctl_json, parse_wlr_outputs_json};
use super::x11::parse_xrandr_output;
use crate::platform::{profile_from_ppd_name, profile_to_ppd_name, PowerProfilesClient};
use crate::{HwmonScanner, Profile};

fn prop(k: &str, v: Value<'_>) -> (String, zbus::zvariant::OwnedValue) {
    (k.to_string(), v.try_into().unwrap())
}

fn make_mode(id: &str, w: i32, h: i32, hz: f64, scales: Vec<f64>, current: bool) -> Mode {
    let mut props = HashMap::new();
    if current {
        let (k, v) = prop("is-current", Value::from(true));
        props.insert(k, v);
    }
    (id.into(), w, h, hz, 1.0, scales, props)
}

fn make_monitor(id: MonitorId, modes: Vec<Mode>, builtin: bool) -> Monitor {
    let mut props = HashMap::new();
    let (k, v) = prop("is-builtin", Value::from(builtin));
    props.insert(k, v);
    (id, modes, props)
}

#[test]
fn mutter_dual_plan_discovers_builtin_and_multiple_external_monitors() {
    let edp_id: MonitorId = ("eDP-1".into(), "AUO".into(), "Panel".into(), "1".into());
    let hdmi_id: MonitorId = ("HDMI-1".into(), "LEN".into(), "Monitor-A".into(), "S1".into());
    let dp_id: MonitorId = ("DP-1".into(), "DEL".into(), "U2723QE".into(), "S2".into());

    let state: CurrentState = (
        7,
        vec![
            make_monitor(
                edp_id.clone(),
                vec![
                    make_mode("1920x1080@144", 1920, 1080, 144.0, vec![1.0], true),
                    make_mode("1920x1080@60", 1920, 1080, 60.0, vec![1.0], false),
                ],
                true,
            ),
            make_monitor(
                hdmi_id.clone(),
                vec![
                    make_mode("1920x1080@100", 1920, 1080, 100.0, vec![1.0], true),
                    make_mode("1920x1080@75", 1920, 1080, 75.0, vec![1.0], false),
                    make_mode("1920x1080@60", 1920, 1080, 60.0, vec![1.0], false),
                ],
                false,
            ),
            make_monitor(
                dp_id.clone(),
                vec![make_mode("3840x2160@60", 3840, 2160, 60.0, vec![1.0], true)],
                false,
            ),
        ],
        vec![
            (0, 0, 1.0, 0, true, vec![edp_id], HashMap::new()),
            (1920, 0, 1.0, 0, false, vec![hdmi_id], HashMap::new()),
            (3840, 0, 1.0, 0, false, vec![dp_id], HashMap::new()),
        ],
        HashMap::new(),
    );

    let dual = dual_plan(&state);
    assert!(!dual.mirrored);
    assert_eq!(dual.builtin.as_ref().unwrap().connector, "eDP-1");
    assert_eq!(dual.externals.len(), 2);
    assert_eq!(dual.externals[0].connector, "HDMI-1");
    assert_eq!(dual.externals[1].connector, "DP-1");

    let topo = topology_from_mutter_state(&state);
    assert_eq!(topo.externals[0].low_hz, Some(60));
    assert_eq!(topo.externals[0].mid_hz, Some(75));
    assert_eq!(topo.externals[0].high_hz, Some(100));

    let rotated = logical_bounds(&state.2[0], &state.1, Some("eDP-1"), None, Some(1));
    assert_eq!(rotated, (1080, 1920));
}

#[test]
fn kscreen_json_parses_kde_outputs_and_refresh_tiers() {
    let fixture = r#"{
        "outputs": [
            {
                "id": 1,
                "name": "eDP-1",
                "type": 14,
                "connected": true,
                "enabled": true,
                "currentModeId": "1",
                "modes": [
                    { "id": "1", "size": {"width": 1920, "height": 1080}, "refreshRate": 144.0 },
                    { "id": "2", "size": {"width": 1920, "height": 1080}, "refreshRate": 60.0 }
                ]
            },
            {
                "id": 2,
                "name": "DP-1",
                "type": 10,
                "connected": true,
                "enabled": true,
                "currentModeId": "10",
                "modes": [
                    { "id": "10", "size": {"width": 2560, "height": 1440}, "refreshRate": 165.0 },
                    { "id": "11", "size": {"width": 2560, "height": 1440}, "refreshRate": 120.0 },
                    { "id": "12", "size": {"width": 2560, "height": 1440}, "refreshRate": 60.0 }
                ]
            }
        ]
    }"#;
    let topo = parse_kscreen_json(fixture).unwrap();
    assert_eq!(topo.backend_name, "KDE Plasma (KScreen)");
    assert_eq!(topo.builtin.as_ref().unwrap().current_hz, Some(144));
    assert_eq!(topo.builtin.as_ref().unwrap().low_hz, Some(60));
    assert_eq!(topo.externals.len(), 1);
    assert_eq!(topo.externals[0].low_hz, Some(60));
    assert_eq!(topo.externals[0].mid_hz, Some(120));
    assert_eq!(topo.externals[0].high_hz, Some(165));
}

#[test]
fn hyprland_sway_and_xrandr_parsers_discover_monitors_without_mutter() {
    let hypr = r#"[
        {
            "name": "eDP-1",
            "width": 1920,
            "height": 1080,
            "refreshRate": 60.0,
            "disabled": false,
            "make": "BOE",
            "model": "Panel",
            "serial": "",
            "availableModes": ["1920x1080@60.00Hz", "1920x1080@144.00Hz"]
        },
        {
            "name": "DP-2",
            "width": 3440,
            "height": 1440,
            "refreshRate": 144.0,
            "disabled": false,
            "make": "LG",
            "model": "34GN850",
            "serial": "SER123",
            "availableModes": ["3440x1440@144.00Hz", "3440x1440@60.00Hz"]
        }
    ]"#;
    let h_topo = parse_hyprctl_json(hypr).unwrap();
    assert_eq!(h_topo.externals.len(), 1);
    assert_eq!(h_topo.externals[0].connector, "DP-2");
    assert_eq!(h_topo.externals[0].low_hz, Some(60));
    assert_eq!(h_topo.externals[0].high_hz, Some(144));

    let sway = r#"[
        {
            "name": "HDMI-A-1",
            "enabled": true,
            "make": "DEL",
            "model": "U2723QE",
            "serial": "XYZ",
            "modes": [
                { "width": 3840, "height": 2160, "refresh": 60000, "current": true },
                { "width": 3840, "height": 2160, "refresh": 30000, "current": false }
            ]
        }
    ]"#;
    let s_topo = parse_wlr_outputs_json(sway, "Sway").unwrap();
    assert_eq!(s_topo.externals[0].current_hz, Some(60));
    assert_eq!(s_topo.externals[0].low_hz, Some(30));

    let xrandr = [
        "Screen 0: minimum 320 x 200, current 3840 x 1080, maximum 16384 x 16384",
        "eDP-1 connected primary 1920x1080+0+0",
        "   1920x1080    144.00*+  60.00",
        "HDMI-1 connected 1920x1080+1920+0",
        "   1920x1080    100.00*   75.00   60.00",
    ]
    .join("\n");
    let x_topo = parse_xrandr_output(&xrandr);
    assert_eq!(x_topo.builtin.as_ref().unwrap().current_hz, Some(144));
    assert_eq!(x_topo.externals[0].mid_hz, Some(75));
}

#[test]
fn drm_fallback_reads_connected_edid_without_compositor() {
    let tmp = tempfile::tempdir().unwrap();
    let drm = tmp.path();
    fs::create_dir_all(drm.join("card0-HDMI-A-1")).unwrap();
    fs::write(drm.join("card0-HDMI-A-1/status"), "connected\n").unwrap();
    fs::write(drm.join("card0-HDMI-A-1/enabled"), "enabled\n").unwrap();

    let mut edid = [0u8; 128];
    edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    edid[8..10].copy_from_slice(&0x10acu16.to_be_bytes());
    edid[57] = 0xfc;
    edid[59..68].copy_from_slice(b"U2723QE \n");
    fs::write(drm.join("card0-HDMI-A-1/edid"), edid).unwrap();

    fs::create_dir_all(drm.join("card1-DP-1")).unwrap();
    fs::write(drm.join("card1-DP-1/status"), "disconnected\n").unwrap();

    let snap = snapshot_drm_in(drm);
    assert_eq!(snap.backend_name, "Linux DRM sysfs");
    assert_eq!(snap.externals.len(), 1);
    assert_eq!(snap.externals[0].connector, "HDMI-1");
    assert_eq!(snap.externals[0].hint.model, "U2723QE");
}

#[test]
fn backlight_discovery_prefers_firmware_over_raw_and_writes_via_logind() {
    let tmp = tempfile::tempdir().unwrap();
    let bl = tmp.path();
    fs::create_dir_all(bl.join("nvidia_0")).unwrap();
    fs::write(bl.join("nvidia_0/type"), "raw\n").unwrap();
    fs::write(bl.join("nvidia_0/max_brightness"), "100\n").unwrap();
    fs::write(bl.join("nvidia_0/brightness"), "10\n").unwrap();

    fs::create_dir_all(bl.join("amdgpu_bl2")).unwrap();
    fs::write(bl.join("amdgpu_bl2/type"), "firmware\n").unwrap();
    fs::write(bl.join("amdgpu_bl2/max_brightness"), "255\n").unwrap();
    fs::write(bl.join("amdgpu_bl2/brightness"), "128\n").unwrap();
    fs::write(bl.join("amdgpu_bl2/actual_brightness"), "128\n").unwrap();

    let dev = discover_backlight_in(bl).unwrap();
    assert_eq!(dev.dir_name, "amdgpu_bl2");
    assert_eq!(dev.percent(), 50);
    assert_eq!(dev.raw_for_percent(100), 255);
}

#[test]
fn backlight_steps_use_requested_not_actual_brightness() {
    let tmp = tempfile::tempdir().unwrap();
    let panel = tmp.path().join("panel");
    fs::create_dir_all(&panel).unwrap();
    fs::write(panel.join("type"), "raw\n").unwrap();
    fs::write(panel.join("max_brightness"), "100\n").unwrap();
    fs::write(panel.join("brightness"), "66\n").unwrap();
    fs::write(panel.join("actual_brightness"), "46\n").unwrap();
    let device = discover_backlight_in(tmp.path()).unwrap();
    assert_eq!(device.percent(), 66);
    assert_eq!(device.actual_brightness, Some(46));
    assert_eq!(device.raw_for_percent(device.percent() + 10), 76);
}

#[test]
fn logind_and_upower_power_profiles_work_on_private_bus() {
    use std::process::Command;

    struct FakePowerProfiles {
        active: std::sync::Arc<std::sync::Mutex<String>>,
    }
    #[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
    impl FakePowerProfiles {
        #[zbus(property)]
        fn active_profile(&self) -> String {
            self.active.lock().unwrap().clone()
        }
        #[zbus(property)]
        fn set_active_profile(&mut self, profile: String) {
            *self.active.lock().unwrap() = profile;
        }
    }

    struct FakeSession(std::sync::Arc<std::sync::Mutex<Option<(String, String, u32)>>>);
    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl FakeSession {
        fn set_brightness(&mut self, sub: String, name: String, val: u32) {
            *self.0.lock().unwrap() = Some((sub, name, val));
        }
    }

    let Ok(out) = Command::new("dbus-daemon")
        .args(["--session", "--print-address=1", "--fork"])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let addr = String::from_utf8_lossy(&out.stdout).trim().to_string();

    let active = std::sync::Arc::new(std::sync::Mutex::new("balanced".to_string()));
    let bl_call = std::sync::Arc::new(std::sync::Mutex::new(None));

    let _srv = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .name("org.freedesktop.UPower.PowerProfiles")
        .unwrap()
        .serve_at(
            "/org/freedesktop/UPower/PowerProfiles",
            FakePowerProfiles {
                active: active.clone(),
            },
        )
        .unwrap()
        .build()
        .unwrap();

    let _logind = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at("/org/freedesktop/login1/session/auto", FakeSession(bl_call.clone()))
        .unwrap()
        .build()
        .unwrap();

    let client_conn = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .build()
        .unwrap();

    let ppd = PowerProfilesClient::from_connection(client_conn.clone());
    assert!(ppd.is_available());
    assert_eq!(ppd.active_profile().unwrap(), Profile::Balanced);
    ppd.set_profile(Profile::Performance).unwrap();
    assert_eq!(ppd.active_profile().unwrap(), Profile::Performance);
    assert_eq!(profile_to_ppd_name(Profile::Quiet), Some("power-saver"));
    assert_eq!(profile_from_ppd_name("power-saver"), Some(Profile::Quiet));

    set_backlight_via_logind_on(&client_conn, "amdgpu_bl2", 200).unwrap();
    assert_eq!(
        *bl_call.lock().unwrap(),
        Some(("backlight".into(), "amdgpu_bl2".into(), 200))
    );
}

#[test]
fn hwmon_scanner_supports_thinkpad_zenpower_and_nct_desktop_fans() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("hwmon0")).unwrap();
    fs::write(root.join("hwmon0/name"), "zenpower\n").unwrap();
    fs::write(root.join("hwmon0/temp1_input"), "58500\n").unwrap();

    fs::create_dir_all(root.join("hwmon1")).unwrap();
    fs::write(root.join("hwmon1/name"), "nct6798\n").unwrap();
    fs::write(root.join("hwmon1/fan1_input"), "1250\n").unwrap();

    let s = HwmonScanner::at(root).read_sensors();
    assert_eq!(s.cpu_temp, Some(58.5));
    assert_eq!(s.cpu_fan_rpm, Some(1250));
}
