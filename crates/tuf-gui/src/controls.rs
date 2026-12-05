use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliCommand {
    Open,
    Minimized,
    Toggle,
    CycleProfile,
    StepMonitorBrightness(i32),
    StepLaptopBrightness(i32),
    SetMonitorInput(u16),
    ListDisplays,
    Diagnose,
    Help,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AppSettings {
    #[serde(default)]
    pub auto_refresh: bool,
    #[serde(default)]
    pub linked_brightness: bool,
    #[serde(default)]
    pub ddc_min_floor: HashMap<String, i32>,
}

pub fn parse_cli_args<I, S>(args: I) -> Result<CliCommand, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut iter = args.into_iter().skip(1);
    let Some(first) = iter.next() else {
        return Ok(CliCommand::Open);
    };
    let flag = first.as_ref().to_string_lossy();
    let command = match flag.as_ref() {
        "-h" | "--help" => CliCommand::Help,
        "--minimized" => CliCommand::Minimized,
        "--toggle" => CliCommand::Toggle,
        "--cycle-profile" => CliCommand::CycleProfile,
        "--list-displays" => CliCommand::ListDisplays,
        "--diagnose" => CliCommand::Diagnose,
        "--step-monitor-brightness" => {
            let val = iter
                .next()
                .ok_or_else(|| "Missing percentage delta for --step-monitor-brightness".to_string())?;
            CliCommand::StepMonitorBrightness(parse_step_delta(&val.as_ref().to_string_lossy())?)
        }
        "--step-laptop-brightness" => {
            let val = iter
                .next()
                .ok_or_else(|| "Missing percentage delta for --step-laptop-brightness".to_string())?;
            CliCommand::StepLaptopBrightness(parse_step_delta(&val.as_ref().to_string_lossy())?)
        }
        "--set-monitor-input" => {
            let val = iter
                .next()
                .ok_or_else(|| "Missing MCCS input code (e.g. 0x11) for --set-monitor-input".to_string())?;
            CliCommand::SetMonitorInput(parse_hex_or_dec_u16(&val.as_ref().to_string_lossy())?)
        }
        other => {
            if let Some(raw) = other.strip_prefix("--step-monitor-brightness=") {
                CliCommand::StepMonitorBrightness(parse_step_delta(raw)?)
            } else if let Some(raw) = other.strip_prefix("--step-laptop-brightness=") {
                CliCommand::StepLaptopBrightness(parse_step_delta(raw)?)
            } else if let Some(raw) = other.strip_prefix("--set-monitor-input=") {
                CliCommand::SetMonitorInput(parse_hex_or_dec_u16(raw)?)
            } else {
                return Err(format!("Unknown argument: {other}"));
            }
        }
    };
    if iter.next().is_some() {
        return Err("Unexpected extra CLI arguments".to_string());
    }
    Ok(command)
}

fn parse_step_delta(raw: &str) -> Result<i32, String> {
    let parsed = raw
        .trim()
        .parse::<i32>()
        .map_err(|_| format!("Invalid brightness step `{raw}` (expected -100..=100)"))?;
    if !(-100..=100).contains(&parsed) {
        return Err(format!("Brightness step {parsed} must be between -100 and 100"));
    }
    Ok(parsed)
}

fn parse_hex_or_dec_u16(raw: &str) -> Result<u16, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16)
            .map_err(|_| format!("Invalid hex code `{raw}`"))
    } else {
        trimmed
            .parse::<u16>()
            .map_err(|_| format!("Invalid input code `{raw}`"))
    }
}

pub fn parse_charge_limit(text: &str) -> Option<u8> {
    let text = text.trim();
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u8>()
        .ok()
        .filter(|limit| (20..=100).contains(limit))
}

pub fn parse_hex(text: &str) -> Option<(u8, u8, u8)> {
    let text = text.trim();
    let text = text.strip_prefix('#').unwrap_or(text);
    if text.len() != 6 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |start| u8::from_str_radix(&text[start..start + 2], 16).ok();
    Some((channel(0)?, channel(2)?, channel(4)?))
}

