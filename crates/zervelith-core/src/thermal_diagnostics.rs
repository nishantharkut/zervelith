use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::dbus::asus_client::{
    is_responsive_fan_curve, match_named_fan_preset, validate_hot_fan_duty, FanCurveProfile,
};

pub const INCIDENT_TRIGGER_TEMP_C: f32 = 90.0;
pub const INCIDENT_RECOVERY_TEMP_C: f32 = 75.0;
const PRE_INCIDENT_WINDOW_MS: u64 = 60_000;
const MAX_PRE_INCIDENT_SAMPLES: usize = 90;
const MAX_FAN_OPERATIONS: usize = 400;
const MAX_INCIDENTS: usize = 100;
const MAX_HISTORY_RECORDS: usize = 2_000;

/// Current Unix epoch timestamp in milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Three-layer verified cooling state combining Zervelith selection, `asusd` config, and kernel hwmon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FanVerificationState {
    Automatic,
    CustomActive,
    CustomInactive,
    Applying,
    VerificationFailed,
    RecoveryRequired,
}

impl FanVerificationState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic",
            Self::CustomActive => "Custom active",
            Self::CustomInactive => "Custom inactive",
            Self::Applying => "Applying",
            Self::VerificationFailed => "Verification failed",
            Self::RecoveryRequired => "Recovery required",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Automatic => "Firmware controls cooling",
            Self::CustomActive => "Saved curves enabled and kernel confirms custom mode",
            Self::CustomInactive => "Saved custom curve data exists in asusd but is disabled",
            Self::Applying => "Fan curve change is in progress",
            Self::VerificationFailed => "Requested, asusd, and kernel cooling states disagree",
            Self::RecoveryRequired => "Cooling state could not be confirmed after error",
        }
    }

    pub const fn is_error(self) -> bool {
        matches!(self, Self::VerificationFailed | Self::RecoveryRequired)
    }
}

/// Returns whether `curves` match a built-in responsive or development preset.
pub fn is_builtin_preset_curves(curves: &[FanCurveProfile]) -> bool {
    match_named_fan_preset(curves).is_some()
        || (curves.len() == 2
            && curves.iter().all(|c| {
                let mut check = c.clone();
                check.enabled = true;
                is_responsive_fan_curve(&check)
            }))
}

/// Evaluates three-layer fan state from in-flight status, `asusd` curves, and kernel `pwm*_enable`.
pub fn evaluate_fan_verification_state(
    applying: bool,
    recovery_required: bool,
    last_verification_failed: bool,
    curves: Option<&[FanCurveProfile]>,
    kernel_modes: Option<[u8; 2]>,
    has_saved_custom_data: bool,
) -> FanVerificationState {
    if applying {
        return FanVerificationState::Applying;
    }
    if recovery_required {
        return FanVerificationState::RecoveryRequired;
    }
    if last_verification_failed {
        return FanVerificationState::VerificationFailed;
    }
    let Some(curves) = curves.filter(|c| !c.is_empty()) else {
        return FanVerificationState::VerificationFailed;
    };
    let all_enabled = curves.iter().all(|c| c.enabled);
    let all_disabled = curves.iter().all(|c| !c.enabled);
    if !all_enabled && !all_disabled {
        return FanVerificationState::VerificationFailed;
    }
    match (all_enabled, kernel_modes) {
        (true, Some([1, 1])) => FanVerificationState::CustomActive,
        (false, Some([2, 2])) => {
            if has_saved_custom_data || is_builtin_preset_curves(curves) {
                FanVerificationState::CustomInactive
            } else {
                FanVerificationState::Automatic
            }
        }
        _ => FanVerificationState::VerificationFailed,
    }
}

/// Summarizes `asusd` saved fan curve state for the Cooling status view.
pub fn format_asusd_layer_status(curves: Option<&[FanCurveProfile]>) -> String {
    let Some(curves) = curves.filter(|c| !c.is_empty()) else {
        return "Unavailable".into();
    };
    let enabled_count = curves.iter().filter(|c| c.enabled).count();
    let preset_tag = if let Some(preset) = match_named_fan_preset(curves) {
        format!(" · {}", preset.label())
    } else if curves.len() == 2
        && curves.iter().all(|c| {
            let mut probe = c.clone();
            probe.enabled = true;
            is_responsive_fan_curve(&probe)
        })
    {
        " · Responsive".into()
    } else {
        String::new()
    };
    if enabled_count == curves.len() {
        format!("Enabled ({} fans){preset_tag}", curves.len())
    } else if enabled_count == 0 {
        format!("Disabled ({} fans){preset_tag}", curves.len())
    } else {
        format!("Mixed ({enabled_count}/{})", curves.len())
    }
}

/// Summarizes kernel `asus_custom_fan_curve` `pwm*_enable` readback for the Cooling status view.
pub fn format_kernel_layer_status(modes: Option<[u8; 2]>) -> String {
    match modes {
        Some([1, 1]) => "Custom [1, 1]".into(),
        Some([2, 2]) => "Automatic [2, 2]".into(),
        Some([a, b]) => format!("Mismatch [{a}, {b}]"),
        None => "Unavailable".into(),
    }
}

