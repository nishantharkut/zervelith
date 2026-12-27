//! Remembers the cooling settings the user chose and decides when to put them back.
//!
//! Firmware and `asusd` can drop a fan curve or a power limit after sleep, a profile change or a
//! charger change. This module only decides. Nothing here touches hardware.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::dbus::asus_client::FanCurveProfile;
use crate::power_limits::CpuPowerLimits;

/// How long to wait after a system event. `asusd` writes its own settings during this time, and
/// the firmware can ignore a power limit sent too soon after a profile change.
pub const SETTLE_AFTER_EVENT: Duration = Duration::from_secs(3);
/// Failed attempts before giving up until the next system event.
const MAX_FAILURES: u32 = 3;
/// How often an ignored power limit may be written again, and how many times in `REWRITE_WINDOW`.
const REWRITE_INTERVAL: Duration = Duration::from_secs(60);
const REWRITE_WINDOW: Duration = Duration::from_secs(600);
const MAX_REWRITES: usize = 5;

/// A fan curve for both fans, with optional CPU power limits, for one platform profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoolingSettings {
    pub profile: u32,
    pub curves: Vec<FanCurveProfile>,
    pub limits: Option<CpuPowerLimits>,
    /// The curve came from the laptop's firmware, so the hot-end rule for custom curves does not
    /// apply to it.
    #[serde(default)]
    pub firmware_curve: bool,
}

/// One choice that sets the profile, fans and power limits together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoolingMode {
    Cool,
    Quiet,
    Fast,
}

impl CoolingMode {
    pub const ALL: [Self; 3] = [Self::Cool, Self::Quiet, Self::Fast];

    pub const fn as_id(self) -> &'static str {
        match self {
            Self::Cool => "cool",
            Self::Quiet => "quiet",
            Self::Fast => "fast",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_id() == id)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Cool => "Cool",
            Self::Quiet => "Quiet",
            Self::Fast => "Fast",
        }
    }

    /// The platform profile this mode uses, if the laptop has it.
    pub fn profile(self, choices: &[u32]) -> Option<u32> {
        let wanted: &[u32] = match self {
            Self::Cool => &[0],
            Self::Quiet => &[2, 3],
            Self::Fast => &[1],
        };
        wanted.iter().copied().find(|p| choices.contains(p))
    }
}

/// Settings for [`CoolingMode::Cool`] on a board where they were tested under load, or `None`.
///
/// FA507NU: 25 W sustained and 35 W boost reached at most 61°C over 150 seconds of all-core load
/// on the charger. See issue #59 for the recorded tests. Add a board only with its own results.
pub fn tested_cool_settings(board_name: Option<&str>) -> Option<CoolingSettings> {
    if board_name != Some("FA507NU") {
        return None;
    }
    let curve = |name: &str| FanCurveProfile {
        fan_name: name.into(),
        temp: [40, 50, 55, 60, 65, 70, 80, 88],
        pwm: [26, 38, 51, 71, 115, 156, 224, 255],
        enabled: true,
    };
    Some(CoolingSettings {
        profile: 0,
        curves: vec![curve("CPU"), curve("GPU")],
        limits: Some(CpuPowerLimits {
            spl: 25,
            sppt: Some(35),
            fppt: Some(35),
        }),
        firmware_curve: false,
    })
}

/// Settings to keep for one profile on one power source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptCooling {
    pub on_ac: bool,
    pub settings: CoolingSettings,
}

/// The cooling mode in use, and what to return to when it ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveMode {
    pub mode: CoolingMode,
    pub profile: u32,
    pub previous_profile: u32,
    /// Every profile that the modes since then have changed.
    pub before: Vec<BeforeMode>,
}

/// The cooling of one profile before a mode changed it. `None` means it was automatic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeforeMode {
    pub profile: u32,
    pub settings: Option<CoolingSettings>,
}

/// Everything about cooling that has to survive a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoolingStore {
    pub kept: Vec<KeptCooling>,
    /// Curves read back right after a firmware reset, by profile.
    pub firmware_curves: HashMap<u32, Vec<FanCurveProfile>>,
    pub mode: Option<ActiveMode>,
}