pub fn aura_name(id: u32) -> String {
    match id {
        0 => "Static",
        1 => "Breathing",
        2 => "Rainbow cycle",
        3 => "Rainbow wave",
        4 => "Stars",
        5 => "Rain",
        6 => "Highlight",
        7 => "Laser",
        8 => "Ripple",
        10 => "Pulse",
        11 => "Comet",
        12 => "Flash",
        _ => return format!("Effect {id}"),
    }
    .into()
}

pub fn config_dir() -> io::Result<PathBuf> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .ok_or_else(|| io::Error::other("Could not locate desktop configuration directory"))?;
    Ok(config.join("tuf-helper"))
}

pub fn auto_refresh_path() -> io::Result<PathBuf> {
    Ok(config_dir()?.join("auto_refresh"))
}

pub fn settings_path() -> io::Result<PathBuf> {
    Ok(config_dir()?.join("config.json"))
}

pub fn load_settings() -> AppSettings {
    let legacy = auto_refresh_path()
        .ok()
        .is_some_and(|p| load_auto_refresh_from(&p));
    let mut settings = settings_path()
        .ok()
        .and_then(|p| load_settings_from(&p))
        .unwrap_or_default();
    if !settings_path().ok().is_some_and(|p| p.exists()) {
        settings.auto_refresh = legacy;
    }
    settings
}

pub fn load_settings_from(path: &Path) -> Option<AppSettings> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<AppSettings>(&raw).ok()
}

pub fn save_settings(settings: &AppSettings) -> io::Result<()> {
    let path = settings_path()?;
    save_settings_to(&path, settings)?;
    let _ = save_auto_refresh_to(&auto_refresh_path()?, settings.auto_refresh);
    Ok(())
}

pub fn save_settings_to(path: &Path, settings: &AppSettings) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Invalid settings path"))?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, settings).map_err(io::Error::other)?;
    writeln!(tmp)?;
    tmp.persist(path)?;
    Ok(())
}

fn load_auto_refresh_from(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|raw| raw.trim() == "1")
}

pub fn save_auto_refresh(enabled: bool) -> io::Result<()> {
    let mut s = load_settings();
    s.auto_refresh = enabled;
    save_settings(&s)
}

fn save_auto_refresh_to(path: &Path, enabled: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Invalid auto_refresh path"))?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(tmp, "{}", if enabled { "1" } else { "0" })?;
    tmp.persist(path)?;
    Ok(())
}

/// Remaps normalized UI `0..=100%` onto an optional hardware minimum DDC floor (`0..=80%`).
pub fn ui_brightness_to_ddc(ui_pct: i32, min_floor: i32) -> i32 {
    let floor = min_floor.clamp(0, 80);
    let ui = ui_pct.clamp(0, 100);
    if floor == 0 {
        return ui;
    }
    let span = 100 - floor;
    floor + ((f64::from(ui) * f64::from(span)) / 100.0).round() as i32
}

/// Inverse of [`ui_brightness_to_ddc`] for displaying calibrated DDC values back as `0..=100%`.
pub fn ddc_to_ui_brightness(hw_pct: i32, min_floor: i32) -> i32 {
    let floor = min_floor.clamp(0, 80);
    if floor == 0 {
        return hw_pct.clamp(0, 100);
    }
    let hw = hw_pct.clamp(0, 100);
    if hw <= floor {
        return 0;
    }
    let span = 100 - floor;
    ((f64::from(hw - floor) * 100.0) / f64::from(span))
        .round()
        .clamp(0.0, 100.0) as i32
}

/// Stable settings map key identifying an external monitor across port changes when EDID is known.
pub fn monitor_settings_key(vendor: &str, model: &str, serial: &str, connector: &str) -> String {
    if vendor.is_empty() && model.is_empty() && serial.is_empty() {
        connector.to_string()
    } else {
        format!("{vendor}:{model}:{serial}")
    }
}

/// Stable settings key honoring binary EDID serials when text serial is absent.
pub fn monitor_target_settings_key(target: &tuf_core::dbus::display::DisplayTarget) -> String {
    match &target.edid {
        Some(edid) if !edid.serial.is_empty() => {
            format!("{}:{}:{}", edid.vendor, edid.model, edid.serial)
        }
        Some(edid) if edid.serial_binary != 0 => {
            format!(
                "{}:{}:p{:04x}:s{:08x}",
                edid.vendor, edid.model, edid.product_code, edid.serial_binary
            )
        }
        Some(edid) if !edid.vendor.is_empty() || !edid.model.is_empty() || edid.product_code != 0 => {
            format!(
                "{}:{}:p{:04x}",
                edid.vendor, edid.model, edid.product_code
            )
        }
        _ => target.connector.clone(),
    }
}

