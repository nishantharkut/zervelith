use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zbus::blocking::{connection::Builder, Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::{Error, Result};

use crate::cooling_keeper::{same_points, CoolingSettings};
use crate::models::Profile;
use crate::power_limits::CpuPowerLimits;

const SERVICE: &str = "xyz.ljones.Asusd";
const PLATFORM_PATH: &str = "/xyz/ljones";
const PLATFORM: &str = "xyz.ljones.Platform";
const FAN_CURVES: &str = "xyz.ljones.FanCurves";
const AURA: &str = "xyz.ljones.Aura";
const ARMOURY: &str = "xyz.ljones.AsusArmoury";

/// How long one repair attempt waits for `asusd` and the kernel to settle.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);
const SETTLE_INTERVAL: Duration = Duration::from_millis(100);
/// Matching reads needed in a row. After a profile write, the profile watcher in `asusd` writes
/// the stored curves again a moment later, so a single match can still change.
const SETTLED_READS: u32 = 5;
const AUTOMATIC_ATTEMPTS: u32 = 3;

/// First `asusd` release that applies power limits again after a fan curve write.
const LIMIT_REAPPLY_VERSION: [u32; 3] = [6, 3, 8];
/// Attributes that `asusd` stores with CPU Power Tuning and applies again after a fan curve write.
const TUNING_ATTRIBUTES: [&str; 9] = [
    "ppt_pl1_spl",
    "ppt_pl2_sppt",
    "ppt_pl3_fppt",
    "ppt_fppt",
    "ppt_apu_sppt",
    "ppt_platform_sppt",
    "nv_dynamic_boost",
    "nv_temp_target",
    "nv_tgp",
];

/// One entry per `TUNING_ATTRIBUTES`; `None` marks an attribute this device does not have.
type StoredLimits = [Option<i32>; TUNING_ATTRIBUTES.len()];

type FanCurveRaw = (
    String,
    (u8, u8, u8, u8, u8, u8, u8, u8),
    (u8, u8, u8, u8, u8, u8, u8, u8),
    bool,
);
type AuraModeDataRaw = (u32, u32, (u8, u8, u8), (u8, u8, u8), String, String);

/// Snapshot of keyboard backlight and Aura RGB properties exposed by `asusd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardState {
    pub brightness: u32,
    pub brightness_levels: Vec<u32>,
    pub mode: u32,
    pub modes: Vec<u32>,
    pub static_color: Option<(u8, u8, u8)>,
}

/// Discovery state for `xyz.ljones.Aura` devices so multi-device ambiguity stays explicit and non-writable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuraStatus {
    Available(KeyboardState),
    AmbiguousMultiple { count: usize },
}

/// Snapshot of AC/battery profile automation settings on `xyz.ljones.Platform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformAutomationState {
    pub change_on_ac: bool,
    pub change_on_battery: bool,
    pub profile_on_ac: u32,
    pub profile_on_battery: u32,
    pub disable_nvidia_powerd_on_battery: bool,
    pub linked_epp: bool,
}

/// Interactive 8-point fan curve configuration for a single system fan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanCurveProfile {
    pub fan_name: String,
    pub pwm: [u8; 8],
    pub temp: [u8; 8],
    pub enabled: bool,
}

/// Named two-fan development presets. [`FanPresetKind::tested_boards`] says where they were tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FanPresetKind {
    BalancedDev,
    QuietBattery,
    HeavyDev,
}

impl FanPresetKind {
    pub const ALL: [Self; 3] = [Self::BalancedDev, Self::QuietBattery, Self::HeavyDev];

    /// Boards, by DMI `board_name`, that this preset has been tested on.
    /// See CONTRIBUTING.md before adding one.
    pub const fn tested_boards(self) -> &'static [&'static str] {
        match self {
            Self::BalancedDev | Self::QuietBattery | Self::HeavyDev => &[],
        }
    }

    pub const fn as_id(self) -> &'static str {
        match self {
            Self::BalancedDev => "balanced_dev",
            Self::QuietBattery => "quiet_battery",
            Self::HeavyDev => "heavy_dev",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "balanced_dev" => Some(Self::BalancedDev),
            "quiet_battery" => Some(Self::QuietBattery),
            "heavy_dev" => Some(Self::HeavyDev),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::BalancedDev => "Balanced Dev",
            Self::QuietBattery => "Quiet / Battery",
            Self::HeavyDev => "Heavy Dev",
        }
    }

    /// Returns validated CPU and GPU 8-point curves for this preset.
    pub fn curves(self, enabled: bool) -> [FanCurveProfile; 2] {
        let temp = [40, 50, 55, 60, 65, 70, 80, 88];
        let (cpu_pwm, gpu_pwm) = match self {
            Self::BalancedDev => (
                [26, 46, 64, 89, 122, 166, 230, 255],
                [26, 38, 56, 77, 107, 148, 230, 255],
            ),
            Self::QuietBattery => (
                [13, 26, 46, 71, 102, 140, 230, 255],
                [13, 26, 38, 64, 89, 122, 230, 255],
            ),
            Self::HeavyDev => (
                [38, 64, 89, 122, 158, 199, 242, 255],
                [31, 56, 77, 107, 140, 179, 242, 255],
            ),
        };
        [
            FanCurveProfile {
                fan_name: "CPU".into(),
                pwm: cpu_pwm,
                temp,
                enabled,
            },
            FanCurveProfile {
                fan_name: "GPU".into(),
                pwm: gpu_pwm,
                temp,
                enabled,
            },
        ]
    }
}

/// Identifies whether `curves` match one of the development presets.
pub fn match_named_fan_preset(curves: &[FanCurveProfile]) -> Option<FanPresetKind> {
    let cpu = curves.iter().find(|c| c.fan_name == "CPU")?;
    let gpu = curves.iter().find(|c| c.fan_name == "GPU")?;
    if curves.len() != 2 {
        return None;
    }
    for kind in FanPresetKind::ALL {
        let [exp_cpu, exp_gpu] = kind.curves(cpu.enabled);
        if cpu.temp == exp_cpu.temp
            && cpu.pwm == exp_cpu.pwm
            && gpu.temp == exp_gpu.temp
            && gpu.pwm == exp_gpu.pwm
        {
            return Some(kind);
        }
    }
    None
}

/// Named per-point overrides against a captured fan curve baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanCurveEdit {
    pub fan_name: String,
    /// Per-point `(temp_c, raw_pwm)` edits; `None` preserves the baseline byte verbatim.
    pub points: [(Option<u8>, Option<u8>); 8],
}

/// Result of applying or skipping a fan curve edit batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanCurvesApplyResult {
    pub written: bool,
    pub curves: Vec<FanCurveProfile>,
}

/// Verified fan curve write support status for the active profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FanLayoutSupport {
    Supported2Fan {
        active_custom: bool,
        reset_supported: bool,
    },
    ReadOnly {
        reason: String,
        /// The layout is known and only the fan states disagree, so cooling can be repaired.
        repairable: bool,
    },
}

/// Result of updating AC or battery profile automation, including partial state on failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationApplyReport {
    pub state: PlatformAutomationState,
    pub partial_detail: Option<String>,
}

/// Observed platform profile and power source context captured before a tuning action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TuningContext {
    pub profile: Option<u32>,
    pub ac_online: Option<bool>,
}

/// Result of writing a CPU PPT enable flag or wattage limit with post-write context check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PptWriteResult {
    pub value: i32,
    pub partial_detail: Option<String>,
}

/// Detailed active and shutdown-queued GPU mode state from `asusd` Armoury attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuModeState {
    pub active_mode: i32,
    pub queued_mode: Option<i32>,
    pub queued_dgpu_disable: Option<i32>,
    pub queued_gpu_mux_mode: Option<i32>,
    pub supported_modes: Vec<i32>,
    pub restart_required: bool,
}

pub struct AsusDbusClient {
    conn: Connection,
}

impl AsusDbusClient {
    pub fn new() -> Result<Self> {
        let conn = Builder::system()?
            .method_timeout(Duration::from_secs(2))
            .build()?;
        Ok(Self { conn })
    }

