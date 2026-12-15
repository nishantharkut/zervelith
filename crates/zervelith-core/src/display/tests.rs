use std::collections::HashMap;
use std::fs;
use zbus::zvariant::Value;

use super::backlight::{
    discover_backlight_for_in, discover_backlight_in, set_backlight_via_logind_on,
};
use super::drm_fallback::snapshot_drm_in;
use super::kscreen::parse_kscreen_json;
use super::mutter::{
    dual_plan, logical_bounds, topology_from_mutter_state, CurrentState, Mode, Monitor, MonitorId,
};
use super::topology::Orientation;
use super::wlroots::{parse_hyprctl_json, parse_sway_outputs_json, parse_wlr_randr_json};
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
    let hdmi_id: MonitorId = (
        "HDMI-1".into(),
        "LEN".into(),
        "Monitor-A".into(),
        "S1".into(),
    );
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
            "active": true,
            "transform": "90",
            "make": "DEL",
            "model": "U2723QE",
            "serial": "XYZ",
            "current_mode": { "width": 3840, "height": 2160, "refresh": 60000 },
            "modes": [
                { "width": 3840, "height": 2160, "refresh": 60000 },
                { "width": 3840, "height": 2160, "refresh": 30000 }
            ]
        },
        {
            "name": "DP-9",
            "active": false,
            "modes": [{ "width": 1920, "height": 1080, "refresh": 60000 }]
        }
    ]"#;
    let s_topo = parse_sway_outputs_json(sway).unwrap();
    assert_eq!(s_topo.externals.len(), 1);
    assert_eq!(s_topo.externals[0].current_hz, Some(60));
    assert_eq!(s_topo.externals[0].low_hz, Some(30));
    assert_eq!(s_topo.externals[0].orientation, Some(Orientation::Rotate90));
    assert_eq!(
        s_topo.externals[0].current_mode_id.as_deref(),
        Some("3840x2160@60.000Hz")
    );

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
fn xrandr_distinguishes_active_rotation_from_supported_rotations() {
    for (active, expected) in [
        ("", Orientation::Normal),
        (" left", Orientation::Rotate90),
        (" inverted", Orientation::Rotate180),
        (" right", Orientation::Rotate270),
    ] {
        let output = format!(
            "DP-1 connected 1920x1080+0+0{active} (normal left inverted right x axis y axis) 500mm x 300mm\n   1920x1080  60.00*+\n"
        );
        let snapshot = parse_xrandr_output(&output);
        assert_eq!(snapshot.externals[0].orientation, Some(expected));
    }
    let above_left = "DP-1 connected 1920x1080-1920-1080 (normal left inverted right x axis y axis) 500mm x 300mm\n   1920x1080  60.00*+\n";
    let snapshot = parse_xrandr_output(above_left);
    assert_eq!(snapshot.externals.len(), 1);
    assert_eq!(snapshot.externals[0].orientation, Some(Orientation::Normal));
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
        .serve_at(
            "/org/freedesktop/login1/session/auto",
            FakeSession(bl_call.clone()),
        )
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

#[test]
fn attachment_tracker_keeps_revision_across_polls_and_bumps_on_reconnect_or_swap() {
    use super::{
        verify_target_against_topology, AttachmentTracker, DisplayTarget, MonitorHint,
        TopologyMonitor, TopologySnapshot,
    };

    let make_topo = |serial_binary: u32, drm: &str, connected: bool| -> TopologySnapshot {
        let externals = if connected {
            vec![TopologyMonitor {
                connector: "DP-1".into(),
                drm_device: Some(drm.into()),
                display_name: "Dell U2723QE".into(),
                is_builtin: false,
                orientation: None,
                mirror_group: Vec::new(),
                hint: MonitorHint {
                    vendor: "DEL".into(),
                    model: "U2723QE".into(),
                    serial: "".into(),
                    product_code: 0x41d9,
                    serial_binary,
                },
                current_hz: Some(60),
                low_hz: None,
                mid_hz: None,
                high_hz: None,
                current_mode_id: None,
                current_width: 3840,
                current_height: 2160,
                refresh_modes: Vec::new(),
            }]
        } else {
            Vec::new()
        };
        TopologySnapshot {
            backend_name: "test",
            externals,
            ..Default::default()
        }
    };

    let mut tracker = AttachmentTracker::default();
    let t1 = make_topo(11111, "card1", true);
    let r1 = tracker.sync_externals(&t1);
    assert_eq!(r1, vec![1]);
    // Repeated poll with identical identity retains revision 1.
    assert_eq!(tracker.sync_externals(&t1), vec![1]);

    // Pin target at revision 1.
    let target = DisplayTarget {
        connector: "DP-1".into(),
        drm_device: Some("card1".into()),
        revision: 1,
        edid: Some(ddcci_linux::EdidSummary {
            vendor: "DEL".into(),
            product_code: 0x41d9,
            serial_binary: 11111,
            model: "U2723QE".into(),
            serial: "".into(),
        }),
    };
    assert!(verify_target_against_topology(&t1, &r1, &target).is_ok());

    // Replacing monitor with second unit (different binary serial) bumps revision AND rejects stale target!
    let t_swapped = make_topo(22222, "card1", true);
    let r_swapped = tracker.sync_externals(&t_swapped);
    assert_eq!(r_swapped, vec![2]);
    assert!(verify_target_against_topology(&t_swapped, &r_swapped, &target).is_err());

    // Disconnecting then reconnecting original monitor allocates NEW revision 3 (not 1!).
    let t_off = make_topo(11111, "card1", false);
    assert!(tracker.sync_externals(&t_off).is_empty());
    let r_reconnected = tracker.sync_externals(&t1);
    assert_eq!(r_reconnected, vec![3]);
    assert!(verify_target_against_topology(&t1, &r_reconnected, &target).is_err());

    // Moving owning DRM device rejects stale target too.
    let t_moved = make_topo(11111, "card0", true);
    let r_moved = tracker.sync_externals(&t_moved);
    assert!(verify_target_against_topology(&t_moved, &r_moved, &target).is_err());
}

#[test]
fn wpctl_audio_parser_fails_on_error_or_malformed_output_without_inventing_100() {
    use super::audio::parse_wpctl_volume_output;

    assert_eq!(
        parse_wpctl_volume_output("Volume: 0.42").unwrap(),
        (42, false)
    );
    assert_eq!(
        parse_wpctl_volume_output("Volume: 0.08 [MUTED]").unwrap(),
        (8, true)
    );
    assert!(parse_wpctl_volume_output("").is_err());
    assert!(parse_wpctl_volume_output("No sink connected").is_err());
    assert!(parse_wpctl_volume_output("Volume: NaN").is_err());
}

#[test]
fn calibrated_ddc_floor_round_trip_matches_expectations() {
    use super::{ddc_to_ui_brightness_core, ui_to_ddc_brightness_core};

    assert_eq!(ui_to_ddc_brightness_core(0, 20), 20);
    assert_eq!(ui_to_ddc_brightness_core(50, 20), 60);
    assert_eq!(ui_to_ddc_brightness_core(100, 20), 100);
    assert_eq!(ddc_to_ui_brightness_core(20, 20), 0);
    assert_eq!(ddc_to_ui_brightness_core(60, 20), 50);
    assert_eq!(ddc_to_ui_brightness_core(100, 20), 100);
}

#[test]
fn sway_and_wlr_randr_independent_parsers_keep_duplicate_rounded_hz_modes() {
    let sway = r#"[
        {
            "name": "eDP-1",
            "active": true,
            "transform": "normal",
            "current_mode": { "width": 1920, "height": 1080, "refresh": 59940 },
            "modes": [
                { "width": 1920, "height": 1080, "refresh": 59940 },
                { "width": 1920, "height": 1080, "refresh": 60000 },
                { "width": 1920, "height": 1080, "refresh": 144000 }
            ]
        }
    ]"#;
    let s = parse_sway_outputs_json(sway).unwrap();
    let edp = s.builtin.unwrap();
    assert_eq!(edp.refresh_modes.len(), 3);
    assert_eq!(edp.current_mode_id.as_deref(), Some("1920x1080@59.940Hz"));

    let wlr = r#"[
        {
            "name": "DP-1",
            "enabled": true,
            "transform": "270",
            "modes": [
                { "width": 2560, "height": 1440, "refresh": 59.951, "current": false },
                { "width": 2560, "height": 1440, "refresh": 60.000, "current": true },
                { "width": 2560, "height": 1440, "refresh": 165.000, "current": false }
            ]
        }
    ]"#;
    let w = parse_wlr_randr_json(wlr).unwrap();
    assert_eq!(w.externals[0].refresh_modes.len(), 3);
    assert_eq!(w.externals[0].orientation, Some(Orientation::Rotate270));
    assert_eq!(
        w.externals[0].current_mode_id.as_deref(),
        Some("2560x1440@60.000Hz")
    );
}