/// Compact representation of a fan curve for structured audit logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanCurveLogEntry {
    pub fan_name: String,
    pub enabled: bool,
    pub temp: [u8; 8],
    pub pwm: [u8; 8],
}

impl From<&FanCurveProfile> for FanCurveLogEntry {
    fn from(c: &FanCurveProfile) -> Self {
        Self {
            fan_name: c.fan_name.clone(),
            enabled: c.enabled,
            temp: c.temp,
            pwm: c.pwm,
        }
    }
}

/// Structured audit record for every fan-control operation and state revalidation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanOperationRecord {
    pub op_id: String,
    pub timestamp_unix_ms: u64,
    pub initiating_action: String,
    pub profile_before: Option<u32>,
    pub profile_after: Option<u32>,
    pub saved_curves: Vec<FanCurveLogEntry>,
    pub kernel_fan_modes: Option<[u8; 2]>,
    pub ac_online: Option<bool>,
    pub battery_status: Option<String>,
    pub recovery_attempted: bool,
    pub recovery_reason: Option<String>,
    pub error: Option<String>,
    pub verification_state: FanVerificationState,
}

/// Top CPU-consuming process name and percentage (omits command-line arguments for privacy).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopProcessCpu {
    pub name: String,
    pub cpu_percent: f32,
}

/// Single 1-second thermal and system telemetry sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThermalHistorySample {
    pub timestamp_unix_ms: u64,
    pub cpu_temp_c: Option<f32>,
    pub gpu_temp_c: Option<f32>,
    pub cpu_fan_rpm: Option<u32>,
    pub gpu_fan_rpm: Option<u32>,
    pub cpu_usage_pct: Option<f32>,
    pub cpu_avg_mhz: Option<u32>,
    pub cpu_max_mhz: Option<u32>,
    pub package_power_watts: Option<f32>,
    pub battery_power_watts: Option<f32>,
    pub ac_online: Option<bool>,
    pub active_profile: Option<u32>,
    pub fan_state: FanVerificationState,
    pub kernel_modes: Option<[u8; 2]>,
    pub cpu_boost: Option<bool>,
    pub spl_watts: Option<i32>,
    pub sppt_watts: Option<i32>,
    pub fppt_watts: Option<i32>,
}

/// Completed thermal incident captured when CPU temperature exceeds `90°C`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThermalIncident {
    pub incident_id: String,
    pub started_unix_ms: u64,
    pub ended_unix_ms: u64,
    pub peak_temp_c: f32,
    pub recovery_seconds_to_below_75c: Option<f32>,
    pub pre_incident_samples: Vec<ThermalHistorySample>,
    pub top_processes: Vec<TopProcessCpu>,
    pub active_profile: Option<u32>,
    pub ac_online: Option<bool>,
    pub battery_status: Option<String>,
    pub requested_fan_mode: String,
    pub observed_asusd_custom: Option<bool>,
    pub observed_kernel_modes: Option<[u8; 2]>,
    pub cpu_fan_rpm: Option<u32>,
    pub gpu_fan_rpm: Option<u32>,
    pub cpu_boost: Option<bool>,
    pub package_power_watts: Option<f32>,
    pub cpu_avg_mhz: Option<u32>,
    pub cpu_max_mhz: Option<u32>,
    pub spl_watts: Option<i32>,
    pub sppt_watts: Option<i32>,
    pub fppt_watts: Option<i32>,
    pub surrounding_fan_ops: Vec<FanOperationRecord>,
}

/// Persisted per-profile backup of user-defined fan curves before preset application.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserCurveBackupStore {
    pub profiles: HashMap<u32, Vec<FanCurveProfile>>,
}

impl UserCurveBackupStore {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)?;
        fs::write(path, body)
    }

    /// Preserves `curves` if they represent a user-defined curve rather than a built-in preset.
    ///
    /// `asusd` does not say whether a curve is the user's or the factory one. After a firmware
    /// reset the factory curve is stored but switched off, so a switched-off curve never replaces
    /// a usable backup. A curve that the hot-end check would refuse to restore is not stored.
    pub fn preserve_if_user_defined(&mut self, profile: u32, curves: &[FanCurveProfile]) -> bool {
        if curves.len() != 2
            || is_builtin_preset_curves(curves)
            || validate_hot_fan_duty(curves).is_err()
        {
            return false;
        }
        let active = curves.iter().all(|curve| curve.enabled);
        let has_usable_backup = self
            .get(profile)
            .is_some_and(|saved| validate_hot_fan_duty(saved).is_ok());
        if !active && has_usable_backup {
            return false;
        }
        self.profiles.insert(profile, curves.to_vec());
        true
    }

    pub fn get(&self, profile: u32) -> Option<&[FanCurveProfile]> {
        self.profiles.get(&profile).map(Vec::as_slice)
    }
}

