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
    Demo,
    Help,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    pub auto_refresh: bool,
    /// Watch for heat incidents while the window is hidden.
    pub background_monitoring: bool,
    /// Experimental: change active fan curves while CPU Power Tuning stays on.
    pub edit_fans_with_power_limits: bool,
    /// Put the user's fan curve and power limits back after sleep, profile and charger changes.
    pub keep_cooling: bool,
    pub linked_brightness: bool,
    pub ddc_min_floor: HashMap<String, i32>,
    pub theme: ThemePreference,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_refresh: false,
            background_monitoring: true,
            edit_fans_with_power_limits: false,
            keep_cooling: false,
            linked_brightness: false,
            ddc_min_floor: HashMap::new(),
            theme: ThemePreference::default(),
            extra: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[repr(i32)]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::System),
            1 => Some(Self::Light),
            2 => Some(Self::Dark),
            _ => None,
        }
    }

    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Self::System => system_dark,
            Self::Light => false,
            Self::Dark => true,
        }
    }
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
        "--demo" => CliCommand::Demo,
        "--step-monitor-brightness" => {
            let val = iter.next().ok_or_else(|| {
                "Missing percentage delta for --step-monitor-brightness".to_string()
            })?;
            CliCommand::StepMonitorBrightness(parse_step_delta(&val.as_ref().to_string_lossy())?)
        }
        "--step-laptop-brightness" => {
            let val = iter.next().ok_or_else(|| {
                "Missing percentage delta for --step-laptop-brightness".to_string()
            })?;
            CliCommand::StepLaptopBrightness(parse_step_delta(&val.as_ref().to_string_lossy())?)
        }
        "--set-monitor-input" => {
            let val = iter.next().ok_or_else(|| {
                "Missing MCCS input code (e.g. 0x11) for --set-monitor-input".to_string()
            })?;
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
        return Err(format!(
            "Brightness step {parsed} must be between -100 and 100"
        ));
    }
    Ok(parsed)
}

fn parse_hex_or_dec_u16(raw: &str) -> Result<u16, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u16::from_str_radix(hex, 16).map_err(|_| format!("Invalid hex code `{raw}`"))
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

fn xdg_config_root() -> io::Result<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .ok_or_else(|| io::Error::other("Could not locate desktop configuration directory"))
}

pub fn config_dir() -> io::Result<PathBuf> {
    Ok(xdg_config_root()?.join("zervelith"))
}

fn legacy_config_dir() -> io::Result<PathBuf> {
    Ok(xdg_config_root()?.join("tuf-helper"))
}

pub fn load_settings() -> io::Result<AppSettings> {
    let legacy = legacy_config_dir().ok();
    load_settings_with_migration(&config_dir()?, legacy.as_deref())
}