impl CoolingStore {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Replaces the file in one step, so a crash cannot leave half of it.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut file = fs::File::create(&tmp)?;
        file.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
        file.sync_all()?;
        fs::rename(tmp, path)
    }

    pub fn kept_for(&self, profile: u32, on_ac: bool) -> Option<&CoolingSettings> {
        self.kept
            .iter()
            .find(|kept| kept.on_ac == on_ac && kept.settings.profile == profile)
            .map(|kept| &kept.settings)
    }

    /// Replaces what is kept for a profile and power source. `None` keeps nothing there.
    pub fn keep(&mut self, profile: u32, on_ac: bool, settings: Option<CoolingSettings>) {
        self.kept
            .retain(|kept| kept.on_ac != on_ac || kept.settings.profile != profile);
        if let Some(settings) = settings {
            self.kept.push(KeptCooling { on_ac, settings });
        }
    }

    pub fn is_firmware_curve(&self, profile: u32, curves: &[FanCurveProfile]) -> bool {
        self.firmware_curves
            .get(&profile)
            .is_some_and(|saved| same_points(saved, curves))
    }
}

/// Whether both lists describe the same fans with the same points, whatever is enabled.
pub fn same_points(a: &[FanCurveProfile], b: &[FanCurveProfile]) -> bool {
    a.len() == b.len()
        && a.iter().all(|wanted| {
            b.iter().any(|curve| {
                curve.fan_name == wanted.fan_name
                    && curve.temp == wanted.temp
                    && curve.pwm == wanted.pwm
            })
        })
}

/// What `asusd`, the kernel and the power measurement currently say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoolingObservation {
    pub profile: Option<u32>,
    pub on_ac: Option<bool>,
    pub curves: Option<Vec<FanCurveProfile>>,
    pub kernel_modes: Option<[u8; 2]>,
    pub limits_enabled: Option<bool>,
    pub limits: Option<CpuPowerLimits>,
    /// Measured power stayed above the limit, see `PowerLimitState::NotFollowed`.
    pub limit_ignored: bool,
}