/// Local bounded storage paths for Zervelith fan audit logs, thermal history, and incidents.
#[derive(Debug, Clone)]
pub struct DiagnosticsStore {
    pub dir: PathBuf,
}

impl DiagnosticsStore {
    pub fn default_dir() -> PathBuf {
        let base = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join(".local/share"))
            })
            .unwrap_or_else(env::temp_dir);
        base.join("zervelith")
    }

    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn fan_ops_path(&self) -> PathBuf {
        self.dir.join("fan_operations.jsonl")
    }

    pub fn incidents_path(&self) -> PathBuf {
        self.dir.join("thermal_incidents.jsonl")
    }

    pub fn history_path(&self) -> PathBuf {
        self.dir.join("thermal_history.jsonl")
    }

    pub fn user_curves_path(&self) -> PathBuf {
        self.dir.join("user_fan_curves.json")
    }

    pub fn cooling_path(&self) -> PathBuf {
        self.dir.join("cooling.json")
    }

    pub fn append_fan_op(&self, record: &FanOperationRecord) {
        let _ = append_jsonl_bounded(&self.fan_ops_path(), record, MAX_FAN_OPERATIONS);
    }

    pub fn recent_fan_ops(&self, limit: usize) -> Vec<FanOperationRecord> {
        read_recent_jsonl(&self.fan_ops_path(), limit)
    }

    pub fn append_incident(&self, incident: &ThermalIncident) {
        let _ = append_jsonl_bounded(&self.incidents_path(), incident, MAX_INCIDENTS);
    }

    pub fn recent_incidents(&self, limit: usize) -> Vec<ThermalIncident> {
        read_recent_jsonl(&self.incidents_path(), limit)
    }

    pub fn append_history(&self, sample: &ThermalHistorySample) {
        let _ = append_jsonl_bounded(&self.history_path(), sample, MAX_HISTORY_RECORDS);
    }

    pub fn recent_history(&self, limit: usize) -> Vec<ThermalHistorySample> {
        read_recent_jsonl(&self.history_path(), limit)
    }
}

impl Default for DiagnosticsStore {
    fn default() -> Self {
        Self::new(Self::default_dir())
    }
}

pub fn append_jsonl_bounded<T: Serialize>(
    path: &Path,
    record: &T,
    max_records: usize,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_string(record)?;
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(file, "{line}")?;
    }
    trim_jsonl_if_needed(path, max_records)
}

fn trim_jsonl_if_needed(path: &Path, max_records: usize) -> std::io::Result<()> {
    if max_records == 0 {
        return Ok(());
    }
    let file = fs::File::open(path)?;
    let reader = BufReader::new(file);
    let lines: Vec<String> = reader
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() <= max_records + max_records / 4 {
        return Ok(());
    }
    let keep_from = lines.len() - max_records;
    let tmp = path.with_extension("jsonl.tmp");
    {
        let mut out = fs::File::create(&tmp)?;
        for line in &lines[keep_from..] {
            writeln!(out, "{line}")?;
        }
    }
    fs::rename(tmp, path)
}

pub fn read_recent_jsonl<T: DeserializeOwned>(path: &Path, limit: usize) -> Vec<T> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut parsed: Vec<T> = reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<T>(&line).ok())
        .collect();
    if parsed.len() > limit {
        parsed.drain(0..(parsed.len() - limit));
    }
    parsed
}

/// Computes total CPU utilization percentage from `/proc/stat` deltas.
#[derive(Debug, Default)]
pub struct CpuUsageSampler {
    prev: Option<(u64, u64)>,
}

impl CpuUsageSampler {
    pub fn sample(&mut self) -> Option<f32> {
        let raw = fs::read_to_string("/proc/stat").ok()?;
        self.sample_from_str(&raw)
    }

    pub fn sample_from_str(&mut self, proc_stat: &str) -> Option<f32> {
        let (total, idle) = parse_proc_stat_cpu(proc_stat)?;
        let out = self.prev.and_then(|(prev_total, prev_idle)| {
            let dt = total.saturating_sub(prev_total);
            let di = idle.saturating_sub(prev_idle);
            (dt > 0).then(|| ((dt.saturating_sub(di)) as f32 / dt as f32) * 100.0)
        });
        self.prev = Some((total, idle));
        out
    }
}

fn parse_proc_stat_cpu(raw: &str) -> Option<(u64, u64)> {
    let line = raw.lines().find(|l| l.starts_with("cpu "))?;
    let nums: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
    let total: u64 = nums.iter().sum();
    Some((total, idle))
}