fn has_saved_config(dir: &Path) -> io::Result<bool> {
    for name in ["config.json", "auto_refresh"] {
        match fs::metadata(dir.join(name)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn load_settings_with_migration(
    current_dir: &Path,
    legacy_dir: Option<&Path>,
) -> io::Result<AppSettings> {
    let current_path = current_dir.join("config.json");
    if has_saved_config(current_dir)? {
        return load_settings_from(&current_path);
    }
    if let Some(old_dir) = legacy_dir {
        if has_saved_config(old_dir)? {
            let migrated = load_settings_from(&old_dir.join("config.json"))?;
            write_settings_to(&current_path, &migrated)?;
            return Ok(migrated);
        }
    }
    load_settings_from(&current_path)
}

fn load_settings_from(path: &Path) -> io::Result<AppSettings> {
    let read_legacy = || {
        fs::read_to_string(path.with_file_name("auto_refresh"))
            .is_ok_and(|value| value.trim() == "1")
    };
    match fs::read(path) {
        Ok(raw) => {
            let mut settings = parse_settings(&raw)?;
            // Older JSON may omit this field even when the original marker was set.
            let explicit_auto_refresh = serde_json::from_slice::<serde_json::Value>(&raw)
                .is_ok_and(|value| value.get("auto_refresh").is_some());
            if !explicit_auto_refresh {
                settings.auto_refresh = read_legacy();
            }
            Ok(settings)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(AppSettings {
            auto_refresh: read_legacy(),
            ..Default::default()
        }),
        Err(error) => Err(error),
    }
}

fn parse_settings(raw: &[u8]) -> io::Result<AppSettings> {
    serde_json::from_slice(raw).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub fn save_settings(settings: &AppSettings) -> io::Result<()> {
    save_settings_to(&config_dir()?.join("config.json"), settings)
}

fn save_settings_to(path: &Path, settings: &AppSettings) -> io::Result<()> {
    load_settings_from(path)?;
    write_settings_to(path, settings)
}

fn write_settings_to(path: &Path, settings: &AppSettings) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Invalid settings path"))?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, settings).map_err(io::Error::other)?;
    writeln!(tmp)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

pub fn recover_settings(settings: &AppSettings) -> io::Result<PathBuf> {
    let legacy = legacy_config_dir().ok();
    recover_settings_with_migration(&config_dir()?, legacy.as_deref(), settings)
}

#[cfg_attr(not(test), allow(dead_code))]
fn recover_settings_at(config: &Path, settings: &AppSettings) -> io::Result<PathBuf> {
    recover_settings_with_migration(config, None, settings)
}

fn recover_settings_with_migration(
    config: &Path,
    legacy: Option<&Path>,
    settings: &AppSettings,
) -> io::Result<PathBuf> {
    let path = config.join("config.json");
    let source = match fs::read(&path) {
        Ok(original) => original,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(old_path) = legacy.map(|dir| dir.join("config.json")) else {
                return Err(error);
            };
            fs::read(&old_path)?
        }
        Err(error) => return Err(error),
    };
    if parse_settings(&source).is_ok() {
        return Err(io::Error::other(
            "Saved preferences are readable. Reopen Zervelith to load them.",
        ));
    }
    fs::create_dir_all(config)?;
    let mut backup = tempfile::Builder::new()
        .prefix("config.json.backup-")
        .tempfile_in(config)?;
    backup.write_all(&source)?;
    backup.as_file().sync_all()?;
    let (_, backup_path) = backup.keep()?;
    fs::File::open(config)?.sync_all()?;
    if let Ok(current) = fs::read(&path) {
        if current != source {
            return Err(io::Error::other(
                "Saved preferences changed. Reopen Zervelith to load them.",
            ));
        }
    }
    write_settings_to(&path, settings)?;
    Ok(backup_path)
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
pub fn monitor_target_settings_key(
    target: &zervelith_core::dbus::display::DisplayTarget,
) -> String {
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
        Some(edid)
            if !edid.vendor.is_empty() || !edid.model.is_empty() || edid.product_code != 0 =>
        {
            format!("{}:{}:p{:04x}", edid.vendor, edid.model, edid.product_code)
        }
        _ => target.connector.clone(),
    }
}

fn legacy_edid_key(target: &zervelith_core::dbus::display::DisplayTarget) -> Option<String> {
    let edid = target.edid.as_ref()?;
    Some(monitor_settings_key(
        &edid.vendor,
        &edid.model,
        &edid.serial,
        &target.connector,
    ))
}

fn legacy_connector_matches(connector: &str, key: &str) -> bool {
    zervelith_core::ddcci_linux::connector_matches_drm(connector, key)
        || zervelith_core::ddcci_linux::connector_matches_drm(key, connector)
}

/// Looks up the calibrated minimum, including old EDID and connector preferences.
pub fn floor_for_target(
    settings: &AppSettings,
    target: &zervelith_core::dbus::display::DisplayTarget,
) -> i32 {
    let primary_key = monitor_target_settings_key(target);
    if let Some(&v) = settings.ddc_min_floor.get(&primary_key) {
        return v.clamp(0, 80);
    }
    if let Some(&v) = legacy_edid_key(target).and_then(|key| settings.ddc_min_floor.get(&key)) {
        return v.clamp(0, 80);
    }
    if let Some(&v) = settings.ddc_min_floor.get(&target.connector) {
        return v.clamp(0, 80);
    }
    let mut aliased = settings
        .ddc_min_floor
        .iter()
        .filter(|(key, _)| legacy_connector_matches(&target.connector, key));
    match (aliased.next(), aliased.next()) {
        (Some((_, &floor)), None) => floor.clamp(0, 80),
        _ => 0,
    }
}

/// Migrates legacy connector-keyed or binary-omitted floor entries ONLY when a unique connected monitor matches unambiguously.
pub fn migrate_legacy_ddc_floors(
    settings: &mut AppSettings,
    externals: &[zervelith_core::dbus::display::ExternalDisplaySnapshot],
) -> bool {
    let mut changed = false;
    let mut existing_keys: Vec<String> = settings.ddc_min_floor.keys().cloned().collect();
    // Prefer the more specific legacy EDID setting when both map to the same monitor.
    existing_keys.sort_by(|a, b| b.contains(':').cmp(&a.contains(':')).then(a.cmp(b)));

    for key in existing_keys {
        let mut matching = externals.iter().map(|ext| ext.target()).filter(|target| {
            if key.contains(':') {
                legacy_edid_key(target).as_ref() == Some(&key)
            } else {
                legacy_connector_matches(&target.connector, &key)
            }
        });
        let (Some(target), None) = (matching.next(), matching.next()) else {
            continue;
        };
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
    scheme != 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_cli_commands_and_rejects_invalid_flags() {
        assert_eq!(parse_cli_args(["zervelith"]).unwrap(), CliCommand::Open);
        assert_eq!(
            parse_cli_args(["zervelith", "--minimized"]).unwrap(),
            CliCommand::Minimized
        );
        assert_eq!(
            parse_cli_args(["zervelith", "--toggle"]).unwrap(),
            CliCommand::Toggle
        );
        assert_eq!(
            parse_cli_args(["zervelith", "--cycle-profile"]).unwrap(),
            CliCommand::CycleProfile
        );
        assert_eq!(
            parse_cli_args(["zervelith", "--list-displays"]).unwrap(),
            CliCommand::ListDisplays
        );
        assert_eq!(
            parse_cli_args(["zervelith", "--diagnose"]).unwrap(),
            CliCommand::Diagnose
        );
        assert_eq!(
            parse_cli_args(["zervelith", "--demo"]).unwrap(),
            CliCommand::Demo
        );
        assert_eq!(
            parse_cli_args(["zervelith", "--step-monitor-brightness", "+10"]).unwrap(),
            CliCommand::StepMonitorBrightness(10)
        );
        assert_eq!(
            parse_cli_args(["zervelith", "--step-laptop-brightness=-15"]).unwrap(),
            CliCommand::StepLaptopBrightness(-15)
        );
        assert_eq!(
            parse_cli_args(["zervelith", "--set-monitor-input", "0x11"]).unwrap(),
            CliCommand::SetMonitorInput(0x11)
        );
        assert!(parse_cli_args(["zervelith", "--step-monitor-brightness", "150"]).is_err());
        assert!(parse_cli_args(["zervelith", "--unknown"]).is_err());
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
        let legacy = dir.path().join("auto_refresh");
        let json_path = dir.path().join("config.json");
        assert!(!load_settings_from(&json_path).unwrap().auto_refresh);
        fs::write(&legacy, "1\n").unwrap();
        assert!(load_settings_from(&json_path).unwrap().auto_refresh);
        fs::write(
            &json_path,
            r#"{"linked_brightness":true,"unknown":{"value":42}}"#,
        )
        .unwrap();
        let migrated = load_settings_from(&json_path).unwrap();
        assert_eq!(migrated.theme, ThemePreference::System);
        assert!(migrated.auto_refresh);
        assert!(migrated.linked_brightness);
        let cfg = AppSettings {
            auto_refresh: false,
            ddc_min_floor: HashMap::from([("HDMI-1".into(), 20)]),
            theme: ThemePreference::Light,
            ..migrated
        };
        save_settings_to(&json_path, &cfg).unwrap();
        assert_eq!(load_settings_from(&json_path).unwrap(), cfg);
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "1\n");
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
    fn background_monitoring_is_on_until_turned_off() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(load_settings_from(&path).unwrap().background_monitoring);
        // A file written before the setting existed keeps the default.
        fs::write(&path, r#"{"auto_refresh":true}"#).unwrap();
        let mut settings = load_settings_from(&path).unwrap();
        assert!(settings.background_monitoring);
        settings.background_monitoring = false;
        save_settings_to(&path, &settings).unwrap();
        assert!(!load_settings_from(&path).unwrap().background_monitoring);
    }

    #[test]
    fn editing_fans_with_power_limits_is_off_until_turned_on() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"auto_refresh":true}"#).unwrap();
        let mut settings = load_settings_from(&path).unwrap();
        assert!(!settings.edit_fans_with_power_limits);
        assert!(!settings.keep_cooling);
        settings.edit_fans_with_power_limits = true;
        save_settings_to(&path, &settings).unwrap();
        assert!(
            load_settings_from(&path)
                .unwrap()
                .edit_fans_with_power_limits
        );
    }

    #[test]
    fn settings_save_preserves_a_malformed_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let malformed = b"{\"auto_refresh\": true,";
        fs::write(&path, malformed).unwrap();

        assert!(save_settings_to(&path, &AppSettings::default()).is_err());
        assert_eq!(fs::read(&path).unwrap(), malformed);
    }

    #[test]
    fn explicit_recovery_backs_up_original_bytes_before_replacing_settings() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = b"{\"theme\":\xff}";
        fs::write(&path, original).unwrap();
        let defaults = AppSettings::default();
        let backup = recover_settings_at(dir.path(), &defaults).unwrap();
        assert_eq!(backup.parent(), Some(dir.path()));
        assert_eq!(fs::read(backup).unwrap(), original);
        assert_eq!(load_settings_from(&path).unwrap(), defaults);
        assert!(recover_settings_at(dir.path(), &defaults).is_err());
    }

    #[test]
    fn migrates_legacy_tuf_helper_config_once_and_recovers_malformed_legacy_safely() {
        let root = tempdir().unwrap();
        let current = root.path().join("zervelith");
        let legacy = root.path().join("tuf-helper");
        fs::create_dir_all(&legacy).unwrap();
        let legacy_json = legacy.join("config.json");
        let legacy_cfg = AppSettings {
            auto_refresh: true,
            background_monitoring: false,
            edit_fans_with_power_limits: true,
            keep_cooling: true,
            linked_brightness: true,
            ddc_min_floor: HashMap::from([("LG:27GL850:123".into(), 25)]),
            theme: ThemePreference::Dark,
            extra: HashMap::new(),
        };
        write_settings_to(&legacy_json, &legacy_cfg).unwrap();

        let loaded = load_settings_with_migration(&current, Some(&legacy)).unwrap();
        assert_eq!(loaded, legacy_cfg);
        assert!(current.join("config.json").is_file());

        // Subsequent updates to the canonical zervelith config are never overwritten by old data.
        let updated = AppSettings {
            theme: ThemePreference::Light,
            ..legacy_cfg
        };
        write_settings_to(&current.join("config.json"), &updated).unwrap();
        assert_eq!(
            load_settings_with_migration(&current, Some(&legacy)).unwrap(),
            updated
        );

        // Malformed legacy config errors cleanly instead of discarding settings, and can recover.
        let malformed_dir = root.path().join("zervelith-bad");
        let malformed_legacy = root.path().join("tuf-helper-bad");
        fs::create_dir_all(&malformed_legacy).unwrap();
        let malformed_bytes = b"{\"theme\":\xff}";
        fs::write(malformed_legacy.join("config.json"), malformed_bytes).unwrap();
        assert!(load_settings_with_migration(&malformed_dir, Some(&malformed_legacy)).is_err());
        let backup =
            recover_settings_with_migration(&malformed_dir, Some(&malformed_legacy), &updated)
                .unwrap();
        assert_eq!(fs::read(backup).unwrap(), malformed_bytes);
        assert_eq!(
            load_settings_with_migration(&malformed_dir, Some(&malformed_legacy)).unwrap(),
            updated
        );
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
        use zervelith_core::dbus::display::ExternalDisplaySnapshot;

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
        assert_eq!(floor_for_target(&settings, &unique_ext[0].target()), 20);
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

        let mut model_settings = AppSettings {
            ddc_min_floor: HashMap::from([("DEL:U2723QE:".into(), 45)]),
            ..Default::default()
        };
        let second_identical_monitor = ExternalDisplaySnapshot {
            id: "DP-1".into(),
            edid_serial_binary: 0x0002_2222,
            ..unique_ext[0].clone()
        };
        assert!(!migrate_legacy_ddc_floors(
            &mut model_settings,
            &[unique_ext[0].clone(), second_identical_monitor],
        ));
        assert!(migrate_legacy_ddc_floors(&mut model_settings, &unique_ext));
        assert_eq!(
            floor_for_target(&model_settings, &unique_ext[0].target()),
            45
        );

        // 3. Disconnected legacy key is retained untouched.
        let mut disconnected_settings = AppSettings {
            ddc_min_floor: HashMap::from([("DP-2".into(), 10)]),
            ..Default::default()
        };
        assert!(!migrate_legacy_ddc_floors(
            &mut disconnected_settings,
            &unique_ext
        ));
        assert_eq!(disconnected_settings.ddc_min_floor.get("DP-2"), Some(&10));
    }
}