#[test]
fn backlight_panel_matching_rejects_unlinked_ambiguity() {
    let tmp = tempfile::tempdir().unwrap();
    let bl = tmp.path().join("backlight");
    let drm = tmp.path().join("drm");
    fs::create_dir_all(drm.join("card1-eDP-1")).unwrap();
    fs::create_dir_all(bl.join("amdgpu_bl1")).unwrap();
    fs::create_dir_all(bl.join("nvidia_wmi_ec_backlight")).unwrap();

    for (name, val) in [
        ("type", "firmware"),
        ("max_brightness", "255"),
        ("brightness", "128"),
    ] {
        fs::write(bl.join("amdgpu_bl1").join(name), val).unwrap();
        fs::write(bl.join("nvidia_wmi_ec_backlight").join(name), val).unwrap();
    }
    std::os::unix::fs::symlink(drm.join("card1-eDP-1"), bl.join("amdgpu_bl1/device")).unwrap();

    let resolved = discover_backlight_for_in(&bl, &drm, Some("eDP-1")).unwrap();
    assert_eq!(resolved.dir_name, "amdgpu_bl1");
    assert_eq!(resolved.matched_connector.as_deref(), Some("eDP-1"));

    // Without panel connector context, two equally ranked firmware backlights fail explicitly.
    let err = discover_backlight_for_in(&bl, &drm, None).unwrap_err();
    assert!(err.contains("Ambiguous"));
}