/// Reads current CPU frequencies across all logical CPUs in MHz `(average, peak)`.
pub fn read_cpu_frequencies_mhz() -> (Option<u32>, Option<u32>) {
    let Ok(entries) = fs::read_dir("/sys/devices/system/cpu") else {
        return (None, None);
    };
    let mut sum: u64 = 0;
    let mut count: u64 = 0;
    let mut peak: u32 = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("cpu") || !name_str[3..].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(khz) = fs::read_to_string(entry.path().join("cpufreq/scaling_cur_freq"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .ok_or(())
        else {
            continue;
        };
        let mhz = khz / 1_000;
        sum += u64::from(mhz);
        count += 1;
        peak = peak.max(mhz);
    }
    match sum.checked_div(count) {
        Some(average) => (Some(average as u32), Some(peak)),
        None => (None, None),
    }
}

/// Reads CPU boost state from `/sys/devices/system/cpu/cpufreq/boost`.
pub fn read_cpu_boost_enabled() -> Option<bool> {
    match fs::read_to_string("/sys/devices/system/cpu/cpufreq/boost")
        .ok()?
        .trim()
    {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Samples package power in watts without elevated privileges: the AMD APU sensor when there is
/// one, otherwise RAPL when `energy_uj` is readable.
#[derive(Debug)]
pub struct PackagePowerSampler {
    hwmon_root: PathBuf,
    rapl_energy: PathBuf,
    prev: Option<(Instant, u64)>,
}

impl Default for PackagePowerSampler {
    fn default() -> Self {
        Self::at(
            "/sys/class/hwmon",
            "/sys/class/powercap/intel-rapl:0/energy_uj",
        )
    }
}

impl PackagePowerSampler {
    pub fn at(hwmon_root: impl Into<PathBuf>, rapl_energy: impl Into<PathBuf>) -> Self {
        Self {
            hwmon_root: hwmon_root.into(),
            rapl_energy: rapl_energy.into(),
            prev: None,
        }
    }

    pub fn sample(&mut self) -> Option<f32> {
        if let Some(watts) = read_apu_power_watts(&self.hwmon_root) {
            self.prev = None;
            return Some(watts);
        }
        let uj = fs::read_to_string(&self.rapl_energy)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        let now = Instant::now();
        let watts = self.prev.and_then(|(prev_t, prev_uj)| {
            let dt = now.duration_since(prev_t).as_secs_f32();
            (dt > 0.1 && uj >= prev_uj).then(|| (uj - prev_uj) as f32 / 1_000_000.0 / dt)
        });
        self.prev = Some((now, uj));
        watts
    }
}

/// Reads `power1_input` of the one AMD APU, which the kernel documents as including CPU power.
///
/// `amdgpu` shows the `vddnb` voltage label only when the kernel itself flags the chip as an APU,
/// so a discrete GPU never has it. No label, or more than one match, means unavailable.
fn read_apu_power_watts(hwmon_root: &Path) -> Option<f32> {
    let read = |path: PathBuf| fs::read_to_string(path).ok();
    let mut apus = fs::read_dir(hwmon_root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| {
            read(dir.join("name")).is_some_and(|name| name.trim() == "amdgpu")
                // Checked before any other file so a sleeping discrete GPU is never touched.
                && read(dir.join("device/power/runtime_status"))
                    .is_some_and(|status| status.trim() == "active")
                && read(dir.join("in1_label")).is_some_and(|label| label.trim() == "vddnb")
        });
    let apu = apus.next()?;
    if apus.next().is_some() {
        return None;
    }
    let microwatts: u64 = read(apu.join("power1_input"))?.trim().parse().ok()?;
    // A running package never draws 0 W, so zero means the firmware does not report it.
    (microwatts > 0).then_some(microwatts as f32 / 1_000_000.0)
}

/// Samples top CPU-consuming processes using `/proc/<pid>/comm` only (no command arguments).
#[derive(Debug, Default)]
pub struct TopProcessSampler {
    prev_proc: HashMap<u32, (String, u64)>,
    prev_total_jiffies: Option<u64>,
    last_top: Vec<TopProcessCpu>,
}

impl TopProcessSampler {
    pub fn sample(&mut self, max_items: usize) -> Vec<TopProcessCpu> {
        let Ok(proc_stat) = fs::read_to_string("/proc/stat") else {
            return self.last_top.clone();
        };
        let Some((total_jiffies, _)) = parse_proc_stat_cpu(&proc_stat) else {
            return self.last_top.clone();
        };
        let mut current: HashMap<u32, (String, u64)> = HashMap::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return self.last_top.clone();
        };
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let path = entry.path();
            let Ok(comm) = fs::read_to_string(path.join("comm")) else {
                continue;
            };
            let name = comm.trim().to_string();
            if name.is_empty() {
                continue;
            }
            let Ok(stat) = fs::read_to_string(path.join("stat")) else {
                continue;
            };
            if let Some(ticks) = parse_pid_stat_ticks(&stat) {
                current.insert(pid, (name, ticks));
            }
        }
        if let Some(prev_total) = self.prev_total_jiffies {
            let dt = total_jiffies.saturating_sub(prev_total);
            if dt > 0 {
                let cpus = std::thread::available_parallelism()
                    .map(|n| n.get() as f32)
                    .unwrap_or(1.0);
                let mut by_name: HashMap<String, f32> = HashMap::new();
                for (pid, (name, ticks)) in &current {
                    if let Some((prev_name, prev_ticks)) = self.prev_proc.get(pid) {
                        if prev_name == name && *ticks >= *prev_ticks {
                            let pct = ((*ticks - *prev_ticks) as f32 / dt as f32) * 100.0 * cpus;
                            if pct >= 0.5 {
                                *by_name.entry(name.clone()).or_default() += pct;
                            }
                        }
                    }
                }
                let mut ranked: Vec<TopProcessCpu> = by_name
                    .into_iter()
                    .map(|(name, cpu_percent)| TopProcessCpu {
                        name,
                        cpu_percent: (cpu_percent * 10.0).round() / 10.0,
                    })
                    .collect();
                ranked.sort_by(|a, b| {
                    b.cpu_percent
                        .partial_cmp(&a.cpu_percent)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                ranked.truncate(max_items);
                self.last_top = ranked;
            }
        }
        self.prev_proc = current;
        self.prev_total_jiffies = Some(total_jiffies);
        self.last_top.clone()
    }

    pub fn last(&self) -> &[TopProcessCpu] {
        &self.last_top
    }
}

fn parse_pid_stat_ticks(stat: &str) -> Option<u64> {
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After ') ', state is index 0; utime is index 11, stime is index 12.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

#[derive(Debug, Clone)]
struct PendingIncident {
    incident_id: String,
    started_unix_ms: u64,
    peak_temp_c: f32,
    pre_incident_samples: Vec<ThermalHistorySample>,
    top_processes: Vec<TopProcessCpu>,
    active_profile: Option<u32>,
    ac_online: Option<bool>,
    battery_status: Option<String>,
    requested_fan_mode: String,
    observed_asusd_custom: Option<bool>,
    observed_kernel_modes: Option<[u8; 2]>,
    cpu_fan_rpm: Option<u32>,
    gpu_fan_rpm: Option<u32>,
    cpu_boost: Option<bool>,
    package_power_watts: Option<f32>,
    cpu_avg_mhz: Option<u32>,
    cpu_max_mhz: Option<u32>,
    spl_watts: Option<i32>,
    sppt_watts: Option<i32>,
    fppt_watts: Option<i32>,
    surrounding_fan_ops: Vec<FanOperationRecord>,
}

/// Tracks a 60-second pre-incident buffer and records completed `> 90°C` thermal incidents.
#[derive(Debug, Default)]
pub struct ThermalIncidentTracker {
    ring: VecDeque<ThermalHistorySample>,
    active: Option<PendingIncident>,
    next_seq: u64,
}

impl ThermalIncidentTracker {
    pub fn ring_len(&self) -> usize {
        self.ring.len()
    }

    pub fn active_incident(&self) -> bool {
        self.active.is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_sample(
        &mut self,
        sample: ThermalHistorySample,
        top_processes: &[TopProcessCpu],
        battery_status: Option<&str>,
        requested_fan_mode: &str,
        observed_asusd_custom: Option<bool>,
        recent_fan_ops: &[FanOperationRecord],
    ) -> Option<ThermalIncident> {
        let now_ms = sample.timestamp_unix_ms;
        if let Some(ref mut pending) = self.active {
            if let Some(temp) = sample.cpu_temp_c {
                pending.peak_temp_c = pending.peak_temp_c.max(temp);
                if temp < INCIDENT_RECOVERY_TEMP_C {
                    let finished = self.active.take().unwrap();
                    let recovery =
                        Some((now_ms.saturating_sub(finished.started_unix_ms)) as f32 / 1000.0);
                    return Some(ThermalIncident {
                        incident_id: finished.incident_id,
                        started_unix_ms: finished.started_unix_ms,
                        ended_unix_ms: now_ms,
                        peak_temp_c: finished.peak_temp_c,
                        recovery_seconds_to_below_75c: recovery,
                        pre_incident_samples: finished.pre_incident_samples,
                        top_processes: finished.top_processes,
                        active_profile: finished.active_profile,
                        ac_online: finished.ac_online,
                        battery_status: finished.battery_status,
                        requested_fan_mode: finished.requested_fan_mode,
                        observed_asusd_custom: finished.observed_asusd_custom,
                        observed_kernel_modes: finished.observed_kernel_modes,
                        cpu_fan_rpm: finished.cpu_fan_rpm,
                        gpu_fan_rpm: finished.gpu_fan_rpm,
                        cpu_boost: finished.cpu_boost,
                        package_power_watts: finished.package_power_watts,
                        cpu_avg_mhz: finished.cpu_avg_mhz,
                        cpu_max_mhz: finished.cpu_max_mhz,
                        spl_watts: finished.spl_watts,
                        sppt_watts: finished.sppt_watts,
                        fppt_watts: finished.fppt_watts,
                        surrounding_fan_ops: finished.surrounding_fan_ops,
                    });
                }
            }
            self.push_ring(sample);
            return None;
        }

        if sample
            .cpu_temp_c
            .is_some_and(|t| t > INCIDENT_TRIGGER_TEMP_C)
        {
            self.next_seq += 1;
            let cutoff = now_ms.saturating_sub(PRE_INCIDENT_WINDOW_MS);
            let pre_samples: Vec<ThermalHistorySample> = self
                .ring
                .iter()
                .filter(|s| s.timestamp_unix_ms >= cutoff)
                .cloned()
                .collect();
            let op_cutoff = now_ms.saturating_sub(120_000);
            let surrounding_ops: Vec<FanOperationRecord> = recent_fan_ops
                .iter()
                .filter(|op| op.timestamp_unix_ms >= op_cutoff)
                .cloned()
                .collect();
            self.active = Some(PendingIncident {
                incident_id: format!("inc-{now_ms}-{}", self.next_seq),
                started_unix_ms: now_ms,
                peak_temp_c: sample.cpu_temp_c.unwrap_or(INCIDENT_TRIGGER_TEMP_C),
                pre_incident_samples: pre_samples,
                top_processes: top_processes.to_vec(),
                active_profile: sample.active_profile,
                ac_online: sample.ac_online,
                battery_status: battery_status.map(str::to_string),
                requested_fan_mode: requested_fan_mode.to_string(),
                observed_asusd_custom,
                observed_kernel_modes: sample.kernel_modes,
                cpu_fan_rpm: sample.cpu_fan_rpm,
                gpu_fan_rpm: sample.gpu_fan_rpm,
                cpu_boost: sample.cpu_boost,
                package_power_watts: sample.package_power_watts,
                cpu_avg_mhz: sample.cpu_avg_mhz,
                cpu_max_mhz: sample.cpu_max_mhz,
                spl_watts: sample.spl_watts,
                sppt_watts: sample.sppt_watts,
                fppt_watts: sample.fppt_watts,
                surrounding_fan_ops: surrounding_ops,
            });
        }
        self.push_ring(sample);
        None
    }

    fn push_ring(&mut self, sample: ThermalHistorySample) {
        let cutoff = sample
            .timestamp_unix_ms
            .saturating_sub(PRE_INCIDENT_WINDOW_MS);
        while self
            .ring
            .front()
            .is_some_and(|s| s.timestamp_unix_ms < cutoff)
        {
            self.ring.pop_front();
        }
        if self.ring.len() >= MAX_PRE_INCIDENT_SAMPLES {
            self.ring.pop_front();
        }
        self.ring.push_back(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::FanPresetKind;
    use tempfile::TempDir;

    fn sample_curve(enabled: bool, pwm0: u8) -> Vec<FanCurveProfile> {
        vec![
            FanCurveProfile {
                fan_name: "CPU".into(),
                pwm: [pwm0, 38, 52, 72, 115, 155, 224, 255],
                temp: [40, 50, 55, 60, 65, 70, 80, 88],
                enabled,
            },
            FanCurveProfile {
                fan_name: "GPU".into(),
                pwm: [pwm0, 38, 52, 72, 115, 155, 224, 255],
                temp: [40, 50, 55, 60, 65, 70, 80, 88],
                enabled,
            },
        ]
    }

    #[test]
    fn three_layer_fan_verification_distinguishes_all_six_states() {
        let factory = vec![
            FanCurveProfile {
                fan_name: "CPU".into(),
                pwm: [10, 22, 40, 65, 95, 135, 185, 240],
                temp: [40, 48, 56, 64, 72, 80, 88, 96],
                enabled: false,
            },
            FanCurveProfile {
                fan_name: "GPU".into(),
                pwm: [12, 24, 42, 68, 98, 138, 188, 244],
                temp: [42, 50, 58, 66, 74, 82, 90, 98],
                enabled: false,
            },
        ];
        assert_eq!(
            evaluate_fan_verification_state(
                true,
                false,
                false,
                Some(&factory),
                Some([2, 2]),
                false
            ),
            FanVerificationState::Applying
        );
        assert_eq!(
            evaluate_fan_verification_state(
                false,
                true,
                false,
                Some(&factory),
                Some([2, 2]),
                false
            ),
            FanVerificationState::RecoveryRequired
        );
        assert_eq!(
            evaluate_fan_verification_state(
                false,
                false,
                false,
                Some(&factory),
                Some([2, 2]),
                false
            ),
            FanVerificationState::Automatic
        );
        let preset = FanPresetKind::BalancedDev.curves(false);
        assert_eq!(
            evaluate_fan_verification_state(
                false,
                false,
                false,
                Some(&preset),
                Some([2, 2]),
                false
            ),
            FanVerificationState::CustomInactive
        );
        let active = FanPresetKind::BalancedDev.curves(true);
        assert_eq!(
            evaluate_fan_verification_state(
                false,
                false,
                false,
                Some(&active),
                Some([1, 1]),
                false
            ),
            FanVerificationState::CustomActive
        );
        // Saved custom enabled in asusd, but kernel still at [2, 2] -> Verification failed!
        assert_eq!(
            evaluate_fan_verification_state(
                false,
                false,
                false,
                Some(&active),
                Some([2, 2]),
                false
            ),
            FanVerificationState::VerificationFailed
        );
        // Mixed kernel modes [1, 2] -> Verification failed!
        assert_eq!(
            evaluate_fan_verification_state(
                false,
                false,
                false,
                Some(&active),
                Some([1, 2]),
                false
            ),
            FanVerificationState::VerificationFailed
        );
    }

    #[test]
    fn user_curve_backup_preserves_custom_curves_and_ignores_builtin_presets() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("user_curves.json");
        let mut store = UserCurveBackupStore::default();
        let custom = sample_curve(false, 18);
        assert!(store.preserve_if_user_defined(0, &custom));
        let preset = FanPresetKind::HeavyDev.curves(true);
        assert!(!store.preserve_if_user_defined(0, &preset));
        store.save(&path).unwrap();
        let loaded = UserCurveBackupStore::load(&path);
        assert_eq!(loaded.get(0), Some(custom.as_slice()));
    }

    #[test]
    fn a_firmware_reset_does_not_replace_the_users_backup() {
        let mine = sample_curve(true, 18);
        let factory = sample_curve(false, 10);
        let mut too_weak = sample_curve(true, 18);
        for curve in &mut too_weak {
            curve.pwm = [5, 22, 38, 45, 56, 63, 81, 94];
        }

        let mut store = UserCurveBackupStore::default();
        assert!(!store.preserve_if_user_defined(0, &too_weak));
        assert!(store.preserve_if_user_defined(0, &mine));
        assert!(!store.preserve_if_user_defined(0, &factory));
        assert!(!store.preserve_if_user_defined(0, &too_weak));
        assert_eq!(store.get(0), Some(mine.as_slice()));

        // A newer active curve still replaces it, and other profiles are separate.
        let newer = sample_curve(true, 24);
        assert!(store.preserve_if_user_defined(0, &newer));
        assert_eq!(store.get(0), Some(newer.as_slice()));
        assert!(store.preserve_if_user_defined(1, &factory));

        // An older version may have stored a curve that cannot be restored.
        store.profiles.insert(2, too_weak);
        assert!(store.preserve_if_user_defined(2, &factory));
    }

    #[test]
    fn cpu_usage_sampler_computes_delta_from_proc_stat() {
        let mut sampler = CpuUsageSampler::default();
        assert_eq!(
            sampler.sample_from_str("cpu  100 0 100 800 0 0 0 0 0 0\n"),
            None
        );
        let pct = sampler
            .sample_from_str("cpu  200 0 150 900 0 0 0 0 0 0\n")
            .unwrap();
        // dt = 250, di = 100 -> 150/250 = 60%
        assert!((pct - 60.0).abs() < 0.01);
    }

    #[test]
    fn thermal_incident_captures_60s_pre_history_and_recovery_duration() {
        let mut tracker = ThermalIncidentTracker::default();
        let base_sample = |ts: u64, temp: f32| ThermalHistorySample {
            timestamp_unix_ms: ts,
            cpu_temp_c: Some(temp),
            gpu_temp_c: Some(50.0),
            cpu_fan_rpm: Some(3200),
            gpu_fan_rpm: Some(3100),
            cpu_usage_pct: Some(65.0),
            cpu_avg_mhz: Some(3200),
            cpu_max_mhz: Some(4500),
            package_power_watts: None,
            battery_power_watts: Some(-18.0),
            ac_online: Some(false),
            active_profile: Some(0),
            fan_state: FanVerificationState::CustomActive,
            kernel_modes: Some([1, 1]),
            cpu_boost: Some(true),
            spl_watts: Some(45),
            sppt_watts: Some(54),
            fppt_watts: Some(65),
        };
        let procs = vec![TopProcessCpu {
            name: "vite".into(),
            cpu_percent: 82.0,
        }];
        for sec in 0..5 {
            assert!(tracker
                .record_sample(
                    base_sample(1_000 + sec * 1_000, 72.0 + sec as f32),
                    &procs,
                    Some("Discharging"),
                    "Custom active",
                    Some(true),
                    &[]
                )
                .is_none());
        }
        // Trigger >90C at t=6s
        assert!(tracker
            .record_sample(
                base_sample(6_000, 91.5),
                &procs,
                Some("Discharging"),
                "Custom active",
                Some(true),
                &[]
            )
            .is_none());
        assert!(tracker.active_incident());
        // Peak climbs to 93.0C at t=8s
        assert!(tracker
            .record_sample(
                base_sample(8_000, 93.0),
                &procs,
                Some("Discharging"),
                "Custom active",
                Some(true),
                &[]
            )
            .is_none());
        // Recovers below 75C at t=14s (8s recovery)
        let incident = tracker
            .record_sample(
                base_sample(14_000, 74.2),
                &procs,
                Some("Discharging"),
                "Custom active",
                Some(true),
                &[],
            )
            .expect("incident should finalize below 75C");
        assert!(!tracker.active_incident());
        assert!((incident.peak_temp_c - 93.0).abs() < 0.01);
        assert_eq!(incident.recovery_seconds_to_below_75c, Some(8.0));
        assert_eq!(incident.pre_incident_samples.len(), 5);
        assert_eq!(incident.top_processes[0].name, "vite");
    }

    #[test]
    fn jsonl_bounded_storage_trims_oldest_records() {
        let dir = TempDir::new().unwrap();
        let store = DiagnosticsStore::new(dir.path());
        for i in 0..10 {
            let rec = FanOperationRecord {
                op_id: format!("op-{i}"),
                timestamp_unix_ms: i,
                initiating_action: "test".into(),
                profile_before: Some(0),
                profile_after: Some(0),
                saved_curves: vec![],
                kernel_fan_modes: Some([1, 1]),
                ac_online: Some(true),
                battery_status: Some("Charging".into()),
                recovery_attempted: false,
                recovery_reason: None,
                error: None,
                verification_state: FanVerificationState::CustomActive,
            };
            append_jsonl_bounded(&store.fan_ops_path(), &rec, 5).unwrap();
        }
        let recent = store.recent_fan_ops(10);
        assert!(recent.len() <= 6);
        assert_eq!(recent.last().unwrap().op_id, "op-9");
    }

    /// Adds one synthetic amdgpu hwmon entry with the files the kernel shows for its kind.
    fn amdgpu_hwmon(root: &Path, entry: &str, apu: bool, runtime: Option<&str>, microwatts: &str) {
        let dir = root.join(entry);
        fs::create_dir_all(dir.join("device/power")).unwrap();
        fs::write(dir.join("name"), "amdgpu\n").unwrap();
        fs::write(dir.join("power1_input"), microwatts).unwrap();
        if let Some(status) = runtime {
            fs::write(dir.join("device/power/runtime_status"), status).unwrap();
        }
        if apu {
            fs::write(dir.join("in1_label"), "vddnb\n").unwrap();
        } else {
            fs::write(dir.join("fan1_input"), "0\n").unwrap();
            fs::write(dir.join("freq2_label"), "mclk\n").unwrap();
        }
    }

    fn apu_sampler(dir: &TempDir) -> PackagePowerSampler {
        PackagePowerSampler::at(dir.path(), dir.path().join("no-rapl"))
    }

    #[test]
    fn package_power_reads_the_apu_and_never_a_discrete_gpu() {
        let dir = TempDir::new().unwrap();
        assert_eq!(apu_sampler(&dir).sample(), None);

        amdgpu_hwmon(dir.path(), "hwmon1", false, Some("active\n"), "95000000\n");
        assert_eq!(apu_sampler(&dir).sample(), None);

        amdgpu_hwmon(dir.path(), "hwmon2", true, Some("active\n"), "8910000\n");
        assert_eq!(apu_sampler(&dir).sample(), Some(8.91));

        // The order the kernel numbers the devices in must not matter.
        amdgpu_hwmon(dir.path(), "hwmon3", false, Some("active\n"), "95000000\n");
        fs::remove_dir_all(dir.path().join("hwmon1")).unwrap();
        assert_eq!(apu_sampler(&dir).sample(), Some(8.91));
    }

    #[test]
    fn package_power_skips_devices_that_are_not_known_to_be_awake() {
        for status in [Some("suspended\n"), Some("resuming\n"), None] {
            let dir = TempDir::new().unwrap();
            amdgpu_hwmon(dir.path(), "hwmon1", true, status, "8910000\n");
            assert_eq!(apu_sampler(&dir).sample(), None, "{status:?}");
        }
        let dir = TempDir::new().unwrap();
        amdgpu_hwmon(dir.path(), "hwmon1", false, Some("suspended\n"), "0\n");
        amdgpu_hwmon(dir.path(), "hwmon2", true, Some("active\n"), "8910000\n");
        assert_eq!(apu_sampler(&dir).sample(), Some(8.91));
    }

    #[test]
    fn package_power_is_unavailable_when_ambiguous_or_unusable() {
        let dir = TempDir::new().unwrap();
        amdgpu_hwmon(dir.path(), "hwmon1", true, Some("active\n"), "8910000\n");
        amdgpu_hwmon(dir.path(), "hwmon2", true, Some("active\n"), "9000000\n");
        assert_eq!(apu_sampler(&dir).sample(), None);

        for raw in ["0\n", "garbage\n"] {
            let dir = TempDir::new().unwrap();
            amdgpu_hwmon(dir.path(), "hwmon1", true, Some("active\n"), raw);
            assert_eq!(apu_sampler(&dir).sample(), None);
        }
    }

    #[test]
    fn package_power_falls_back_to_rapl_without_an_apu_sensor() {
        let dir = TempDir::new().unwrap();
        amdgpu_hwmon(dir.path(), "hwmon1", false, Some("active\n"), "95000000\n");
        let rapl = dir.path().join("energy_uj");
        fs::write(&rapl, "1000000\n").unwrap();
        let mut sampler = PackagePowerSampler::at(dir.path(), &rapl);
        assert_eq!(sampler.sample(), None);
        std::thread::sleep(std::time::Duration::from_millis(150));
        fs::write(&rapl, "4000000\n").unwrap();
        let watts = sampler.sample().unwrap();
        assert!(watts > 0.0 && watts <= 20.0, "{watts}");
    }
}