    /// Returns `true` when D-Bus reports `xyz.ljones.Asusd` or its target object is absent.
    pub fn is_service_unavailable(err: &Error) -> bool {
        match err {
            Error::InterfaceNotFound => true,
            Error::MethodError(name, _, _) => matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
                    | "org.freedesktop.DBus.Error.UnknownObject"
                    | "org.freedesktop.DBus.Error.UnknownInterface"
            ),
            Error::FDO(fdo) => matches!(
                fdo.as_ref(),
                zbus::fdo::Error::ServiceUnknown(_)
                    | zbus::fdo::Error::NameHasNoOwner(_)
                    | zbus::fdo::Error::UnknownObject(_)
                    | zbus::fdo::Error::UnknownInterface(_)
            ),
            _ => false,
        }
    }

    pub fn get_active_profile(&self) -> Result<Profile> {
        let raw = self.platform()?.get_property("PlatformProfile")?;
        Profile::from_u32(raw).ok_or_else(|| failure("Unrecognized platform profile"))
    }

    pub fn choices(&self) -> Result<Vec<u32>> {
        self.platform()?.get_property("PlatformProfileChoices")
    }

    pub fn set_profile(&self, target: u32) -> Result<()> {
        let target = self.resolve_profile_target(target)?;
        let platform = self.platform()?;
        platform.set_property("PlatformProfile", target)?;
        confirmed(platform.get_property("PlatformProfile")?, target)
    }

    /// Reads AC/battery platform profile automation settings from `xyz.ljones.Platform`.
    pub fn platform_automation_state(&self) -> Result<PlatformAutomationState> {
        let platform = self.platform()?;
        Ok(PlatformAutomationState {
            change_on_ac: read_platform_prop(&platform, "ChangePlatformProfileOnAc")?,
            change_on_battery: read_platform_prop(&platform, "ChangePlatformProfileOnBattery")?,
            profile_on_ac: read_platform_prop(&platform, "PlatformProfileOnAc")?,
            profile_on_battery: read_platform_prop(&platform, "PlatformProfileOnBattery")?,
            disable_nvidia_powerd_on_battery: read_platform_prop(
                &platform,
                "DisableNvidiaPowerdOnBattery",
            )?,
            linked_epp: read_platform_prop(&platform, "PlatformProfileLinkedEpp")?,
        })
    }

    /// Enables or disables automatic profile switching when AC power is connected.
    pub fn set_change_profile_on_ac(&self, enabled: bool) -> Result<()> {
        self.set_platform_bool("ChangePlatformProfileOnAc", enabled)
    }

    /// Enables or disables automatic profile switching when running on battery.
    pub fn set_change_profile_on_battery(&self, enabled: bool) -> Result<()> {
        self.set_platform_bool("ChangePlatformProfileOnBattery", enabled)
    }

    /// Sets the target platform profile applied on AC power (with `2 -> 3` fallback).
    pub fn set_profile_on_ac(&self, target: u32) -> Result<()> {
        self.set_platform_profile_property("PlatformProfileOnAc", target)
    }

    /// Sets the target platform profile applied on battery (with `2 -> 3` fallback).
    pub fn set_profile_on_battery(&self, target: u32) -> Result<()> {
        self.set_platform_profile_property("PlatformProfileOnBattery", target)
    }

    /// Applies AC profile automation (`PlatformProfileOnAc` + `ChangePlatformProfileOnAc`),
    /// reading back both properties and safely compensating only if the enable write fails.
    pub fn apply_ac_automation(&self, enabled: bool, target: u32) -> Result<AutomationApplyReport> {
        self.apply_power_source_automation(
            "AC",
            "PlatformProfileOnAc",
            "ChangePlatformProfileOnAc",
            enabled,
            target,
            |s| (s.change_on_ac, s.profile_on_ac),
        )
    }

    /// Applies battery profile automation (`PlatformProfileOnBattery` +
    /// `ChangePlatformProfileOnBattery`), reading back both properties and compensating when safe.
    pub fn apply_battery_automation(
        &self,
        enabled: bool,
        target: u32,
    ) -> Result<AutomationApplyReport> {
        self.apply_power_source_automation(
            "Battery",
            "PlatformProfileOnBattery",
            "ChangePlatformProfileOnBattery",
            enabled,
            target,
            |s| (s.change_on_battery, s.profile_on_battery),
        )
    }

    /// Enables or disables stopping `nvidia-powerd` while running on battery.
    pub fn set_disable_nvidia_powerd_on_battery(&self, enabled: bool) -> Result<()> {
        self.set_platform_bool("DisableNvidiaPowerdOnBattery", enabled)
    }

    /// Links or unlinks Intel/AMD EPP hints with platform profile changes.
    pub fn set_platform_profile_linked_epp(&self, enabled: bool) -> Result<()> {
        self.set_platform_bool("PlatformProfileLinkedEpp", enabled)
    }

    pub fn cycle_profile(&self) -> Result<Profile> {
        let platform = self.platform()?;
        let current: u32 = platform.get_property("PlatformProfile")?;
        let choices: Vec<u32> = platform.get_property("PlatformProfileChoices")?;
        let next = next_cycle_profile(current, &choices)?;
        if next != current {
            self.set_profile(next)?;
        }
        Profile::from_u32(next).ok_or_else(|| failure("Unrecognized platform profile"))
    }

    fn fan_curves_proxy(&self) -> Result<Proxy<'_>> {
        self.proxy(PLATFORM_PATH, FAN_CURVES)
    }

    fn fan_curves(&self, profile: u32) -> Result<Vec<FanCurveRaw>> {
        let curves: Vec<FanCurveRaw> =
            self.fan_curves_proxy()?
                .call("FanCurveData", &(profile,))
                .map_err(|err| map_missing_error("Fan curve control", err))?;
        if curves.is_empty() {
            return Err(failure("Fan curve data is unavailable"));
        }
        Ok(curves)
    }

    pub fn active_custom_fans(&self) -> Result<bool> {
        let profile = self.platform()?.get_property("PlatformProfile")?;
        Ok(self.fan_curves(profile)?.iter().any(|curve| curve.3))
    }

    /// Reads the 8-point fan curves for `profile` (`0..=3`).
    pub fn get_fan_curves(&self, profile: u32) -> Result<Vec<FanCurveProfile>> {
        if !matches!(profile, 0..=3) {
            return Err(failure("This platform profile is unavailable"));
        }
        Ok(self
            .fan_curves(profile)?
            .into_iter()
            .map(curve_from_raw)
            .collect())
    }

    pub fn set_responsive_fans(&self, profile: u32, enabled: bool) -> Result<()> {
        self.set_responsive_fans_with(profile, enabled, kernel_fan_modes)
    }

    /// Applies and enables a development fan preset with atomic staging and recovery.
    pub fn apply_named_fan_preset(
        &self,
        profile: u32,
        preset: FanPresetKind,
    ) -> Result<Vec<FanCurveProfile>> {
        self.apply_named_fan_preset_with(profile, preset, kernel_fan_modes)
    }

    fn apply_named_fan_preset_with(
        &self,
        profile: u32,
        preset: FanPresetKind,
        read_modes: impl Fn() -> Result<[u8; 2]>,
    ) -> Result<Vec<FanCurveProfile>> {
        let curves = preset.curves(true);
        self.set_custom_fan_curves_with(profile, &curves, read_modes)?;
        self.get_fan_curves(profile)
    }

    /// Reports whether the active profile has a verified 2-fan CPU/GPU layout and reset support.
    pub fn fan_layout_support(&self, profile: u32) -> FanLayoutSupport {
        self.fan_layout_support_with(profile, kernel_fan_modes)
    }

    /// Applies named fan curve edits validated against a captured `baseline` snapshot,
    /// keeping untouched points byte-for-byte and skipping no-op writes when already active.
    pub fn apply_fan_curve_edits(
        &self,
        profile: u32,
        baseline: &[FanCurveProfile],
        edits: &[FanCurveEdit],
        enable: bool,
    ) -> Result<FanCurvesApplyResult> {
        self.apply_fan_curve_edits_with(profile, baseline, edits, enable, kernel_fan_modes)
    }

    /// Applies custom fan curves with software readback and best-effort BIOS recovery.
    pub fn set_custom_fan_curves(&self, profile: u32, curves: &[FanCurveProfile]) -> Result<()> {
        self.set_custom_fan_curves_with(profile, curves, kernel_fan_modes)
    }

    /// Restores factory default fan curves for `profile` and disables custom fan control.
    pub fn reset_fan_curves_to_defaults(&self, profile: u32) -> Result<()> {
        self.reset_fan_curves_to_defaults_with(profile, kernel_fan_modes)
    }

    /// Reads the version `asusd` reports, if any.
    pub fn asusd_version(&self) -> Option<String> {
        self.platform().ok()?.get_property("Version").ok()
    }

    /// Changes curves that are already active while CPU Power Tuning stays on. Every write keeps
    /// the curve enabled, so the fans never leave the manual mode that power limits need.
    pub fn edit_fan_curves_keeping_limits(
        &self,
        profile: u32,
        baseline: &[FanCurveProfile],
        edits: &[FanCurveEdit],
    ) -> Result<FanCurvesApplyResult> {
        self.edit_fan_curves_keeping_limits_with(profile, baseline, edits, &kernel_fan_modes)
    }

    fn edit_fan_curves_keeping_limits_with(
        &self,
        profile: u32,
        baseline: &[FanCurveProfile],
        edits: &[FanCurveEdit],
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<FanCurvesApplyResult> {
        let (saved, merged, limits) = self
            .prepare_edit_keeping_limits(profile, baseline, edits, read_modes)
            .map_err(|err| failure(&format!("{err}; nothing was changed")))?;
        if merged == saved {
            return Ok(FanCurvesApplyResult {
                written: false,
                curves: saved,
            });
        }
        let error = match self.replace_active_curves(profile, &merged, &limits, read_modes) {
            Ok(curves) => {
                return Ok(FanCurvesApplyResult {
                    written: true,
                    curves,
                });
            }
            Err(error) => error,
        };
        match self.replace_active_curves(profile, &saved, &limits, read_modes) {
            Ok(_) => Err(failure(&format!(
                "{error}. The previous curves were restored and read back, and the stored power limits are unchanged"
            ))),
            Err(restore_error) => {
                let stored = self.describe_stored_curves(profile, &saved, &merged);
                Err(self.cooling_failure(
                    &format!(
                        "The new curves failed and restoring the previous ones could not be confirmed; {stored}"
                    ),
                    &failure(&format!("{error}; {restore_error}")),
                    profile,
                    false,
                    read_modes,
                ))
            }
        }
    }

    /// Checks everything an edit with power limits relies on, without writing. Returns the saved
    /// curves, the edited curves and the stored limits.
    fn prepare_edit_keeping_limits(
        &self,
        profile: u32,
        baseline: &[FanCurveProfile],
        edits: &[FanCurveEdit],
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<(Vec<FanCurveProfile>, Vec<FanCurveProfile>, StoredLimits)> {
        if !matches!(profile, 0..=3) {
            return Err(failure("This platform profile is unavailable"));
        }
        validate_fan_curves(baseline)?;
        validate_fan_edits(baseline, edits)?;
        check_limit_edit_version(self.asusd_version().as_deref())
            .map_err(|reason| failure(&reason))?;
        self.ensure_limited_curves_active(profile)?;
        ensure_kernel_custom(read_modes)?;
        let saved = self.get_fan_curves(profile)?;
        verify_baseline_matches_saved(baseline, &saved)?;
        let merged = merge_baseline_with_edits(&saved, edits);
        validate_fan_curves(&merged)?;
        validate_hot_fan_duty(&merged)?;
        Ok((saved, merged, self.stored_limits()?))
    }

    /// Writes each curve enabled, then checks both layers, the profile and the stored limits.
    fn replace_active_curves(
        &self,
        profile: u32,
        curves: &[FanCurveProfile],
        limits: &StoredLimits,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<Vec<FanCurveProfile>> {
        let proxy = self.fan_curves_proxy()?;
        for curve in curves {
            self.ensure_limited_curves_active(profile)?;
            proxy.call::<_, _, ()>("SetFanCurve", &(profile, raw_from_curve(curve, true)))?;
        }
        let actual = self.get_fan_curves(profile)?;
        if actual.len() != curves.len() || !curves.iter().all(|curve| actual.contains(curve)) {
            return Err(failure("asusd did not store the requested curves"));
        }
        ensure_kernel_custom(read_modes)?;
        if self.stored_limits()? != *limits {
            return Err(failure("A stored power limit changed"));
        }
        self.ensure_limited_curves_active(profile)?;
        Ok(actual)
    }

    fn ensure_limited_curves_active(&self, profile: u32) -> Result<()> {
        self.ensure_active_profile(profile)?;
        if !self.ppt_enabled()? {
            return Err(failure("CPU Power Tuning is off"));
        }
        if !verify_supported_two_fan_raw(&self.fan_curves(profile)?)? {
            return Err(failure("Custom fan curves are off in asusd"));
        }
        Ok(())
    }

    /// Reads the limits `asusd` stores with CPU Power Tuning.
    fn stored_limits(&self) -> Result<StoredLimits> {
        let mut limits = [None; TUNING_ATTRIBUTES.len()];
        for (limit, attribute) in limits.iter_mut().zip(TUNING_ATTRIBUTES) {
            *limit = match self.armoury(attribute)?.get_property::<i32>("CurrentValue") {
                Ok(value) => Some(value),
                Err(err) if is_missing_dbus_target(&err) => None,
                Err(err) => return Err(err),
            };
        }
        Ok(limits)
    }

    fn describe_stored_curves(
        &self,
        profile: u32,
        saved: &[FanCurveProfile],
        merged: &[FanCurveProfile],
    ) -> String {
        let Ok(actual) = self.get_fan_curves(profile) else {
            return "the stored curves are unknown".into();
        };
        let fans: Vec<String> = saved
            .iter()
            .zip(merged)
            .map(|(old, new)| {
                let matches = |wanted: &FanCurveProfile| {
                    actual.iter().any(|curve| {
                        curve.fan_name == wanted.fan_name
                            && curve.temp == wanted.temp
                            && curve.pwm == wanted.pwm
                    })
                };
                let which = if matches(old) {
                    "previous"
                } else if matches(new) {
                    "new"
                } else {
                    "unrecognized"
                };
                format!("the {which} {} curve", old.fan_name)
            })
            .collect();
        format!("asusd stores {}", fans.join(" and "))
    }

    /// Removes custom power limits and returns to automatic cooling. Returns whether there were
    /// limits to remove.
    pub fn return_to_automatic_without_limits(&self, profile: u32) -> Result<bool> {
        self.return_to_automatic_without_limits_with(profile, &kernel_fan_modes)
    }

    fn return_to_automatic_without_limits_with(
        &self,
        profile: u32,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<bool> {
        self.ensure_active_profile(profile)
            .map_err(|err| failure(&format!("{err}; nothing was changed")))?;
        if let FanLayoutSupport::ReadOnly {
            reason,
            repairable: false,
        } = self.fan_layout_support_with(profile, read_modes)
        {
            return Err(failure(&format!("{reason}; nothing was changed")));
        }
        self.return_to_automatic(profile, read_modes)
    }

    /// Turns custom cooling off in `asusd` and the kernel when the two disagree, then applies
    /// `restore` if given. Returns whether custom power limits had to be removed.
    pub fn repair_cooling(
        &self,
        profile: u32,
        restore: Option<&[FanCurveProfile]>,
    ) -> Result<bool> {
        self.repair_cooling_with(profile, restore, &kernel_fan_modes)
    }

    fn repair_cooling_with(
        &self,
        profile: u32,
        restore: Option<&[FanCurveProfile]>,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<bool> {
        self.ensure_active_profile(profile)
            .map_err(|err| failure(&format!("{err}; nothing was changed")))?;
        match self.fan_layout_support_with(profile, read_modes) {
            FanLayoutSupport::Supported2Fan { .. } => {
                return Err(failure(
                    "asusd and the kernel agree about cooling; nothing was changed",
                ));
            }
            FanLayoutSupport::ReadOnly {
                reason,
                repairable: false,
            } => return Err(failure(&format!("{reason}; nothing was changed"))),
            FanLayoutSupport::ReadOnly { .. } => {}
        }
        if let Some(curves) = restore {
            // Reject a bad saved curve here, before the power limit and the fans are touched.
            validate_fan_curves(curves)
                .and_then(|()| validate_hot_fan_duty(curves))
                .and_then(|()| {
                    let raw: Vec<_> = curves.iter().map(|c| raw_from_curve(c, false)).collect();
                    verify_supported_two_fan_raw(&raw).map(|_| ())
                })
                .map_err(|err| {
                    failure(&format!(
                        "The saved curve cannot be used: {err}; nothing was changed"
                    ))
                })?;
        }

        let limit_removed = self.return_to_automatic(profile, read_modes)?;
        if let Some(curves) = restore {
            self.set_custom_fan_curves_with(profile, curves, read_modes)
                .and_then(|()| {
                    if self.fans_settle(profile, true, read_modes)? {
                        Ok(())
                    } else {
                        Err(failure("the curve did not stay active"))
                    }
                })
                .map_err(|err| {
                    self.cooling_failure(
                        "Automatic cooling returned, but your curve could not be confirmed",
                        &err,
                        profile,
                        limit_removed,
                        read_modes,
                    )
                })?;
        }
        Ok(limit_removed)
    }

    /// Makes `wanted` active and confirms it: the fan curves first, then the power limits. Curves
    /// that are already active are left as they are, and the limits are always written again.
    pub fn apply_cooling(&self, wanted: &CoolingSettings) -> Result<Vec<FanCurveProfile>> {
        self.apply_cooling_with(wanted, &kernel_fan_modes)
    }

    fn apply_cooling_with(
        &self,
        wanted: &CoolingSettings,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<Vec<FanCurveProfile>> {
        let profile = wanted.profile;
        self.check_cooling_settings(wanted, read_modes)
            .map_err(|err| failure(&format!("{err}; nothing was changed")))?;
        (|| -> Result<()> {
            if !self.cooling_is_active(wanted, read_modes)? {
                let layers_agree = matches!(
                    self.fan_layout_support_with(profile, read_modes),
                    FanLayoutSupport::Supported2Fan { .. }
                );
                if self.ppt_enabled()? || !layers_agree {
                    self.return_to_automatic(profile, read_modes)?;
                }
                self.stage_and_enable_curves(profile, &wanted.curves, read_modes)?;
                if !self.fans_settle(profile, true, read_modes)? {
                    return Err(failure("the curve did not stay active"));
                }
            }
            if let Some(limits) = wanted.limits {
                self.write_cpu_limits(profile, limits, read_modes)?;
            }
            self.ensure_active_profile(profile)?;
            ensure_kernel_custom(read_modes)
        })()
        .map_err(|err| {
            self.cooling_failure(
                "The cooling settings could not be confirmed",
                &err,
                profile,
                false,
                read_modes,
            )
        })?;
        self.get_fan_curves(profile)
    }

    /// Whether the wanted curves are on in `asusd` and the kernel. Unwanted power limits count as
    /// a difference, because removing them takes the fans out of custom mode.
    fn cooling_is_active(
        &self,
        wanted: &CoolingSettings,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<bool> {
        let curves = self.get_fan_curves(wanted.profile)?;
        Ok(same_points(&wanted.curves, &curves)
            && curves.iter().all(|curve| curve.enabled)
            && read_modes()? == [1, 1]
            && (wanted.limits.is_some() || !self.ppt_enabled()?))
    }

    /// Checks everything that can be checked without writing.
    fn check_cooling_settings(
        &self,
        wanted: &CoolingSettings,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<()> {
        validate_fan_curves(&wanted.curves)?;
        if wanted.firmware_curve {
            check_firmware_curves(&wanted.curves)?;
        } else {
            validate_hot_fan_duty(&wanted.curves)?;
        }
        let raw: Vec<_> = wanted
            .curves
            .iter()
            .map(|curve| raw_from_curve(curve, false))
            .collect();
        verify_supported_two_fan_raw(&raw)?;
        self.ensure_active_profile(wanted.profile)?;
        if let FanLayoutSupport::ReadOnly {
            reason,
            repairable: false,
        } = self.fan_layout_support_with(wanted.profile, read_modes)
        {
            return Err(failure(&reason));
        }
        let Some(limits) = wanted.limits else {
            return Ok(());
        };
        let boosts = [limits.sppt, limits.fppt];
        if boosts.into_iter().flatten().any(|watts| watts < limits.spl)
            || matches!(boosts, [Some(sppt), Some(fppt)] if fppt < sppt)
        {
            return Err(failure(
                "A boost limit is below the sustained CPU power limit",
            ));
        }
        for (attribute, watts) in cpu_limit_writes(limits) {
            let (min, max, step) = self.tuning_spec(attribute)?;
            if !(min..=max).contains(&watts) || (watts - min) % step != 0 {
                return Err(failure(&format!(
                    "{watts} W is outside the range the firmware allows now ({min} to {max} W)"
                )));
            }
        }
        Ok(())
    }

    /// Turns CPU Power Tuning on if needed and writes every limit, in an order that never puts
    /// the sustained limit above a boost limit.
    fn write_cpu_limits(
        &self,
        profile: u32,
        limits: CpuPowerLimits,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<()> {
        if !self.ppt_enabled()? {
            self.ensure_active_profile(profile)?;
            ensure_kernel_custom(read_modes)?;
            let platform = self.platform()?;
            platform.set_property("EnablePptGroup", true)?;
            confirmed(platform.get_property("EnablePptGroup")?, true)?;
        }
        let mut writes = cpu_limit_writes(limits);
        if limits.spl > self.get_spl_limit()? {
            writes.reverse();
        }
        for (attribute, watts) in writes {
            self.ensure_active_profile(profile)?;
            self.verify_ppt_and_fans(read_modes)?;
            self.set_bounded_armoury(attribute, watts)?;
        }
        self.verify_ppt_and_fans(read_modes)
    }

    /// Resets `profile` to the laptop's own fan curve and turns that curve on as a custom one.
    /// `asusd` needs a custom curve before it allows power limits, and this one stays quiet.
    pub fn use_firmware_curve(&self, profile: u32) -> Result<Vec<FanCurveProfile>> {
        self.use_firmware_curve_with(profile, &kernel_fan_modes)
    }

    fn use_firmware_curve_with(
        &self,
        profile: u32,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<Vec<FanCurveProfile>> {
        self.reset_fan_curves_to_defaults_with(profile, read_modes)?;
        let curves = self.get_fan_curves(profile)?;
        validate_fan_curves(&curves)?;
        check_firmware_curves(&curves)?;
        self.stage_and_enable_curves(profile, &curves, read_modes)?;
        self.get_fan_curves(profile)
    }

    /// Turns CPU Power Tuning off if it is on, disables custom curves, and waits for both
    /// layers to report automatic cooling. Callers must check the fan layout first.
    fn return_to_automatic(
        &self,
        profile: u32,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<bool> {
        let platform = self.platform()?;
        let proxy = self.fan_curves_proxy()?;
        let limit_was_on = self.ppt_enabled()?;
        let mut limit_removed = false;
        let result = (|| -> Result<()> {
            if limit_was_on {
                // Power limits need manual fan mode, so the limit has to go before the curves.
                self.ensure_active_profile(profile)?;
                platform.set_property("EnablePptGroup", false)?;
                limit_removed = true;
                self.ensure_active_profile(profile)?;
                if self.ppt_enabled()? {
                    limit_removed = false;
                    return Err(failure("CPU Power Tuning did not turn off"));
                }
            }
            for _ in 0..AUTOMATIC_ATTEMPTS {
                self.ensure_active_profile(profile)?;
                if self.ppt_enabled()? {
                    return Err(failure("CPU Power Tuning turned on again"));
                }
                proxy.call::<_, _, ()>("SetFanCurvesEnabled", &(profile, false))?;
                if self.fans_settle(profile, false, read_modes)? {
                    return Ok(());
                }
            }
            Err(failure(
                "asusd and the kernel did not both report automatic cooling in time",
            ))
        })();
        result.map(|()| limit_removed).map_err(|err| {
            // A write that failed or timed out may still have turned the limits off.
            let limit_removed = limit_removed
                || (limit_was_on
                    && self.ensure_active_profile(profile).is_ok()
                    && self.ppt_enabled().is_ok_and(|enabled| !enabled));
            self.cooling_failure(
                "Automatic cooling could not be confirmed",
                &err,
                profile,
                limit_removed,
                read_modes,
            )
        })
    }

    /// Waits until both layers report the wanted cooling mode with no power limit, several reads
    /// in a row. Fails at once if the profile changes.
    fn fans_settle(
        &self,
        profile: u32,
        custom: bool,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Result<bool> {
        let expected = if custom { [1, 1] } else { [2, 2] };
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        let mut matches = 0;
        loop {
            self.ensure_active_profile(profile)?;
            let settled = self
                .fan_curves(profile)
                .is_ok_and(|curves| curves.iter().all(|curve| curve.3 == custom))
                && read_modes().is_ok_and(|modes| modes == expected)
                && self.ppt_enabled().is_ok_and(|enabled| !enabled);
            matches = if settled { matches + 1 } else { 0 };
            if matches == SETTLED_READS {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(SETTLE_INTERVAL);
        }
    }

    fn ensure_active_profile(&self, profile: u32) -> Result<()> {
        let active: u32 = self.platform()?.get_property("PlatformProfile")?;
        if active == profile {
            Ok(())
        } else {
            Err(failure(&format!(
                "The operating mode changed to {}",
                profile_label(active)
            )))
        }
    }

    /// Adds what can still be read about cooling and the power limit to a failure.
    fn cooling_failure(
        &self,
        summary: &str,
        err: &Error,
        profile: u32,
        limit_removed: bool,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Error {
        let limit_note = if limit_removed {
            " The custom power limits were removed."
        } else {
            ""
        };
        failure(&format!(
            "{summary} ({err}). Last readings: {}.{limit_note}",
            self.observed_cooling(profile, read_modes)
        ))
    }

    fn observed_cooling(&self, profile: u32, read_modes: &impl Fn() -> Result<[u8; 2]>) -> String {
        let active = match self
            .platform()
            .and_then(|p| p.get_property::<u32>("PlatformProfile"))
        {
            Ok(active) => format!("operating mode {}", profile_label(active)),
            Err(_) => "operating mode unknown".into(),
        };
        let daemon = match self.fan_curves(profile) {
            Ok(curves) => format!(
                "asusd has custom curves on for {} of {} fans in {}",
                curves.iter().filter(|curve| curve.3).count(),
                curves.len(),
                profile_label(profile)
            ),
            Err(_) => "asusd curve state unknown".into(),
        };
        let kernel = match read_modes() {
            Ok(modes) => {
                let meaning = match modes {
                    [1, 1] => "custom",
                    [2, 2] => "automatic",
                    _ => "mixed",
                };
                format!("kernel fan modes {modes:?} ({meaning})")
            }
            Err(_) => "kernel fan modes unknown".into(),
        };
        let limit = match self.ppt_enabled() {
            Ok(true) => "CPU Power Tuning on",
            Ok(false) => "CPU Power Tuning off",
            Err(_) => "CPU Power Tuning state unknown",
        };
        format!("{active}, {daemon}, {kernel}, {limit}")
    }

    fn fan_layout_support_with(
        &self,
        profile: u32,
        read_modes: impl Fn() -> Result<[u8; 2]>,
    ) -> FanLayoutSupport {
        let read_only =
            |reason: String, repairable| FanLayoutSupport::ReadOnly { reason, repairable };
        if !matches!(profile, 0..=3) {
            return read_only(
                "Platform profile does not expose customizable fan curves".into(),
                false,
            );
        }
        let Ok(saved) = self.fan_curves(profile) else {
            return read_only(
                "Custom fan curves are unavailable on this device".into(),
                false,
            );
        };
        let all_enabled = match verify_supported_two_fan_raw(&saved) {
            Ok(all_enabled) => Some(all_enabled),
            // The pair is known, so the only fault left is one enabled fan.
            Err(_) if is_supported_two_fan_pair(&saved) => None,
            Err(err) => {
                return read_only(
                    format!(
                        "Custom fan control is read-only: {err}. Cooling repair needs exactly one CPU and one GPU fan"
                    ),
                    false,
                );
            }
        };
        let modes = match read_modes() {
            Ok(modes) => modes,
            Err(err) => {
                return read_only(
                    format!(
                        "Custom fan control is read-only: the kernel fan mode is unavailable, so cooling cannot be checked or repaired ({err})"
                    ),
                    false,
                );
            }
        };
        let Some(all_enabled) = all_enabled else {
            return read_only(
                "Custom fan control is read-only: asusd has a custom curve on for only one fan"
                    .into(),
                true,
            );
        };
        let expected = if all_enabled { [1, 1] } else { [2, 2] };
        if modes != expected {
            return read_only(
                "Custom fan control is read-only: kernel fan mode disagrees with asusd".into(),
                true,
            );
        }
        FanLayoutSupport::Supported2Fan {
            active_custom: all_enabled,
            reset_supported: self.supports_fan_reset_method(),
        }
    }

    /// Returns whether `xyz.ljones.Platform.OneShotFullCharge` is exposed by the daemon.
    pub fn supports_one_shot_charge(&self) -> bool {
        self.supports_platform_method("OneShotFullCharge")
    }

    fn supports_fan_reset_method(&self) -> bool {
        self.supports_platform_method("SetCurvesToDefaults")
    }

    fn supports_platform_method(&self, method: &str) -> bool {
        let Ok(proxy) = self.proxy(PLATFORM_PATH, "org.freedesktop.DBus.Introspectable") else {
            return false;
        };
        proxy
            .call::<_, _, String>("Introspect", &())
            .is_ok_and(|xml| xml.contains(method))
    }

    fn apply_fan_curve_edits_with(
        &self,
        profile: u32,
        baseline: &[FanCurveProfile],
        edits: &[FanCurveEdit],
        enable: bool,
        read_modes: impl Fn() -> Result<[u8; 2]>,
    ) -> Result<FanCurvesApplyResult> {
        if !matches!(profile, 0..=3) {
            return Err(failure("This platform profile is unavailable"));
        }
        validate_fan_curves(baseline)?;
        validate_fan_edits(baseline, edits)?;
        self.ensure_fan_write_context(profile)?;

        let saved_raw = self.fan_curves(profile)?;
        let saved_profiles: Vec<FanCurveProfile> =
            saved_raw.iter().cloned().map(curve_from_raw).collect();
        verify_unique_curve_profiles(&saved_profiles)?;
        verify_baseline_matches_saved(baseline, &saved_profiles)?;

        let all_enabled = verify_supported_two_fan_raw(&saved_raw)?;
        let expected_modes = if all_enabled { [1, 1] } else { [2, 2] };
        confirmed(read_modes()?, expected_modes)?;

        let merged = merge_baseline_with_edits(&saved_profiles, edits);
        validate_fan_curves(&merged)?;

        let has_effective_edit = merged
            .iter()
            .zip(saved_profiles.iter())
            .any(|(next, prev)| next.temp != prev.temp || next.pwm != prev.pwm);
        let already_matches_enable = saved_profiles.iter().all(|curve| curve.enabled == enable);
        if !has_effective_edit && already_matches_enable {
            return Ok(FanCurvesApplyResult {
                written: false,
                curves: saved_profiles,
            });
        }

        if enable {
            validate_hot_fan_duty(&merged)?;
        }

        if !enable && !has_effective_edit {
            self.set_responsive_fans_with(profile, false, read_modes)?;
            let updated = self.get_fan_curves(profile)?;
            return Ok(FanCurvesApplyResult {
                written: true,
                curves: updated,
            });
        }

        let staged: Vec<FanCurveRaw> = merged
            .iter()
            .map(|curve| raw_from_curve(curve, false))
            .collect();
        self.apply_fan_curves_with_recovery(profile, &staged, &saved_raw, &read_modes, enable)?;
        let updated = self.get_fan_curves(profile)?;
        Ok(FanCurvesApplyResult {
            written: true,
            curves: updated,
        })
    }

    fn set_responsive_fans_with(
        &self,
        profile: u32,
        enabled: bool,
        read_modes: impl Fn() -> Result<[u8; 2]>,
    ) -> Result<()> {
        if !matches!(profile, 0..=3) {
            return Err(failure("This platform profile is unavailable"));
        }
        self.ensure_fan_write_context(profile)?;
        let saved = self.fan_curves(profile)?;
        verify_unique_raw_names(&saved)?;
        let proxy = self.fan_curves_proxy()?;
        if !enabled {
            proxy.call::<_, _, ()>("SetFanCurvesEnabled", &(profile, false))?;
            let after = self.fan_curves(profile)?;
            verify_unique_raw_names(&after)?;
            confirmed(after.iter().all(|curve| !curve.3), true)?;
            confirmed(self.platform()?.get_property("PlatformProfile")?, profile)?;
            if is_supported_two_fan_pair(&saved) {
                confirmed(read_modes()?, [2, 2])?;
            }
            return Ok(());
        }
        let all_enabled = verify_supported_two_fan_raw(&saved)?;
        if all_enabled {
            return Err(failure(
                "Switch to automatic cooling before replacing a custom curve",
            ));
        }
        confirmed(read_modes()?, [2, 2])?;
        let preset: Vec<_> = saved.iter().map(responsive_curve).collect::<Result<_>>()?;
        self.apply_fan_curves_with_recovery(profile, &preset, &saved, &read_modes, true)
    }

    fn set_custom_fan_curves_with(
        &self,
        profile: u32,
        curves: &[FanCurveProfile],
        read_modes: impl Fn() -> Result<[u8; 2]>,
    ) -> Result<()> {
        if !matches!(profile, 0..=3) {
            return Err(failure("This platform profile is unavailable"));
        }
        validate_fan_curves(curves)?;
        validate_hot_fan_duty(curves)?;
        self.stage_and_enable_curves(profile, curves, read_modes)
    }

    /// Callers must have validated `curves`.
    fn stage_and_enable_curves(
        &self,
        profile: u32,
        curves: &[FanCurveProfile],
        read_modes: impl Fn() -> Result<[u8; 2]>,
    ) -> Result<()> {
        self.ensure_fan_write_context(profile)?;
        let saved = self.fan_curves(profile)?;
        let all_enabled = verify_supported_two_fan_raw(&saved)?;
        if curves.len() != saved.len()
            || !saved
                .iter()
                .all(|s| curves.iter().any(|c| c.fan_name == s.0))
        {
            return Err(failure(
                "Custom fan curves must include every fan for this profile",
            ));
        }
        let current_modes = read_modes()?;
        if all_enabled {
            confirmed(current_modes, [1, 1])?;
        } else {
            confirmed(current_modes, [2, 2])?;
        }
        // Stage curves disabled so neither fan activates partially before every fan is written.
        let staged: Vec<FanCurveRaw> = curves
            .iter()
            .map(|curve| raw_from_curve(curve, false))
            .collect();
        self.apply_fan_curves_with_recovery(profile, &staged, &saved, &read_modes, true)
    }

    fn reset_fan_curves_to_defaults_with(
        &self,
        profile: u32,
        read_modes: impl Fn() -> Result<[u8; 2]>,
    ) -> Result<()> {
        if !matches!(profile, 0..=3) {
            return Err(failure("This platform profile is unavailable"));
        }
        self.ensure_fan_write_context(profile)?;
        let saved = self.fan_curves(profile)?;
        let all_enabled = verify_supported_two_fan_raw(&saved)?;
        let expected_modes = if all_enabled { [1, 1] } else { [2, 2] };
        confirmed(read_modes()?, expected_modes)?;

        let proxy = self.fan_curves_proxy()?;
        if let Err(err) = proxy
            .call::<_, _, ()>("SetCurvesToDefaults", &(profile,))
            .map_err(|err| map_missing_error("Fan curve control", err))
        {
            return Err(self.describe_cooling_state_after_reset_error(profile, err, &read_modes));
        }
        self.ensure_fan_write_context(profile).map_err(|_| {
            failure("Fan reset changed the profile or CPU tuning; cooling state is unknown")
        })?;
        if let Err(err) = proxy
            .call::<_, _, ()>("SetFanCurvesEnabled", &(profile, false))
            .map_err(|err| map_missing_error("Fan curve control", err))
        {
            return Err(self.describe_cooling_state_after_reset_error(profile, err, &read_modes));
        }
        let after = self.fan_curves(profile)?;
        verify_unique_raw_names(&after)?;
        if !is_supported_two_fan_pair(&after) {
            return Err(failure(
                "Fan reset returned an unverified fan layout; cooling state is unknown",
            ));
        }
        confirmed(after.iter().all(|curve| !curve.3), true)?;
        self.ensure_fan_write_context(profile).map_err(|_| {
            failure("Fan reset changed the profile or CPU tuning; cooling state is unknown")
        })?;
        confirmed(read_modes()?, [2, 2])?;
        Ok(())
    }

    fn describe_cooling_state_after_reset_error(
        &self,
        requested_profile: u32,
        err: Error,
        read_modes: &impl Fn() -> Result<[u8; 2]>,
    ) -> Error {
        let active_profile = self
            .platform()
            .and_then(|p| p.get_property::<u32>("PlatformProfile"))
            .ok();
        let curves_custom = self
            .fan_curves(requested_profile)
            .ok()
            .map(|c| c.iter().any(|item| item.3));
        let hwmon_modes = read_modes().ok();
        let profile_note = match active_profile {
            Some(p) if p != requested_profile => format!("active profile shifted to {p}"),
            Some(p) => format!("active profile {p}"),
            None => "active profile unknown".into(),
        };
        let curve_note = match curves_custom {
            Some(true) => "daemon custom enabled",
            Some(false) => "daemon custom disabled",
            None => "daemon curve state unknown",
        };
        let hwmon_note = match hwmon_modes {
            Some([2, 2]) => "kernel mode [2, 2] (BIOS auto)",
            Some([1, 1]) => "kernel mode [1, 1] (custom)",
            Some(other) => {
                return failure(&format!(
                    "{err}; cooling state is unknown ({profile_note}, {curve_note}, kernel mode {other:?})"
                ));
            }
            None => "kernel mode unknown",
        };
        failure(&format!(
            "{err}; observed cooling state: {profile_note}, {curve_note}, {hwmon_note}"
        ))
    }

    fn apply_fan_curves_with_recovery(
        &self,
        profile: u32,
        staged: &[FanCurveRaw],
        saved: &[FanCurveRaw],
        read_modes: &impl Fn() -> Result<[u8; 2]>,
        enable_after_stage: bool,
    ) -> Result<()> {
        let platform = self.platform()?;
        let proxy = self.fan_curves_proxy()?;
        self.ensure_fan_write_context(profile)?;
        if saved.iter().any(|curve| curve.3) {
            proxy
                .call::<_, _, ()>("SetFanCurvesEnabled", &(profile, false))
                .map_err(|_| {
                    failure("Could not confirm automatic cooling before staging; cooling state is unknown")
                })?;
        }
        self.ensure_fan_write_context(profile)?;
        if self.fan_curves(profile)?.iter().any(|curve| curve.3) || read_modes()? != [2, 2] {
            return Err(failure(
                "Automatic cooling could not be confirmed before staging; cooling state is unknown",
            ));
        }
        let applied = (|| -> Result<()> {
            for curve in staged {
                self.ensure_fan_write_context(profile)?;
                proxy.call::<_, _, ()>("SetFanCurve", &(profile, curve))?;
            }
            let actual = self.fan_curves(profile)?;
            verify_unique_raw_names(&actual)?;
            confirmed(
                actual.len() == staged.len()
                    && staged
                        .iter()
                        .all(|requested| actual.iter().any(|curve| curve == requested)),
                true,
            )?;
            self.ensure_fan_write_context(profile)?;
            if enable_after_stage {
                proxy.call::<_, _, ()>("SetFanCurvesEnabled", &(profile, true))?;
                let actual = self.fan_curves(profile)?;
                verify_unique_raw_names(&actual)?;
                confirmed(
                    actual.len() == staged.len()
                        && staged.iter().all(|requested| {
                            actual.iter().any(|c| {
                                c.0 == requested.0
                                    && c.1 == requested.1
                                    && c.2 == requested.2
                                    && c.3
                            })
                        }),
                    true,
                )?;
                confirmed(platform.get_property("PlatformProfile")?, profile)?;
                confirmed(read_modes()?, [1, 1])
            } else {
                confirmed(read_modes()?, [2, 2])
            }
        })();
        if let Err(error) = applied {
            return self.recover_fan_curves(profile, &proxy, saved, read_modes, error);
        }
        Ok(())
    }

    fn recover_fan_curves(
        &self,
        profile: u32,
        proxy: &Proxy<'_>,
        saved: &[FanCurveRaw],
        read_modes: &impl Fn() -> Result<[u8; 2]>,
        error: Error,
    ) -> Result<()> {
        if self.ensure_fan_write_context(profile).is_err() {
            return Err(failure(
                "Fan update failed after the profile or CPU tuning changed; cooling state is unknown",
            ));
        }
        if proxy
            .call::<_, _, ()>("SetFanCurvesEnabled", &(profile, false))
            .is_err()
        {
            return Err(failure(
                "Fan update failed and automatic cooling could not be confirmed",
            ));
        }
        for curve in saved {
            if self.ensure_fan_write_context(profile).is_err() {
                return Err(failure(
                    "Fan recovery stopped after the profile or CPU tuning changed; cooling state is unknown",
                ));
            }
            let restored: FanCurveRaw = (curve.0.clone(), curve.1, curve.2, false);
            if proxy
                .call::<_, _, ()>("SetFanCurve", &(profile, &restored))
                .is_err()
            {
                return Err(failure(
                    "Automatic cooling was requested but the previous curve could not be restored",
                ));
            }
        }
        let recovery_verified = (|| -> Result<()> {
            self.ensure_fan_write_context(profile)?;
            let actual = self.fan_curves(profile)?;
            verify_unique_raw_names(&actual)?;
            let restored = actual.len() == saved.len()
                && saved.iter().all(|expected| {
                    actual.iter().any(|curve| {
                        curve.0 == expected.0
                            && curve.1 == expected.1
                            && curve.2 == expected.2
                            && !curve.3
                    })
                });
            confirmed(restored, true)?;
            confirmed(read_modes()?, [2, 2])?;
            self.ensure_fan_write_context(profile)
        })();
        if recovery_verified.is_err() {
            return Err(failure(
                "Fan update failed and automatic cooling could not be verified; cooling state is unknown",
            ));
        }
        Err(error)
    }

    fn ensure_fan_write_context(&self, profile: u32) -> Result<()> {
        confirmed(self.platform()?.get_property("PlatformProfile")?, profile)?;
        if self.ppt_enabled()? {
            return Err(failure(
                "Restore default CPU limits before changing fan control",
            ));
        }
        Ok(())
    }

    pub fn graphics_summary(&self) -> Result<&'static str> {
        let state = self.gpu_mode_state()?;
        if state.restart_required {
            return Ok("Change queued by asusd for shutdown");
        }
        Ok(gpu_mode_name(state.active_mode))
    }

    /// Reads `CurrentValue`, each `QueuedGpuValue`, and `PossibleValues` across GPU Armoury attributes.
    pub fn gpu_mode_state(&self) -> Result<GpuModeState> {
        let dgpu = self.armoury_optional("dgpu_disable")?;
        let mux = self.armoury_optional("gpu_mux_mode")?;
        if dgpu.is_none() && mux.is_none() {
            return Err(failure("GPU mode switching is unavailable on this device"));
        }

        let dgpu_cur = match &dgpu {
            Some(p) => Some(p.get_property::<i32>("CurrentValue")?),
            None => None,
        };
        let mux_cur = match &mux {
            Some(p) => Some(p.get_property::<i32>("CurrentValue")?),
            None => None,
        };
        let effective_dgpu_cur = dgpu_cur.unwrap_or(0);
        let effective_mux_cur = mux_cur.unwrap_or(1);
        let active_mode = decode_gpu_mode(effective_dgpu_cur, effective_mux_cur)?;

        let queued_dgpu_disable = match &dgpu {
            Some(p) => {
                let q: i32 = p.get_property("QueuedGpuValue")?;
                (q >= 0).then_some(q)
            }
            None => None,
        };
        let queued_gpu_mux_mode = match &mux {
            Some(p) => {
                let q: i32 = p.get_property("QueuedGpuValue")?;
                (q >= 0).then_some(q)
            }
            None => None,
        };
        let restart_required = queued_dgpu_disable.is_some() || queued_gpu_mux_mode.is_some();
        let queued_mode = if restart_required {
            decode_gpu_mode(
                queued_dgpu_disable.unwrap_or(effective_dgpu_cur),
                queued_gpu_mux_mode.unwrap_or(effective_mux_cur),
            )
            .ok()
        } else {
            None
        };

        let dgpu_possible = match &dgpu {
            Some(p) => read_optional_armoury_possible(p)?,
            None => Vec::new(),
        };
        let mux_possible = match &mux {
            Some(p) => read_optional_armoury_possible(p)?,
            None => Vec::new(),
        };

        let mut supported_modes = Vec::new();
        if dgpu.is_some()
            && dgpu_possible.contains(&1)
            && (mux.is_none() || effective_mux_cur == 1 || mux_possible.contains(&1))
        {
            supported_modes.push(0);
        }
        if (dgpu.is_none() || dgpu_possible.contains(&0))
            && (mux.is_none() || mux_possible.contains(&1))
        {
            supported_modes.push(1);
        }
        if mux.is_some()
            && mux_possible.contains(&0)
            && (dgpu.is_none() || effective_dgpu_cur == 0 || dgpu_possible.contains(&0))
        {
            supported_modes.push(2);
        }

        Ok(GpuModeState {
            active_mode,
            queued_mode,
            queued_dgpu_disable,
            queued_gpu_mux_mode,
            supported_modes,
            restart_required,
        })
    }

    pub fn gpu_state(&self) -> Result<(i32, bool)> {
        let state = self.gpu_mode_state()?;
        Ok((state.active_mode, state.restart_required))
    }

    pub fn queue_gpu_mode(&self, target: i32) -> Result<()> {
        let state = self.gpu_mode_state()?;
        if state.restart_required {
            return Err(failure(
                "Cancel or apply the already queued GPU change first",
            ));
        }
        let (attribute, value) = gpu_transition(state.active_mode, target)?;
        if target == 0 {
            let outputs = crate::graphics::NvidiaRuntime::read().and_then(|gpu| gpu.outputs);
            if !outputs.is_some_and(|outputs| outputs.is_empty()) {
                return Err(failure(
                    "Disconnect displays routed through NVIDIA before queuing Eco",
                ));
            }
        }
        let proxy = self.armoury(attribute)?;
        let possible = read_optional_armoury_possible(&proxy)?;
        if !possible.contains(&value) {
            return Err(failure(
                "The firmware does not support the requested GPU mode",
            ));
        }
        proxy.set_property("CurrentValue", value)?;
        confirmed(proxy.get_property("QueuedGpuValue")?, value)
    }

    pub fn cancel_gpu_change(&self) -> Result<()> {
        let mut saw_attr = false;
        for attribute in ["dgpu_disable", "gpu_mux_mode"] {
            let Some(proxy) = self.armoury_optional(attribute)? else {
                continue;
            };
            saw_attr = true;
            if proxy.get_property::<i32>("QueuedGpuValue")? >= 0 {
                let value: i32 = proxy.get_property("CurrentValue")?;
                proxy.set_property("CurrentValue", value)?;
                confirmed(proxy.get_property::<i32>("QueuedGpuValue")?, -1)?;
            }
        }
        if !saw_attr {
            return Err(failure("GPU mode switching is unavailable on this device"));
        }
        Ok(())
    }

    pub fn ppt_enabled(&self) -> Result<bool> {
        self.platform()?.get_property("EnablePptGroup")
    }

    pub fn set_ppt_enabled(&self, enabled: bool) -> Result<()> {
        self.set_ppt_enabled_in_context(enabled, TuningContext::default())
            .map(|_| ())
    }

    /// Toggles `EnablePptGroup` after validating the observed `profile` and `ac_online` context,
    /// reporting a post-write context change when profile or power source switches mid-call.
    pub fn set_ppt_enabled_in_context(
        &self,
        enabled: bool,
        context: TuningContext,
    ) -> Result<Option<String>> {
        self.set_ppt_enabled_with(enabled, context, kernel_fan_modes, current_ac_online)
    }

    fn set_ppt_enabled_with(
        &self,
        enabled: bool,
        context: TuningContext,
        read_modes: impl Fn() -> Result<[u8; 2]>,
        read_ac: impl Fn() -> Option<bool>,
    ) -> Result<Option<String>> {
        self.verify_tuning_context(context, &read_ac)?;
        if enabled {
            if !self.active_custom_fans()? {
                return Err(failure(
                    "asusd requires a custom fan curve before enabling CPU tuning",
                ));
            }
            confirmed(read_modes()?, [1, 1])?;
        }
        let platform = self.platform()?;
        platform.set_property("EnablePptGroup", enabled)?;
        confirmed(platform.get_property("EnablePptGroup")?, enabled)?;
        Ok(self.detect_context_shift(context, &read_ac))
    }

    pub fn set_spl_limit(&self, watts: i32) -> Result<()> {
        self.set_spl_limit_with(
            watts,
            TuningContext::default(),
            kernel_fan_modes,
            current_ac_online,
        )
        .map(|_| ())
    }

    /// Sets `ppt_pl1_spl` within firmware bounds, step increments, `<= SPPT`, and verified context.
    pub fn set_spl_limit_in_context(
        &self,
        watts: i32,
        context: TuningContext,
    ) -> Result<PptWriteResult> {
        self.set_spl_limit_with(watts, context, kernel_fan_modes, current_ac_online)
    }

    fn set_spl_limit_with(
        &self,
        watts: i32,
        context: TuningContext,
        read_modes: impl Fn() -> Result<[u8; 2]>,
        read_ac: impl Fn() -> Option<bool>,
    ) -> Result<PptWriteResult> {
        self.verify_tuning_context(context, &read_ac)?;
        self.verify_ppt_and_fans(&read_modes)?;
        match self.get_sppt_limit() {
            Ok(boost_limit) if watts > boost_limit => {
                return Err(failure(
                    "Sustained CPU power cannot exceed the current slow boost limit",
                ));
            }
            Ok(_) => {}
            Err(err)
                if is_missing_dbus_target(&err)
                    || err.to_string().contains("unavailable on this device") => {}
            Err(err) => return Err(err),
        }
        self.set_bounded_armoury("ppt_pl1_spl", watts)?;
        self.verify_ppt_and_fans(&read_modes)?;
        Ok(PptWriteResult {
            value: watts,
            partial_detail: self.detect_context_shift(context, &read_ac),
        })
    }

    /// Reads the CPU slow package power tracking limit (`ppt_pl2_sppt`) in watts.
    pub fn get_sppt_limit(&self) -> Result<i32> {
        self.armoury_property("ppt_pl2_sppt", "CurrentValue")
    }

    /// Sets the CPU slow package power tracking limit (`ppt_pl2_sppt`) within firmware defaults.
    pub fn set_sppt_limit(&self, watts: i32) -> Result<()> {
        self.set_sppt_limit_with(
            watts,
            TuningContext::default(),
            kernel_fan_modes,
            current_ac_online,
        )
        .map(|_| ())
    }

    /// Sets `ppt_pl2_sppt` within firmware bounds, step increments, `>= SPL`, and verified context.
    pub fn set_sppt_limit_in_context(
        &self,
        watts: i32,
        context: TuningContext,
    ) -> Result<PptWriteResult> {
        self.set_sppt_limit_with(watts, context, kernel_fan_modes, current_ac_online)
    }

    fn set_sppt_limit_with(
        &self,
        watts: i32,
        context: TuningContext,
        read_modes: impl Fn() -> Result<[u8; 2]>,
        read_ac: impl Fn() -> Option<bool>,
    ) -> Result<PptWriteResult> {
        self.verify_tuning_context(context, &read_ac)?;
        self.verify_ppt_and_fans(&read_modes)?;
        match self.get_spl_limit() {
            Ok(spl_limit) if watts < spl_limit => {
                return Err(failure(
                    "Slow boost limit cannot be below the current sustained CPU power limit",
                ));
            }
            Ok(_) => {}
            Err(err)
                if is_missing_dbus_target(&err)
                    || err.to_string().contains("unavailable on this device") => {}
            Err(err) => return Err(err),
        }
        self.set_bounded_armoury("ppt_pl2_sppt", watts)?;
        self.verify_ppt_and_fans(&read_modes)?;
        Ok(PptWriteResult {
            value: watts,
            partial_detail: self.detect_context_shift(context, &read_ac),
        })
    }

    /// Reads the CPU fast package power tracking limit (`ppt_pl3_fppt`) in watts.
    pub fn get_fppt_limit(&self) -> Result<i32> {
        self.armoury_property("ppt_pl3_fppt", "CurrentValue")
    }

    /// Sets the CPU fast package power tracking limit (`ppt_pl3_fppt`) within firmware defaults.
    pub fn set_fppt_limit(&self, watts: i32) -> Result<()> {
        self.set_ppt_armoury_with(
            "ppt_pl3_fppt",
            watts,
            TuningContext::default(),
            kernel_fan_modes,
            current_ac_online,
        )
        .map(|_| ())
    }

    /// Sets `ppt_pl3_fppt` using firmware-established bounds/increments and verified context.
    pub fn set_fppt_limit_in_context(
        &self,
        watts: i32,
        context: TuningContext,
    ) -> Result<PptWriteResult> {
        self.set_ppt_armoury_with(
            "ppt_pl3_fppt",
            watts,
            context,
            kernel_fan_modes,
            current_ac_online,
        )
    }

    /// Reads the NVIDIA Dynamic Boost power budget (`nv_dynamic_boost`) in watts.
    pub fn get_nv_dynamic_boost(&self) -> Result<i32> {
        self.armoury_property("nv_dynamic_boost", "CurrentValue")
    }

    /// Sets the NVIDIA Dynamic Boost power budget (`nv_dynamic_boost`) within firmware defaults.
    pub fn set_nv_dynamic_boost(&self, watts: i32) -> Result<()> {
        self.set_bounded_armoury("nv_dynamic_boost", watts)
    }

    pub fn set_nv_temp_target(&self, degrees: i32) -> Result<()> {
        self.set_bounded_armoury("nv_temp_target", degrees)
    }

    pub fn tuning_bounds(&self, attribute: &str) -> Result<(i32, i32)> {
        let (min, max, _) = self.tuning_spec(attribute)?;
        Ok((min, max))
    }

    /// Returns `(min, max, step)` bounded by `DefaultValue` and `ScalarIncrement` (defaulting to `1`).
    pub fn tuning_spec(&self, attribute: &str) -> Result<(i32, i32, i32)> {
        let proxy = self.armoury(attribute)?;
        let read = |prop| {
            proxy
                .get_property::<i32>(prop)
                .map_err(|err| map_missing_error(&format!("Armoury attribute '{attribute}'"), err))
        };
        let min = read("MinValue")?;
        let max = read("MaxValue")?;
        let default = read("DefaultValue")?;
        let step = match proxy.get_property::<i32>("ScalarIncrement") {
            Ok(inc) => inc,
            Err(err) if is_missing_dbus_target(&err) => 1,
            Err(err) => {
                return Err(map_missing_error(
                    &format!("Armoury attribute '{attribute}'"),
                    err,
                ));
            }
        };
        if min < 0 || max < min || default < min || step <= 0 {
            return Err(failure("Firmware did not expose a usable tuning range"));
        }
        Ok((min, max.min(default), step))
    }

    fn verify_tuning_context(
        &self,
        context: TuningContext,
        read_ac: &impl Fn() -> Option<bool>,
    ) -> Result<()> {
        if let Some(expected_profile) = context.profile {
            let active: u32 = self.platform()?.get_property("PlatformProfile")?;
            if active != expected_profile {
                return Err(failure(
                    "Platform profile changed; refresh before applying CPU tuning",
                ));
            }
        }
        if let Some(expected_ac) = context.ac_online {
            match read_ac() {
                Some(actual_ac) if actual_ac == expected_ac => {}
                Some(_) => {
                    return Err(failure(
                        "Power source changed; refresh before applying CPU tuning",
                    ));
                }
                None => {
                    return Err(failure(
                        "Power source could not be confirmed; refresh before applying CPU tuning",
                    ));
                }
            }
        }
        Ok(())
    }

    fn detect_context_shift(
        &self,
        context: TuningContext,
        read_ac: &impl Fn() -> Option<bool>,
    ) -> Option<String> {
        let mut shifts = Vec::new();
        if let Some(expected_profile) = context.profile {
            match self
                .platform()
                .and_then(|p| p.get_property::<u32>("PlatformProfile"))
            {
                Ok(actual) if actual != expected_profile => {
                    shifts.push(format!(
                        "platform profile changed from {} to {}",
                        profile_label(expected_profile),
                        profile_label(actual)
                    ));
                }
                Err(_) => shifts.push("active platform profile could not be reconfirmed".into()),
                _ => {}
            }
        }
        if let Some(expected_ac) = context.ac_online {
            match read_ac() {
                Some(actual) if actual != expected_ac => {
                    shifts.push(format!(
                        "power source changed from {} to {}",
                        if expected_ac { "AC" } else { "Battery" },
                        if actual { "AC" } else { "Battery" }
                    ));
                }
                None => shifts.push("power source state became unknown".into()),
                _ => {}
            }
        }
        if shifts.is_empty() {
            None
        } else {
            Some(format!(
                "asusd accepted the setting, but {} across the call; verify active tuning",
                shifts.join(" and ")
            ))
        }
    }

    fn verify_ppt_and_fans(&self, read_modes: &impl Fn() -> Result<[u8; 2]>) -> Result<()> {
        if !self.ppt_enabled()? {
            return Err(failure(
                "Enable CPU tuning for this profile and power source first",
            ));
        }
        confirmed(read_modes()?, [1, 1])
    }

    fn set_ppt_armoury_with(
        &self,
        attribute: &str,
        watts: i32,
        context: TuningContext,
        read_modes: impl Fn() -> Result<[u8; 2]>,
        read_ac: impl Fn() -> Option<bool>,
    ) -> Result<PptWriteResult> {
        self.verify_tuning_context(context, &read_ac)?;
        self.verify_ppt_and_fans(&read_modes)?;
        self.set_bounded_armoury(attribute, watts)?;
        self.verify_ppt_and_fans(&read_modes)?;
        Ok(PptWriteResult {
            value: watts,
            partial_detail: self.detect_context_shift(context, &read_ac),
        })
    }

    fn set_bounded_armoury(&self, attribute: &str, value: i32) -> Result<()> {
        let (min, max, step) = self.tuning_spec(attribute)?;
        if !(min..=max).contains(&value) {
            return Err(failure("The requested value is outside the firmware range"));
        }
        if (value - min) % step != 0 {
            return Err(failure(&format!(
                "The requested value must step by {step} from {min}"
            )));
        }
        let proxy = self.armoury(attribute)?;
        let map_err = |err| map_missing_error(&format!("Armoury attribute '{attribute}'"), err);
        proxy
            .set_property("CurrentValue", value)
            .map_err(|err| map_err(err.into()))?;
        confirmed(proxy.get_property("CurrentValue").map_err(map_err)?, value)
    }

    fn armoury_property<T>(&self, attribute: &str, property: &str) -> Result<T>
    where
        T: TryFrom<zbus::zvariant::OwnedValue>,
        T::Error: Into<Error>,
    {
        self.armoury(attribute)?
            .get_property(property)
            .map_err(|err| map_missing_error(&format!("Armoury attribute '{attribute}'"), err))
    }

    pub fn get_spl_limit(&self) -> Result<i32> {
        self.armoury_property("ppt_pl1_spl", "CurrentValue")
    }

    pub fn get_nv_temp_target(&self) -> Result<i32> {
        self.armoury_property("nv_temp_target", "CurrentValue")
    }

    pub fn get_charge_limit(&self) -> Result<u8> {
        self.platform()?.get_property("ChargeControlEndThreshold")
    }

    pub fn set_charge_limit(&self, limit: u8) -> Result<()> {
        if !(20..=100).contains(&limit) {
            return Err(failure("Charge limit must be between 20% and 100%"));
        }
        let proxy = self.platform()?;
        if proxy.get_property::<u8>("ChargeControlEndThreshold")? == limit {
            return Ok(());
        }
        proxy.set_property("ChargeControlEndThreshold", limit)?;
        confirmed(proxy.get_property("ChargeControlEndThreshold")?, limit)
    }

    /// Requests a one-shot full charge cycle to 100% via `xyz.ljones.Platform.OneShotFullCharge`.
    pub fn one_shot_full_charge(&self) -> Result<()> {
        self.platform()?
            .call("OneShotFullCharge", &())
            .map_err(|err| map_missing_error("One-shot full charge", err))
    }

    pub fn get_panel_overdrive(&self) -> Result<bool> {
        match self
            .armoury("panel_overdrive")?
            .get_property::<i32>("CurrentValue")?
        {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(failure("Unrecognized panel overdrive value")),
        }
    }

    pub fn set_panel_overdrive(&self, enabled: bool) -> Result<()> {
        let proxy = self.armoury("panel_overdrive")?;
        let value = i32::from(enabled);
        let choices: Vec<i32> = proxy.get_property("PossibleValues")?;
        if !choices.contains(&value) {
            return Err(failure("Panel overdrive is unavailable on this device"));
        }
        proxy.set_property("CurrentValue", value)?;
        confirmed(self.get_panel_overdrive()?, enabled)
    }

    pub fn aura_status(&self) -> Result<AuraStatus> {
        let paths = self.aura_object_paths()?;
        if paths.is_empty() {
            return Err(failure("No supported Aura keyboard found"));
        }
        if paths.len() > 1 {
            return Ok(AuraStatus::AmbiguousMultiple { count: paths.len() });
        }
        let proxy = self.proxy(paths.into_iter().next().unwrap(), AURA)?;
        Ok(AuraStatus::Available(read_keyboard_state_from_proxy(
            &proxy,
        )?))
    }

    pub fn keyboard_state(&self) -> Result<KeyboardState> {
        let proxy = self.aura()?;
        read_keyboard_state_from_proxy(&proxy)
    }

    pub fn set_kbd_brightness(&self, level: u32) -> Result<()> {
        let proxy = self.aura()?;
        check_supported(proxy.get_property("SupportedBrightness")?, level)?;
        proxy.set_property("Brightness", level)?;
        confirmed(proxy.get_property("Brightness")?, level)
    }

    pub fn set_aura_mode(&self, mode: u32) -> Result<()> {
        let proxy = self.aura()?;
        check_supported(proxy.get_property("SupportedBasicModes")?, mode)?;
        proxy.set_property("LedMode", mode)?;
        confirmed(proxy.get_property("LedMode")?, mode)
    }

    pub fn set_aura_color(&self, color: (u8, u8, u8)) -> Result<()> {
        let proxy = self.aura()?;
        check_supported(proxy.get_property("SupportedBasicModes")?, 0)?;
        // asusd applies the effect and updates the active mode in this single write.
        let effect: AuraModeDataRaw = (0, 0, color, (0, 0, 0), "Med".into(), "Right".into());
        proxy.set_property("LedModeData", effect)?;
        let actual: AuraModeDataRaw = proxy.get_property("LedModeData")?;
        confirmed((actual.0, actual.1, actual.2), (0, 0, color))
    }

    fn resolve_profile_target(&self, target: u32) -> Result<u32> {
        let choices = self.choices()?;
        let target = if target == 2 && !choices.contains(&2) {
            3
        } else {
            target
        };
        if !matches!(target, 0..=3) || !choices.contains(&target) {
            return Err(failure("This platform profile is unavailable"));
        }
        Ok(target)
    }

    fn set_platform_bool(&self, property: &str, enabled: bool) -> Result<()> {
        let platform = self.platform()?;
        let map_err = |err| map_missing_error(&format!("Platform setting '{property}'"), err);
        platform
            .set_property(property, enabled)
            .map_err(|err| map_err(err.into()))?;
        confirmed(read_platform_prop::<bool>(&platform, property)?, enabled)
    }

    fn set_platform_profile_property(&self, property: &str, target: u32) -> Result<()> {
        let target = self.resolve_profile_target(target)?;
        let platform = self.platform()?;
        let map_err = |err| map_missing_error(&format!("Platform setting '{property}'"), err);
        platform
            .set_property(property, target)
            .map_err(|err| map_err(err.into()))?;
        confirmed(read_platform_prop::<u32>(&platform, property)?, target)
    }

    fn apply_power_source_automation(
        &self,
        source_label: &str,
        target_prop: &str,
        enable_prop: &str,
        enabled: bool,
        target: u32,
        extract: impl Fn(&PlatformAutomationState) -> (bool, u32),
    ) -> Result<AutomationApplyReport> {
        if !enabled {
            self.set_platform_bool(enable_prop, false)?;
            return Ok(AutomationApplyReport {
                state: self.platform_automation_state()?,
                partial_detail: None,
            });
        }

        let target = self.resolve_profile_target(target)?;
        let prev = self.platform_automation_state()?;
        let (_, prev_target) = extract(&prev);
        let changed_target = prev_target != target;
        if changed_target {
            self.set_platform_profile_property(target_prop, target)?;
        }

        match self.set_platform_bool(enable_prop, true) {
            Ok(()) => Ok(AutomationApplyReport {
                state: self.platform_automation_state()?,
                partial_detail: None,
            }),
            Err(enable_err) => {
                let observed = self.platform_automation_state()?;
                let (cur_enabled, cur_target) = extract(&observed);
                let safe_to_restore = changed_target
                    && !cur_enabled
                    && cur_target == target
                    && self.resolve_profile_target(prev_target).is_ok();
                if safe_to_restore
                    && self
                        .set_platform_profile_property(target_prop, prev_target)
                        .is_ok()
                {
                    let restored = self.platform_automation_state()?;
                    let (restored_enabled, restored_target) = extract(&restored);
                    return Err(failure(&format!(
                        "{source_label} automation enable failed ({enable_err}); restored target profile to {} (observed enabled={}, target={})",
                        profile_label(restored_target),
                        restored_enabled,
                        profile_label(restored_target),
                    )));
                }
                if changed_target {
                    return Ok(AutomationApplyReport {
                        state: observed,
                        partial_detail: Some(format!(
                            "{source_label} profile target changed to {}, but enabling automation failed ({enable_err}); observed enabled={}, target={}",
                            profile_label(cur_target),
                            cur_enabled,
                            profile_label(cur_target),
                        )),
                    });
                }
                Err(failure(&format!(
                    "{source_label} automation enable failed ({enable_err}); observed enabled={}, target={}",
                    cur_enabled,
                    profile_label(cur_target),
                )))
            }
        }
    }

    fn armoury_optional(&self, attr: &str) -> Result<Option<Proxy<'_>>> {
        let proxy = self.armoury(attr)?;
        match proxy.get_property::<i32>("CurrentValue") {
            Ok(_) => Ok(Some(proxy)),
            Err(err) if is_missing_dbus_target(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn platform(&self) -> Result<Proxy<'_>> {
        self.proxy(PLATFORM_PATH, PLATFORM)
    }

    fn armoury(&self, attr: &str) -> Result<Proxy<'_>> {
        self.proxy(format!("/xyz/ljones/asus_armoury/{attr}"), ARMOURY)
    }

    fn aura_object_paths(&self) -> Result<Vec<zbus::zvariant::OwnedObjectPath>> {
        let manager = self.proxy("/", "org.freedesktop.DBus.ObjectManager")?;
        let objects: zbus::fdo::ManagedObjects = manager.call("GetManagedObjects", &())?;
        Ok(objects
            .into_iter()
            .filter_map(|(path, interfaces)| interfaces.contains_key(AURA).then_some(path))
            .collect())
    }

    fn aura(&self) -> Result<Proxy<'_>> {
        let paths = self.aura_object_paths()?;
        if paths.is_empty() {
            return Err(failure("No supported Aura keyboard found"));
        }
        if paths.len() > 1 {
            return Err(failure("Multiple Aura devices found"));
        }
        self.proxy(paths.into_iter().next().unwrap(), AURA)
    }

    fn proxy<'a, P>(&self, path: P, interface: &'a str) -> Result<Proxy<'a>>
    where
        P: TryInto<zbus::zvariant::ObjectPath<'a>>,
        P::Error: Into<Error>,
    {
        zbus::blocking::proxy::Builder::new(&self.conn)
            .destination(SERVICE)?
            .path(path)?
            .interface(interface)?
            .cache_properties(CacheProperties::No)
            .build()
    }
}

fn decode_gpu_mode(dgpu_disable: i32, gpu_mux_mode: i32) -> Result<i32> {
    match (dgpu_disable, gpu_mux_mode) {
        (1, 1) => Ok(0),
        (0, 1) => Ok(1),
        (0, 0) => Ok(2),
        _ => Err(failure("Unrecognized GPU state")),
    }
}

fn gpu_mode_name(mode: i32) -> &'static str {
    match mode {
        0 => "Integrated GPU only",
        1 => "Hybrid",
        _ => "Dedicated GPU",
    }
}

fn read_optional_armoury_possible(proxy: &Proxy<'_>) -> Result<Vec<i32>> {
    match proxy.get_property::<Vec<i32>>("PossibleValues") {
        Ok(values) => Ok(values),
        Err(err) if is_missing_dbus_target(&err) => {
            let min: i32 = proxy.get_property("MinValue")?;
            let max: i32 = proxy.get_property("MaxValue")?;
            Ok((min..=max).collect())
        }
        Err(err) => Err(err),
    }
}

fn current_ac_online() -> Option<bool> {
    crate::battery::system_ac_online()
}

fn profile_label(id: u32) -> &'static str {
    Profile::from_u32(id).map_or("Unknown", |p| p.as_str())
}

fn gpu_transition(current: i32, target: i32) -> Result<(&'static str, i32)> {
    match (current, target) {
        (1, 0) => Ok(("dgpu_disable", 1)),
        (0, 1) => Ok(("dgpu_disable", 0)),
        (1, 2) => Ok(("gpu_mux_mode", 0)),
        (2, 1) => Ok(("gpu_mux_mode", 1)),
        _ => Err(failure(
            "Switch through Hybrid and reboot between Eco and Ultimate",
        )),
    }
}

fn next_cycle_profile(current: u32, choices: &[u32]) -> Result<u32> {
    let mut ordered = Vec::with_capacity(4);
    for pref in [2u32, 0, 1] {
        let candidate = if pref == 2 && !choices.contains(&2) && choices.contains(&3) {
            3
        } else {
            pref
        };
        if choices.contains(&candidate) && !ordered.contains(&candidate) {
            ordered.push(candidate);
        }
    }
    if ordered.is_empty() {
        for &c in choices {
            if matches!(c, 0..=3) && !ordered.contains(&c) {
                ordered.push(c);
            }
        }
        ordered.sort_unstable();
    }
    if ordered.is_empty() {
        return Err(failure("No platform profiles are available"));
    }
    if let Some(pos) = ordered.iter().position(|&id| id == current) {
        Ok(ordered[(pos + 1) % ordered.len()])
    } else {
        Ok(ordered[0])
    }
}

type Points = (u8, u8, u8, u8, u8, u8, u8, u8);

fn points((a, b, c, d, e, f, g, h): Points) -> [u8; 8] {
    [a, b, c, d, e, f, g, h]
}
fn point_tuple([a, b, c, d, e, f, g, h]: [u8; 8]) -> Points {
    (a, b, c, d, e, f, g, h)
}

pub fn kernel_fan_modes() -> Result<[u8; 2]> {
    kernel_fan_modes_at(std::path::Path::new("/sys/class/hwmon"))
}

pub fn kernel_fan_modes_at(root: &std::path::Path) -> Result<[u8; 2]> {
    use std::fs;
    for entry in fs::read_dir(root)?.flatten() {
        let path = entry.path();
        if fs::read_to_string(path.join("name"))
            .ok()
            .as_deref()
            .map(str::trim)
            != Some("asus_custom_fan_curve")
        {
            continue;
        }
        if path.join("pwm3_enable").exists() {
            return Err(failure(
                "Custom fan control is unavailable for this unverified 3-fan kernel layout",
            ));
        }
        let read = |file| {
            fs::read_to_string(path.join(file))
                .ok()
                .and_then(|value| value.trim().parse::<u8>().ok())
                .ok_or_else(|| failure("Cannot verify ASUS fan mode in the kernel"))
        };
        return Ok([read("pwm1_enable")?, read("pwm2_enable")?]);
    }
    Err(failure("ASUS fan curve driver unavailable"))
}

/// Linearly interpolates a sorted duty curve at `at`, clamping outside its range.
/// Returns the exact stored duty when `at` equals a breakpoint.
fn interpolate_duty(temp: &[u8; 8], pwm: &[u8; 8], at: u8) -> u8 {
    if at <= temp[0] {
        return pwm[0];
    }
    for k in 0..7 {
        let (t0, t1) = (u32::from(temp[k]), u32::from(temp[k + 1]));
        let t = u32::from(at);
        if t == t1 {
            return pwm[k + 1];
        }
        if t0 < t && t < t1 {
            let (p0, p1) = (u32::from(pwm[k]), u32::from(pwm[k + 1]));
            return (p0 + ((p1 - p0) * (t - t0) + (t1 - t0) / 2) / (t1 - t0)) as u8;
        }
    }
    pwm[7]
}

fn responsive_curve(saved: &FanCurveRaw) -> Result<FanCurveRaw> {
    let pwm = points(saved.1);
    let temp = points(saved.2);
    if !pwm.is_sorted() || !temp.is_sorted() || temp.iter().any(|&point| point > 110) {
        return Err(failure(
            "Saved fan curve is not monotonic or has an invalid temperature",
        ));
    }
    let target = [40, 50, 55, 60, 65, 70, 80, 88];
    let floor = [26, 38, 52, 72, 115, 155, 224, 255];
    // Compare the saved curve with the preset at the SAME temperature (linear
    // interpolation), never at a later breakpoint. Looking ahead made the output
    // its own next baseline, so each application ratcheted duty upward.
    // With this rule `responsive_curve(responsive_curve(x)) == responsive_curve(x)`.
    // Full duty is requested from 88 °C by the floor.
    let duty = std::array::from_fn(|i| floor[i].max(interpolate_duty(&temp, &pwm, target[i])));
    Ok((
        saved.0.clone(),
        point_tuple(duty),
        point_tuple(target),
        false,
    ))
}

/// Builds enabled responsive fan curves anchored above `saved` breakpoints.
pub fn build_responsive_fan_curves(saved: &[FanCurveProfile]) -> Result<Vec<FanCurveProfile>> {
    saved
        .iter()
        .map(|curve| {
            let mut next = curve_from_raw(responsive_curve(&raw_from_curve(curve, curve.enabled))?);
            next.enabled = true;
            Ok(next)
        })
        .collect()
}

fn curve_from_raw(raw: FanCurveRaw) -> FanCurveProfile {
    FanCurveProfile {
        fan_name: raw.0,
        pwm: points(raw.1),
        temp: points(raw.2),
        enabled: raw.3,
    }
}

fn raw_from_curve(curve: &FanCurveProfile, enabled: bool) -> FanCurveRaw {
    (
        curve.fan_name.clone(),
        point_tuple(curve.pwm),
        point_tuple(curve.temp),
        enabled,
    )
}

/// Checks that `asusd` applies power limits again after a fan curve write. Fails with a short
/// reason for the user.
pub fn check_limit_edit_version(version: Option<&str>) -> std::result::Result<(), String> {
    let needed = "asusd 6.3.8 or newer is needed to edit fans with power limits on";
    let Some(version) = version else {
        return Err(format!("{needed}, and asusd did not report its version"));
    };
    match parse_release(version) {
        Some(parsed) if parsed >= LIMIT_REAPPLY_VERSION => Ok(()),
        Some(_) => Err(format!("{needed}, and this is {version}")),
        None => Err(format!(
            "{needed}, and the reported version is not readable"
        )),
    }
}

/// Parses exactly `major.minor.patch`. Pre-releases and anything else are not accepted.
fn parse_release(version: &str) -> Option<[u32; 3]> {
    let parts = version
        .split('.')
        .map(|part| {
            part.bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| part.parse().ok())
                .flatten()
        })
        .collect::<Option<Vec<u32>>>()?;
    parts.try_into().ok()
}

fn ensure_kernel_custom(read_modes: &impl Fn() -> Result<[u8; 2]>) -> Result<()> {
    match read_modes()? {
        [1, 1] => Ok(()),
        modes => Err(failure(&format!(
            "The kernel reports fan modes {modes:?} instead of custom mode"
        ))),
    }
}

fn is_supported_two_fan_pair(saved: &[FanCurveRaw]) -> bool {
    saved.len() == 2
        && saved.iter().filter(|curve| curve.0 == "CPU").count() == 1
        && saved.iter().filter(|curve| curve.0 == "GPU").count() == 1
}

fn verify_unique_raw_names(saved: &[FanCurveRaw]) -> Result<()> {
    let mut seen = Vec::with_capacity(saved.len());
    for curve in saved {
        let name = curve.0.as_str();
        if name.trim().is_empty() {
            return Err(failure("Fan curve name cannot be empty"));
        }
        if seen.contains(&name) {
            return Err(failure("Duplicate fan curve name"));
        }
        seen.push(name);
    }
    Ok(())
}

fn verify_unique_curve_profiles(curves: &[FanCurveProfile]) -> Result<()> {
    let mut seen = Vec::with_capacity(curves.len());
    for curve in curves {
        let name = curve.fan_name.as_str();
        if name.trim().is_empty() {
            return Err(failure("Fan curve name cannot be empty"));
        }
        if seen.contains(&name) {
            return Err(failure("Duplicate fan curve name"));
        }
        seen.push(name);
    }
    Ok(())
}

fn verify_supported_two_fan_raw(saved: &[FanCurveRaw]) -> Result<bool> {
    verify_unique_raw_names(saved)?;
    if !is_supported_two_fan_pair(saved) {
        return Err(failure(
            "Custom fan control is unavailable for this unverified fan layout",
        ));
    }
    let all_enabled = saved.iter().all(|curve| curve.3);
    let all_disabled = saved.iter().all(|curve| !curve.3);
    if !all_enabled && !all_disabled {
        return Err(failure(
            "Fan control state is inconsistent; custom changes are unavailable",
        ));
    }
    Ok(all_enabled)
}

fn validate_fan_edits(baseline: &[FanCurveProfile], edits: &[FanCurveEdit]) -> Result<()> {
    let mut seen = Vec::with_capacity(edits.len());
    for edit in edits {
        let name = edit.fan_name.as_str();
        if name.trim().is_empty() {
            return Err(failure("Fan curve edit name cannot be empty"));
        }
        if !seen.contains(&name) {
            seen.push(name);
        } else {
            return Err(failure("Duplicate fan curve edit name"));
        }
        if !baseline.iter().any(|b| b.fan_name == name) {
            return Err(failure("Fan curve edit references an unknown fan"));
        }
    }
    Ok(())
}

fn verify_baseline_matches_saved(
    baseline: &[FanCurveProfile],
    saved: &[FanCurveProfile],
) -> Result<()> {
    if baseline.len() != saved.len() {
        return Err(failure(
            "Fan curve identities changed externally; refresh before applying",
        ));
    }
    for base in baseline {
        let Some(current) = saved.iter().find(|s| s.fan_name == base.fan_name) else {
            return Err(failure(
                "Fan curve identities changed externally; refresh before applying",
            ));
        };
        if current.temp != base.temp || current.pwm != base.pwm || current.enabled != base.enabled {
            return Err(failure(
                "Fan curves changed externally since the draft was loaded; refresh before applying",
            ));
        }
    }
    Ok(())
}

/// Merges partial per-point temperature and PWM overrides onto a saved fan curve baseline.
pub fn merge_baseline_with_edits(
    saved: &[FanCurveProfile],
    edits: &[FanCurveEdit],
) -> Vec<FanCurveProfile> {
    saved
        .iter()
        .map(|base| {
            let edit = edits.iter().find(|e| e.fan_name == base.fan_name);
            let mut next = base.clone();
            if let Some(edit) = edit {
                for i in 0..8 {
                    if let Some(t) = edit.points[i].0 {
                        next.temp[i] = t;
                    }
                    if let Some(p) = edit.points[i].1 {
                        next.pwm[i] = p;
                    }
                }
            }
            next
        })
        .collect()
}

/// Returns whether `curve` matches the built-in responsive fan preset shape and minimum floor.
pub fn is_responsive_fan_curve(curve: &FanCurveProfile) -> bool {
    const TARGET: [u8; 8] = [40, 50, 55, 60, 65, 70, 80, 88];
    const FLOOR: [u8; 8] = [26, 38, 52, 72, 115, 155, 224, 255];
    curve.enabled
        && curve.temp == TARGET
        && curve.pwm.iter().zip(FLOOR).all(|(&pwm, min)| pwm >= min)
}

fn read_keyboard_state_from_proxy(proxy: &Proxy<'_>) -> Result<KeyboardState> {
    Ok(KeyboardState {
        brightness: proxy.get_property("Brightness")?,
        brightness_levels: proxy.get_property("SupportedBrightness")?,
        mode: proxy.get_property("LedMode")?,
        modes: proxy.get_property("SupportedBasicModes")?,
        static_color: proxy
            .get_property::<AuraModeDataRaw>("LedModeData")
            .ok()
            .filter(|effect| effect.0 == 0 && effect.1 == 0)
            .map(|effect| effect.2),
    })
}

/// Validates fan names, non-decreasing temperatures/PWMs, and temperature bounds.
pub fn validate_fan_curves(curves: &[FanCurveProfile]) -> Result<()> {
    if curves.is_empty() {
        return Err(failure("At least one fan curve must be provided"));
    }
    let mut seen = Vec::with_capacity(curves.len());
    for curve in curves {
        if curve.fan_name.trim().is_empty() {
            return Err(failure("Fan curve name cannot be empty"));
        }
        if seen.contains(&curve.fan_name.as_str()) {
            return Err(failure("Duplicate fan curve name"));
        }
        seen.push(curve.fan_name.as_str());
        if !curve.pwm.is_sorted() {
            return Err(failure("Fan curve PWM values must be non-decreasing"));
        }
        if !curve.temp.is_sorted() || curve.temp.iter().any(|&point| point > 110) {
            return Err(failure(
                "Fan curve temperatures must be non-decreasing and at most 110°C",
            ));
        }
    }
    Ok(())
}

/// Rejects a firmware curve that cannot be real. Some models are known to report empty curves.
/// The last point must reach half of full speed. An FA507NU reports 71% and 79% there.
///
/// A custom curve stops at its last point, while automatic cooling may go further. On an FA507NU the
/// Quiet and Balanced curves end at 32% to 37%, so they are refused.
pub fn check_firmware_curves(curves: &[FanCurveProfile]) -> Result<()> {
    let top = curves.iter().map(|curve| curve.pwm[7]).min().unwrap_or(0);
    if (1..128).contains(&top) {
        return Err(failure(&format!(
            "The laptop's own curve for this operating mode stops at {}% fan speed, which is too weak to hold when hot",
            (u32::from(top) * 100 + 127) / 255
        )));
    }
    if curves
        .iter()
        .any(|curve| curve.temp[0] == 0 || curve.pwm[7] < 128 || curve.temp[7] > 100)
    {
        return Err(failure(
            "The laptop did not report a usable fan curve of its own",
        ));
    }
    Ok(())
}

/// The limits to write, lowest first.
fn cpu_limit_writes(limits: CpuPowerLimits) -> Vec<(&'static str, i32)> {
    [
        ("ppt_pl1_spl", Some(limits.spl)),
        ("ppt_pl2_sppt", limits.sppt),
        ("ppt_pl3_fppt", limits.fppt),
    ]
    .into_iter()
    .filter_map(|(attribute, watts)| Some((attribute, watts?)))
    .collect()
}

/// Enforces hot-end duty safety floors (`>= 88%` at `80°C` and `100%` at `88°C`).
pub fn validate_hot_fan_duty(curves: &[FanCurveProfile]) -> Result<()> {
    for curve in curves {
        // Require the existing responsive preset's hot-end duty before activating
        // a user curve. Checking an explicit point avoids relying on interpolation.
        for (temperature, raw_duty, percent) in [(80, 224, 88), (88, 255, 100)] {
            let reaches_duty = curve
                .temp
                .iter()
                .zip(curve.pwm)
                .any(|(&point, duty)| duty >= raw_duty && point <= temperature);
            let lower_duty_at_threshold = curve
                .temp
                .iter()
                .zip(curve.pwm)
                .any(|(&point, duty)| duty < raw_duty && point == temperature);
            if !reaches_duty || lower_duty_at_threshold {
                return Err(failure(&format!(
                    "{} cooling duty must reach at least {percent}% by {temperature}°C before enabling custom control",
                    curve.fan_name
                )));
            }
        }
    }
    Ok(())
}

fn read_platform_prop<T>(platform: &Proxy<'_>, property: &str) -> Result<T>
where
    T: TryFrom<zbus::zvariant::OwnedValue>,
    T::Error: Into<Error>,
{
    platform
        .get_property(property)
        .map_err(|err| map_missing_error(&format!("Platform setting '{property}'"), err))
}

fn is_missing_dbus_target(err: &Error) -> bool {
    match err {
        Error::InterfaceNotFound => true,
        Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownProperty"
        ),
        Error::FDO(fdo) => matches!(
            fdo.as_ref(),
            zbus::fdo::Error::UnknownObject(_)
                | zbus::fdo::Error::UnknownInterface(_)
                | zbus::fdo::Error::UnknownMethod(_)
                | zbus::fdo::Error::UnknownProperty(_)
        ),
        _ => false,
    }
}

fn map_missing_error(subject: &str, err: Error) -> Error {
    if is_missing_dbus_target(&err) {
        failure(&format!("{subject} is unavailable on this device"))
    } else {
        err
    }
}

fn failure(message: &str) -> Error {
    Error::Failure(message.into())
}

fn confirmed<T: PartialEq>(actual: T, expected: T) -> Result<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(failure("asusd readback did not match the requested value"))
    }
}

fn check_supported(choices: Vec<u32>, value: u32) -> Result<()> {
    if choices.contains(&value) {
        Ok(())
    } else {
        Err(failure("This setting is unavailable on this device"))
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