impl CoolingObservation {
    /// The active custom cooling as settings, or `None` when cooling is automatic or unclear.
    pub fn as_settings(&self, store: &CoolingStore) -> Option<CoolingSettings> {
        let profile = self.profile?;
        let curves = self.curves.clone()?;
        if curves.len() != 2
            || !curves.iter().all(|curve| curve.enabled)
            || self.kernel_modes != Some([1, 1])
        {
            return None;
        }
        Some(CoolingSettings {
            profile,
            firmware_curve: store.is_firmware_curve(profile, &curves),
            curves,
            limits: self.limits.filter(|_| self.limits_enabled == Some(true)),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreReason {
    /// The curve or the limits are gone.
    Lost,
    /// Everything still looks right, but the firmware can drop a limit without saying so.
    LimitsAfterEvent,
    /// Measured power showed that the limit is not being followed.
    LimitIgnored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeeperDecision {
    /// Nothing to do.
    Idle,
    /// Check again after this long.
    Wait(Duration),
    Restore(RestoreReason),
    /// Something else changed the settings. They are left alone until the user decides.
    Conflict,
    /// Restoring failed too often. Nothing more is tried until the next system event.
    GaveUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comparison {
    Same,
    /// `asusd` still has the curve and limits on, and only the kernel left custom mode.
    KernelLost,
    /// The curve or the limits are switched off.
    SwitchedOff,
    /// A different curve or different limits are active.
    Replaced,
}

/// Decides when to restore cooling. The caller reports events and the result of every restore.
#[derive(Debug, Default)]
pub struct CoolingKeeper {
    context: Option<(u32, bool)>,
    event_at: Option<Instant>,
    failures: u32,
    gave_up: bool,
    rewrites: Vec<Instant>,
}

impl CoolingKeeper {
    /// Reports resume from sleep, a restarted `asusd`, or another event that can drop settings.
    /// Profile and charger changes are noticed by `decide`.
    pub fn note_event(&mut self, now: Instant) {
        self.event_at = Some(now);
        self.failures = 0;
        self.gave_up = false;
    }

    pub fn decide(
        &mut self,
        kept: Option<&CoolingSettings>,
        seen: &CoolingObservation,
        now: Instant,
    ) -> KeeperDecision {
        let (Some(profile), Some(on_ac)) = (seen.profile, seen.on_ac) else {
            return KeeperDecision::Idle;
        };
        if self.context != Some((profile, on_ac)) {
            self.context = Some((profile, on_ac));
            self.note_event(now);
        }
        let Some(kept) = kept else {
            self.event_at = None;
            return KeeperDecision::Idle;
        };
        if self.gave_up {
            return KeeperDecision::GaveUp;
        }
        if let Some(at) = self.event_at {
            let elapsed = now.saturating_duration_since(at);
            if elapsed < SETTLE_AFTER_EVENT {
                return KeeperDecision::Wait(SETTLE_AFTER_EVENT - elapsed);
            }
        }
        let Some(comparison) = compare(kept, seen) else {
            // Not readable yet, for example while asusd restarts. The event stays open.
            return KeeperDecision::Idle;
        };
        let after_event = self.event_at.is_some();
        match comparison {
            Comparison::Replaced => {
                self.event_at = None;
                KeeperDecision::Conflict
            }
            Comparison::SwitchedOff if after_event => KeeperDecision::Restore(RestoreReason::Lost),
            // No event explains this, so somebody turned it off on purpose.
            Comparison::SwitchedOff => KeeperDecision::Conflict,
            Comparison::KernelLost if after_event => KeeperDecision::Restore(RestoreReason::Lost),
            Comparison::KernelLost => self.limited(RestoreReason::Lost, now),
            Comparison::Same if after_event && kept.limits.is_some() => {
                KeeperDecision::Restore(RestoreReason::LimitsAfterEvent)
            }
            Comparison::Same => {
                self.event_at = None;
                if seen.limit_ignored && kept.limits.is_some() {
                    self.limited(RestoreReason::LimitIgnored, now)
                } else {
                    KeeperDecision::Idle
                }
            }
        }
    }

    /// Allows a restore without a system event only now and then.
    fn limited(&mut self, reason: RestoreReason, now: Instant) -> KeeperDecision {
        self.rewrites
            .retain(|at| now.saturating_duration_since(*at) < REWRITE_WINDOW);
        if let Some(last) = self.rewrites.last() {
            let elapsed = now.saturating_duration_since(*last);
            if elapsed < REWRITE_INTERVAL {
                return KeeperDecision::Wait(REWRITE_INTERVAL - elapsed);
            }
        }
        // Checked last, so the final attempt also gets time to work.
        if self.rewrites.len() >= MAX_REWRITES {
            self.gave_up = true;
            return KeeperDecision::GaveUp;
        }
        self.rewrites.push(now);
        KeeperDecision::Restore(reason)
    }

    /// Reports how a restore ended. Returns whether the keeper has now given up.
    pub fn restored(&mut self, succeeded: bool, now: Instant) -> bool {
        if succeeded {
            self.event_at = None;
            self.failures = 0;
            return false;
        }
        self.failures += 1;
        if self.failures >= MAX_FAILURES {
            self.event_at = None;
            self.gave_up = true;
        } else {
            // Settle again before the next attempt.
            self.event_at = Some(now);
        }
        self.gave_up
    }
}

/// Returns `None` when something needed for the comparison could not be read.
fn compare(kept: &CoolingSettings, seen: &CoolingObservation) -> Option<Comparison> {
    let curves = seen.curves.as_ref().filter(|curves| !curves.is_empty())?;
    let modes = seen.kernel_modes?;
    let limits_enabled = seen.limits_enabled?;
    let same_curves = same_points(&kept.curves, curves);
    if curves.iter().any(|curve| curve.enabled) && !same_curves {
        return Some(Comparison::Replaced);
    }
    if limits_enabled {
        let same_limits = match (kept.limits, seen.limits) {
            (None, _) => false,
            (Some(_), None) => return None,
            (Some(wanted), Some(stored)) => {
                wanted.spl == stored.spl
                    && (wanted.sppt.is_none() || wanted.sppt == stored.sppt)
                    && (wanted.fppt.is_none() || wanted.fppt == stored.fppt)
            }
        };
        if !same_limits {
            return Some(Comparison::Replaced);
        }
    }
    let curves_on = same_curves && curves.iter().all(|curve| curve.enabled);
    if !curves_on || (kept.limits.is_some() && !limits_enabled) {
        return Some(Comparison::SwitchedOff);
    }
    Some(if modes == [1, 1] {
        Comparison::Same
    } else {
        Comparison::KernelLost
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept() -> CoolingSettings {
        tested_cool_settings(Some("FA507NU")).unwrap()
    }

    /// The kept settings, active everywhere, on the charger.
    fn healthy() -> CoolingObservation {
        let kept = kept();
        CoolingObservation {
            profile: Some(0),
            on_ac: Some(true),
            curves: Some(kept.curves),
            kernel_modes: Some([1, 1]),
            limits_enabled: Some(true),
            limits: kept.limits,
            limit_ignored: false,
        }
    }

    fn switched_off() -> CoolingObservation {
        let mut seen = healthy();
        for curve in seen.curves.as_mut().unwrap() {
            curve.enabled = false;
        }
        seen.kernel_modes = Some([2, 2]);
        seen.limits_enabled = Some(false);
        seen
    }

    fn other_curve() -> CoolingObservation {
        let mut seen = healthy();
        seen.curves.as_mut().unwrap()[0].pwm[2] = 90;
        seen
    }

    /// A keeper that has already dealt with starting up.
    fn settled(start: Instant) -> CoolingKeeper {
        let mut keeper = CoolingKeeper::default();
        assert_eq!(
            keeper.decide(Some(&kept()), &healthy(), start),
            KeeperDecision::Wait(SETTLE_AFTER_EVENT)
        );
        assert_eq!(
            keeper.decide(Some(&kept()), &healthy(), start + SETTLE_AFTER_EVENT),
            KeeperDecision::Restore(RestoreReason::LimitsAfterEvent)
        );
        assert!(!keeper.restored(true, start + SETTLE_AFTER_EVENT));
        assert_eq!(
            keeper.decide(Some(&kept()), &healthy(), start + SETTLE_AFTER_EVENT),
            KeeperDecision::Idle
        );
        keeper
    }

    #[test]
    fn every_system_event_waits_and_then_restores_what_was_lost() {
        let start = Instant::now();
        let later = start + Duration::from_secs(100);
        // Resume with the same power source, and a restarted asusd, are both reported this way.
        let mut keeper = settled(start);
        keeper.note_event(later);
        assert!(matches!(
            keeper.decide(Some(&kept()), &switched_off(), later),
            KeeperDecision::Wait(_)
        ));
        assert_eq!(
            keeper.decide(Some(&kept()), &switched_off(), later + SETTLE_AFTER_EVENT),
            KeeperDecision::Restore(RestoreReason::Lost)
        );

        // Resume on another power source, a charger change and a profile change.
        for (profile, on_ac) in [(0, false), (1, true)] {
            let mut keeper = settled(start);
            let mut wanted = kept();
            wanted.profile = profile;
            let mut seen = switched_off();
            seen.profile = Some(profile);
            seen.on_ac = Some(on_ac);
            assert!(matches!(
                keeper.decide(Some(&wanted), &seen, later),
                KeeperDecision::Wait(_)
            ));
            assert_eq!(
                keeper.decide(Some(&wanted), &seen, later + SETTLE_AFTER_EVENT),
                KeeperDecision::Restore(RestoreReason::Lost)
            );
        }
    }

    #[test]
    fn a_change_without_an_event_is_left_alone() {
        let start = Instant::now();
        let later = start + Duration::from_secs(100);
        let mut other_limit = healthy();
        other_limit.limits.as_mut().unwrap().spl = 40;
        for seen in [switched_off(), other_curve(), other_limit] {
            let mut keeper = settled(start);
            assert_eq!(
                keeper.decide(Some(&kept()), &seen, later),
                KeeperDecision::Conflict
            );
        }
    }

    #[test]
    fn another_active_curve_is_never_overwritten_even_after_an_event() {
        let start = Instant::now();
        let mut keeper = settled(start);
        let later = start + Duration::from_secs(100);
        keeper.note_event(later);
        let after = later + SETTLE_AFTER_EVENT;
        assert_eq!(
            keeper.decide(Some(&kept()), &other_curve(), after),
            KeeperDecision::Conflict
        );
    }

    #[test]
    fn a_kernel_that_left_custom_mode_is_restored_without_an_event() {
        let start = Instant::now();
        let mut keeper = settled(start);
        let mut seen = healthy();
        seen.kernel_modes = Some([2, 2]);
        let later = start + Duration::from_secs(100);
        assert_eq!(
            keeper.decide(Some(&kept()), &seen, later),
            KeeperDecision::Restore(RestoreReason::Lost)
        );
    }

    #[test]
    fn an_ignored_limit_is_rewritten_a_limited_number_of_times() {
        let start = Instant::now();
        let mut keeper = settled(start);
        let mut seen = healthy();
        seen.limit_ignored = true;
        let mut now = start + Duration::from_secs(100);
        for _ in 0..MAX_REWRITES {
            assert_eq!(
                keeper.decide(Some(&kept()), &seen, now),
                KeeperDecision::Restore(RestoreReason::LimitIgnored)
            );
            keeper.restored(true, now);
            assert!(matches!(
                keeper.decide(Some(&kept()), &seen, now),
                KeeperDecision::Wait(_)
            ));
            now += REWRITE_INTERVAL;
        }
        assert_eq!(
            keeper.decide(Some(&kept()), &seen, now),
            KeeperDecision::GaveUp
        );
    }

    #[test]
    fn restoring_stops_after_repeated_failures_until_the_next_event() {
        let start = Instant::now();
        let mut keeper = settled(start);
        let mut now = start + Duration::from_secs(100);
        keeper.note_event(now);
        for attempt in 1..=MAX_FAILURES {
            now += SETTLE_AFTER_EVENT;
            assert!(matches!(
                keeper.decide(Some(&kept()), &switched_off(), now),
                KeeperDecision::Restore(_)
            ));
            assert_eq!(keeper.restored(false, now), attempt == MAX_FAILURES);
        }
        now += Duration::from_secs(3600);
        assert_eq!(
            keeper.decide(Some(&kept()), &switched_off(), now),
            KeeperDecision::GaveUp
        );
        keeper.note_event(now);
        assert!(matches!(
            keeper.decide(Some(&kept()), &switched_off(), now + SETTLE_AFTER_EVENT),
            KeeperDecision::Restore(_)
        ));
    }

    #[test]
    fn nothing_is_done_without_kept_settings_or_readings() {
        let start = Instant::now();
        let after = start + SETTLE_AFTER_EVENT;
        let mut keeper = CoolingKeeper::default();
        assert_eq!(
            keeper.decide(None, &switched_off(), start),
            KeeperDecision::Idle
        );
        let mut keeper = CoolingKeeper::default();
        keeper.decide(Some(&kept()), &healthy(), start);
        let unreadable = CoolingObservation {
            curves: None,
            ..healthy()
        };
        assert_eq!(
            keeper.decide(Some(&kept()), &unreadable, after),
            KeeperDecision::Idle
        );
        // The event is still open once asusd answers again.
        assert_eq!(
            keeper.decide(Some(&kept()), &switched_off(), after),
            KeeperDecision::Restore(RestoreReason::Lost)
        );
    }

    #[test]
    fn the_store_keeps_each_profile_and_power_source_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/cooling.json");
        let mut store = CoolingStore::load(&path);
        assert_eq!(store, CoolingStore::default());
        store.keep(0, true, Some(kept()));
        store.keep(0, false, Some(kept()));
        store.keep(0, false, None);
        store.firmware_curves.insert(1, kept().curves);
        store.save(&path).unwrap();
        let loaded = CoolingStore::load(&path);
        assert_eq!(loaded, store);
        assert_eq!(loaded.kept_for(0, true), Some(&kept()));
        assert_eq!(loaded.kept_for(0, false), None);
        assert_eq!(loaded.kept_for(1, true), None);
        assert!(loaded.is_firmware_curve(1, &kept().curves));
        assert!(!loaded.is_firmware_curve(0, &kept().curves));
        fs::write(&path, "{broken").unwrap();
        assert_eq!(CoolingStore::load(&path), CoolingStore::default());
    }

    #[test]
    fn only_active_custom_cooling_becomes_settings() {
        let store = CoolingStore::default();
        assert_eq!(healthy().as_settings(&store), Some(kept()));
        assert_eq!(switched_off().as_settings(&store), None);
        let mut no_limits = healthy();
        no_limits.limits_enabled = Some(false);
        assert_eq!(no_limits.as_settings(&store).unwrap().limits, None);
    }

    #[test]
    fn cool_is_offered_only_on_the_tested_board() {
        assert!(tested_cool_settings(Some("FA507NU")).is_some());
        for board in [None, Some("FA507NV"), Some("GA402XV")] {
            assert!(tested_cool_settings(board).is_none());
        }
        assert_eq!(CoolingMode::Quiet.profile(&[0, 1, 3]), Some(3));
        assert_eq!(CoolingMode::Fast.profile(&[0]), None);
        assert_eq!(CoolingMode::from_id("cool"), Some(CoolingMode::Cool));
    }
}