/// Looks up the calibrated minimum DDC brightness floor for `target` (checking legacy connector key fallback).
pub fn floor_for_target(
    settings: &AppSettings,
    target: &tuf_core::dbus::display::DisplayTarget,
) -> i32 {
    let primary_key = monitor_target_settings_key(target);
    if let Some(&v) = settings.ddc_min_floor.get(&primary_key) {
        return v.clamp(0, 80);
    }
    if let Some(edid) = &target.edid {
        let legacy_edid_key = monitor_settings_key(
            &edid.vendor,
            &edid.model,
            &edid.serial,
            &target.connector,
        );
        if let Some(&v) = settings.ddc_min_floor.get(&legacy_edid_key) {
            return v.clamp(0, 80);
        }
    }
    0
}

/// Migrates legacy connector-keyed or binary-omitted floor entries ONLY when a unique connected monitor matches unambiguously.
pub fn migrate_legacy_ddc_floors(
    settings: &mut AppSettings,
    externals: &[tuf_core::dbus::display::ExternalDisplaySnapshot],
) -> bool {
    let mut changed = false;
    let existing_keys: Vec<String> = settings.ddc_min_floor.keys().cloned().collect();

    for key in existing_keys {
        if key.contains(':') {
            // Also check upgrading `"VEN:MODEL:"` (empty serial) only if unique EDID monitor with binary serial exists.
            continue;
        }
        let matching: Vec<&tuf_core::dbus::display::ExternalDisplaySnapshot> = externals
            .iter()
            .filter(|ext| {
                ext.id.eq_ignore_ascii_case(&key)
                    || tuf_core::ddcci_linux::connector_matches_drm(&ext.id, &key)
                    || tuf_core::ddcci_linux::connector_matches_drm(&key, &ext.id)
            })
            .collect();
        if matching.len() != 1 {
            continue;
        }
        let ext = matching[0];
        let target = ext.target();
        let Some(ref edid) = target.edid else {
            continue;
        };
        if !edid.has_distinguishing_serial() && externals.len() > 1 {
            continue;
        }
        let new_key = monitor_target_settings_key(&target);
        if new_key == key {
            continue;
        }
        let unique_identity = externals
            .iter()
            .filter(|other| monitor_target_settings_key(&other.target()) == new_key)
            .count()
            == 1;
        if !unique_identity {
            continue;
        }
        if let Some(val) = settings.ddc_min_floor.remove(&key) {
            settings.ddc_min_floor.entry(new_key).or_insert(val);
            changed = true;
        }
    }
    changed
}

pub fn pwm_to_percent(pwm: u8) -> i32 {
    (i32::from(pwm) * 100 + 127) / 255
}

pub fn percent_to_pwm(pct: i32) -> u8 {
    ((pct.clamp(0, 100) * 255 + 50) / 100) as u8
}

pub fn parse_fan_curve_points(
    temps: &[i32],
    percents: &[i32],
) -> Result<([u8; 8], [u8; 8]), String> {
    if temps.len() != 8 || percents.len() != 8 {
        return Err("Fan curves must contain exactly 8 points".into());
    }
    let mut out_temps = [0u8; 8];
    let mut out_pwms = [0u8; 8];
    for i in 0..8 {
        let t = temps[i];
        let p = percents[i];
        if !(20..=110).contains(&t) {
            return Err("Fan curve temperatures must be between 20°C and 110°C".into());
        }
        if !(0..=100).contains(&p) {
            return Err("Fan curve duties must be between 0% and 100%".into());
        }
        let temp_u8 = t as u8;
        let pwm_u8 = percent_to_pwm(p);
        if i > 0 && temp_u8 < out_temps[i - 1] {
            return Err("Fan curve temperatures must be non-decreasing".into());
        }
        if i > 0 && pwm_u8 < out_pwms[i - 1] {
            return Err("Fan curve duties must be non-decreasing".into());
        }
        out_temps[i] = temp_u8;
        out_pwms[i] = pwm_u8;
    }
    Ok((out_temps, out_pwms))
}

pub fn portal_color_scheme_to_dark(scheme: u32) -> bool {
    match scheme {
        2 => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_cli_commands_and_rejects_invalid_flags() {
        assert_eq!(parse_cli_args(["tuf-gui"]).unwrap(), CliCommand::Open);
        assert_eq!(
            parse_cli_args(["tuf-gui", "--minimized"]).unwrap(),
            CliCommand::Minimized
        );
        assert_eq!(
            parse_cli_args(["tuf-gui", "--toggle"]).unwrap(),
            CliCommand::Toggle
        );
        assert_eq!(
            parse_cli_args(["tuf-gui", "--cycle-profile"]).unwrap(),
            CliCommand::CycleProfile
        );
        assert_eq!(
            parse_cli_args(["tuf-gui", "--list-displays"]).unwrap(),
            CliCommand::ListDisplays
        );
        assert_eq!(
            parse_cli_args(["tuf-gui", "--diagnose"]).unwrap(),
            CliCommand::Diagnose
        );
        assert_eq!(
            parse_cli_args(["tuf-gui", "--step-monitor-brightness", "+10"]).unwrap(),
            CliCommand::StepMonitorBrightness(10)
        );
        assert_eq!(
            parse_cli_args(["tuf-gui", "--step-laptop-brightness=-15"]).unwrap(),
            CliCommand::StepLaptopBrightness(-15)
        );
        assert_eq!(
            parse_cli_args(["tuf-gui", "--set-monitor-input", "0x11"]).unwrap(),
            CliCommand::SetMonitorInput(0x11)
        );
        assert!(parse_cli_args(["tuf-gui", "--step-monitor-brightness", "150"]).is_err());
        assert!(parse_cli_args(["tuf-gui", "--unknown"]).is_err());
    }

    #[test]
    fn parses_only_complete_hex_colors() {
        assert_eq!(parse_hex(" #aB01FF "), Some((171, 1, 255)));
        assert_eq!(parse_hex("07dac1"), Some((7, 218, 193)));
        for invalid in ["", "###aabbcc", "123", "雪☀", "aabbccdd", "+12233"] {
            assert_eq!(parse_hex(invalid), None);
        }
    }

    #[test]
    fn charge_limit_rejects_incomplete_and_out_of_range_values() {
        assert_eq!(parse_charge_limit(" 77 "), Some(77));
        for invalid in ["", "19", "101", "77.9", "-77", "+77", "999", "７７"] {
            assert_eq!(parse_charge_limit(invalid), None);
        }
    }

    #[test]
    fn aura_options_follow_codes_reported_by_asusd() {
        assert_eq!(aura_name(2), "Rainbow cycle");
        assert_eq!(aura_name(3), "Rainbow wave");
        assert_eq!(aura_name(10), "Pulse");
        assert_eq!(aura_name(99), "Effect 99");
    }

    #[test]
    fn settings_and_auto_refresh_persist_atomically() {
        let dir = tempdir().unwrap();
        let legacy = dir.path().join("tuf-helper/auto_refresh");
        assert!(!load_auto_refresh_from(&legacy));
        save_auto_refresh_to(&legacy, true).unwrap();
        assert!(load_auto_refresh_from(&legacy));

        let json_path = dir.path().join("tuf-helper/config.json");
        let cfg = AppSettings {
            auto_refresh: true,
            linked_brightness: true,
            ddc_min_floor: HashMap::from([("HDMI-1".into(), 20)]),
        };
        save_settings_to(&json_path, &cfg).unwrap();
        assert_eq!(load_settings_from(&json_path), Some(cfg));
        assert_eq!(ui_brightness_to_ddc(0, 20), 20);
        assert_eq!(ui_brightness_to_ddc(50, 20), 60);
        assert_eq!(ui_brightness_to_ddc(100, 20), 100);
        assert_eq!(ddc_to_ui_brightness(20, 20), 0);
        assert_eq!(ddc_to_ui_brightness(60, 20), 50);
        assert_eq!(ddc_to_ui_brightness(100, 20), 100);
        assert_eq!(ddc_to_ui_brightness(10, 20), 0);
        assert_eq!(
            monitor_settings_key("LG", "27GL850", "123", "HDMI-A-1"),
            "LG:27GL850:123"
        );
        assert_eq!(monitor_settings_key("", "", "", "DP-1"), "DP-1");
    }

    #[test]
    fn fan_curve_pwm_conversions_and_validation_preserve_bounds() {
        assert_eq!(pwm_to_percent(0), 0);
        assert_eq!(pwm_to_percent(255), 100);
        assert_eq!(percent_to_pwm(0), 0);
        assert_eq!(percent_to_pwm(50), 128);
        assert_eq!(percent_to_pwm(100), 255);
        for pct in 0..=100 {
            let pwm = percent_to_pwm(pct);
            assert_eq!(pwm_to_percent(pwm), pct);
        }

        let temps = [40, 48, 56, 64, 72, 80, 88, 96];
        let pwms = [0, 15, 28, 42, 58, 74, 90, 100];
        let (t_u8, p_u8) = parse_fan_curve_points(&temps, &pwms).unwrap();
        assert_eq!(t_u8, [40, 48, 56, 64, 72, 80, 88, 96]);
        assert_eq!(p_u8[0], 0);
        assert_eq!(p_u8[7], 255);

        assert!(parse_fan_curve_points(&[50, 48, 56, 64, 72, 80, 88, 96], &pwms).is_err());
        assert!(parse_fan_curve_points(&temps, &[0, 20, 15, 42, 58, 74, 90, 100]).is_err());
        assert!(parse_fan_curve_points(&[40, 48], &[0, 10]).is_err());
    }

    #[test]
    fn portal_color_scheme_maps_prefer_light_only_on_two() {
        assert!(portal_color_scheme_to_dark(0));
        assert!(portal_color_scheme_to_dark(1));
        assert!(!portal_color_scheme_to_dark(2));
        assert!(portal_color_scheme_to_dark(99));
    }

    #[test]
    fn legacy_ddc_floor_migrates_only_when_one_identity_maps_unambiguously() {
        use tuf_core::dbus::display::ExternalDisplaySnapshot;

        // 1. Unique monitor on HDMI-1 migrates to EDID key cleanly.
        let mut settings = AppSettings {
            ddc_min_floor: HashMap::from([("HDMI-1".into(), 20)]),
            ..Default::default()
        };
        let unique_ext = vec![ExternalDisplaySnapshot {
            id: "HDMI-1".into(),
            edid_vendor: "DEL".into(),
            edid_model: "U2723QE".into(),
            edid_product_code: 0x41d9,
            edid_serial_binary: 0x0001_1111,
            ..Default::default()
        }];
        assert!(migrate_legacy_ddc_floors(&mut settings, &unique_ext));
        assert!(!settings.ddc_min_floor.contains_key("HDMI-1"));
        assert_eq!(floor_for_target(&settings, &unique_ext[0].target()), 20);

        // 2. Indistinguishable monitors (both lack serials, identical product code) MUST retain legacy key!
        let mut ambig_settings = AppSettings {
            ddc_min_floor: HashMap::from([("HDMI-1".into(), 30)]),
            ..Default::default()
        };
        let clone_a = ExternalDisplaySnapshot {
            id: "HDMI-1".into(),
            edid_vendor: "DEL".into(),
            edid_model: "U2723QE".into(),
            edid_product_code: 0x41d9,
            ..Default::default()
        };
        let clone_b = ExternalDisplaySnapshot {
            id: "DP-1".into(),
            ..clone_a.clone()
        };
        assert!(!migrate_legacy_ddc_floors(
            &mut ambig_settings,
            &[clone_a, clone_b]
        ));
        assert_eq!(ambig_settings.ddc_min_floor.get("HDMI-1"), Some(&30));

        // 3. Disconnected legacy key is retained untouched.
        let mut disconnected_settings = AppSettings {
            ddc_min_floor: HashMap::from([("DP-2".into(), 10)]),
            ..Default::default()
        };
        assert!(!migrate_legacy_ddc_floors(&mut disconnected_settings, &unique_ext));
        assert_eq!(disconnected_settings.ddc_min_floor.get("DP-2"), Some(&10));
    }
}
