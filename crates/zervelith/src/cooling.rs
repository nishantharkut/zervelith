//! Cooling modes, and keeping the user's cooling settings after sleep, profile and charger changes.

use std::path::PathBuf;
use std::sync::MutexGuard;
use std::thread;
use std::time::{Duration, Instant};

use zervelith_core::{
    battery::system_ac_online,
    dbus::asus_client::{FanCurveProfile, FanLayoutSupport},
    kernel_fan_modes, same_points, tested_cool_settings, ActiveMode, AsusDbusClient, BeforeMode, CoolingKeeper,
    CoolingMode, CoolingObservation, CoolingSettings, CoolingStore, CpuPowerLimits, KeeperDecision,
    RestoreReason,
};

use crate::hardware::{connect, HardwareQueue, Snapshot, SETTINGS_RESTORED};
use crate::AppWindow;

/// `asusd` applies its own settings for a profile right after the switch.
const PROFILE_SETTLE: Duration = Duration::from_secs(2);

/// The sustained limit that Cool sets. Checked against the tested settings in the tests.
const COOL_WATTS: i32 = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoolingRequest {
    Mode(CoolingMode),
    /// Ends the current mode and returns to the settings from before it.
    EndMode,
    /// Applies the kept settings again after something else changed them.
    PutBack,
    /// Uses the laptop's own curve as a custom curve, so power limits can be turned on.
    FirmwareCurve,
}

impl CoolingRequest {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Mode(CoolingMode::Cool) => "Cool mode",
            Self::Mode(CoolingMode::Quiet) => "Quiet mode",
            Self::Mode(CoolingMode::Fast) => "Fast mode",
            Self::EndMode => "Previous cooling settings",
            Self::PutBack => "Your cooling settings",
            Self::FirmwareCurve => "The laptop's own fan curve",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum KeepState {
    #[default]
    NothingToKeep,
    Holding,
    Checking,
    Conflict,
    GaveUp,
}

#[derive(Debug, Default)]
pub(crate) struct CoolingControl {
    store: CoolingStore,
    path: Option<PathBuf>,
    keeper: CoolingKeeper,
    /// Keep what the next reading shows, because the user just changed it here.
    capture: bool,
    state: KeepState,
    recheck_pending: bool,
    profile_choices: Vec<u32>,
    active_profile: Option<u32>,
    /// Whether the last reading shows the fans and limits that the shown mode stands for.
    mode_in_place: bool,
}

/// Whether a reading matches what a mode sets. Stored values only, so this does not say that the
/// hardware obeys a limit.
fn mode_in_place(
    mode: CoolingMode,
    custom_fans: Option<bool>,
    cool_curve: bool,
    limits_enabled: Option<bool>,
    spl: Option<i32>,
) -> bool {
    match mode {
        CoolingMode::Cool => {
            custom_fans == Some(true)
                && cool_curve
                && limits_enabled == Some(true)
                && spl == Some(COOL_WATTS)
        }
        CoolingMode::Quiet | CoolingMode::Fast => {
            custom_fans != Some(true) && limits_enabled != Some(true)
        }
    }
}

/// Cool has recorded tests for one board only, so there is one curve to compare with.
fn has_cool_curve(curves: Option<&[FanCurveProfile]>) -> bool {
    match (curves, tested_cool_settings(Some("FA507NU"))) {
        (Some(curves), Some(cool)) => same_points(curves, &cool.curves),
        _ => false,
    }
}

/// Describes a change that failed, and whether undoing it worked.
fn undone(what: &str, error: &zbus::Error, undo: zbus::Result<()>) -> zbus::Error {
    failure(match undo {
        Ok(()) => format!("{what} was not turned on: {error}. {SETTINGS_RESTORED}"),
        Err(second) => format!(
            "{what} was not turned on: {error}. Your earlier settings could not be confirmed: {second}"
        ),
    })
}

fn mode_note(mode: CoolingMode, in_place: bool, limit_ignored: bool) -> &'static str {
    match mode {
        CoolingMode::Cool if !in_place => {
            "Cool is not fully active now. Its power limit or fan curve changed. Choose Cool to set it again."
        }
        CoolingMode::Cool if limit_ignored => {
            "The processor is using more power than the 25 W limit, so it can run hotter than in the tests."
        }
        CoolingMode::Cool => {
            "Limits the processor to 25 W with a strong fan curve. In a full-load test on this model it stayed at or below 61°C."
        }
        CoolingMode::Quiet if !in_place => {
            "Custom fans or power limits are on, so this is not the laptop's own quiet cooling. Choose Quiet to set it again."
        }
        CoolingMode::Quiet => "Uses the laptop's own quiet mode and fan curve.",
        CoolingMode::Fast if !in_place => {
            "Custom fans or power limits are on, so this is not the laptop's own fast cooling. Choose Fast to set it again."
        }
        CoolingMode::Fast => {
            "Uses the laptop's own performance mode without custom limits. Expect more heat and noise."
        }
    }
}

impl CoolingControl {
    pub(crate) fn load(path: PathBuf) -> Self {
        Self {
            store: CoolingStore::load(&path),
            path: Some(path),
            ..Self::default()
        }
    }

    fn save(&self) {
        if let Some(path) = &self.path {
            if let Err(error) = self.store.save(path) {
                eprintln!("Could not save cooling settings: {error}");
            }
        }
    }

    /// Updates what is kept if the user just changed it, then decides what to do. A restore comes
    /// with the settings to restore.
    fn plan(
        &mut self,
        seen: &CoolingObservation,
        now: Instant,
    ) -> (KeeperDecision, Option<CoolingSettings>) {
        let (Some(profile), Some(on_ac), Some(_), Some(_), Some(_)) = (
            seen.profile,
            seen.on_ac,
            &seen.curves,
            seen.kernel_modes,
            seen.limits_enabled,
        ) else {
            return (self.keeper.decide(None, &Default::default(), now), None);
        };
        if self.capture {
            self.capture = false;
            self.store
                .keep(profile, on_ac, seen.as_settings(&self.store));
            self.save();
        }
        let kept = self.store.kept_for(profile, on_ac).cloned();
        let decision = self.keeper.decide(kept.as_ref(), seen, now);
        self.state = match decision {
            KeeperDecision::Idle if kept.is_none() => KeepState::NothingToKeep,
            KeeperDecision::Idle => KeepState::Holding,
            KeeperDecision::Wait(_) | KeeperDecision::Restore(_) => KeepState::Checking,
            KeeperDecision::Conflict => KeepState::Conflict,
            KeeperDecision::GaveUp => KeepState::GaveUp,
        };
        (decision, kept)
    }

    /// The mode in use, or `None` while another operating mode is active.
    fn shown_mode(&self) -> Option<CoolingMode> {
        self.store
            .mode
            .as_ref()
            .filter(|active| self.active_profile == Some(active.profile))
            .map(|active| active.mode)
    }
}

impl HardwareQueue {
    pub(crate) fn cooling(&self) -> MutexGuard<'_, CoolingControl> {
        self.cooling.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reports resume, a restarted service or a power source change.
    pub(crate) fn note_cooling_event(&self) {
        self.cooling().keeper.note_event(Instant::now());
    }

    pub(crate) fn set_cooling_reading(&self, snapshot: &Snapshot) {
        let mut control = self.cooling();
        control.active_profile = snapshot.profile.map(|p| p as u32);
        control.profile_choices = if snapshot.asus_present {
            snapshot.choices.clone()
        } else {
            Vec::new()
        };
        control.mode_in_place = control.shown_mode().is_some_and(|mode| {
            mode_in_place(
                mode,
                snapshot.custom_fans,
                has_cool_curve(snapshot.fan_curves.as_deref()),
                snapshot.ppt_enabled,
                snapshot.spl,
            )
        });
    }

    /// Keeps whatever the next reading shows.
    pub(crate) fn keep_current_cooling(&self) {
        self.cooling().capture = true;
        self.request_reconcile();
    }

    /// The user changed cooling by hand, which also ends a cooling mode.
    pub(crate) fn cooling_changed_by_user(&self) {
        let mut control = self.cooling();
        control.capture = true;
        if control.store.mode.take().is_some() {
            control.save();
        }
    }

    /// The demo has no saved settings, so it only shows which mode is on.
    pub(crate) fn set_demo_mode_shown(&self, mode: Option<(CoolingMode, u32)>) {
        self.cooling().store.mode = mode.map(|(mode, profile)| ActiveMode {
            mode,
            profile,
            previous_profile: 0,
            before: Vec::new(),
        });
    }

    /// Looks again after `delay`. Only one check is ever waiting.
    fn check_cooling_after(&self, delay: Duration) {
        let mut control = self.cooling();
        if control.recheck_pending {
            return;
        }
        control.recheck_pending = true;
        drop(control);
        let queue = self.clone();
        let waiting = thread::Builder::new()
            .name("zervelith-cooling".into())
            .spawn(move || {
                thread::sleep(delay + Duration::from_millis(50));
                queue.cooling().recheck_pending = false;
                queue.request_reconcile();
            });
        if waiting.is_err() {
            self.cooling().recheck_pending = false;
        }
    }

    pub(crate) fn push_cooling_to_ui(&self, app: &AppWindow) {
        let keep = self.settings_snapshot().keep_cooling;
        let board = self.preset_gate().board_name().map(String::from);
        let cool_tested = self.is_demo_mode() || tested_cool_settings(board.as_deref()).is_some();
        let limit_ignored = self.power_limit_ignored();
        let control = self.cooling();
        let mode = control.shown_mode();
        let has = |mode: CoolingMode| mode.profile(&control.profile_choices).is_some();
        app.set_cooling_cool_available(cool_tested && has(CoolingMode::Cool));
        app.set_cooling_quiet_available(has(CoolingMode::Quiet));
        app.set_cooling_fast_available(has(CoolingMode::Fast));
        app.set_cooling_mode(mode.map_or("", CoolingMode::as_id).into());
        app.set_cooling_mode_in_place(control.mode_in_place);
        app.set_cooling_mode_note(
            match mode {
                Some(mode) => mode_note(mode, control.mode_in_place, limit_ignored),
                None if cool_tested => "One choice for the operating mode, fans and power limits.",
                None => {
                    "One choice for the operating mode, fans and power limits. Cool is not tested on this model yet."
                }
            }
            .into(),
        );
        app.set_cooling_conflict(keep && control.state == KeepState::Conflict);
        app.set_cooling_keep_note(
            match control.state {
                _ if !keep => {
                    "Puts your fan curve and power limits back if sleep, the charger or a mode change drops them."
                }
                KeepState::NothingToKeep if self.is_demo_mode() => {
                    "On. The demo changes nothing on this laptop."
                }
                KeepState::NothingToKeep => {
                    "On, but nothing is saved for this operating mode and power source. Set your cooling here to save it. Charger and battery are saved separately."
                }
                KeepState::Holding => "On. Your settings are in place.",
                KeepState::Checking => "On. Checking your settings after a change…",
                KeepState::Conflict => "On, but something else changed your cooling. It was left alone.",
                KeepState::GaveUp => {
                    "Your settings could not be put back. Zervelith tries again after the next sleep, charger or mode change."
                }
            }
            .into(),
        );
    }
}

fn failure(message: impl Into<String>) -> zbus::Error {
    zbus::Error::Failure(message.into())
}

fn stored_limits(spl: Option<i32>, sppt: Option<i32>, fppt: Option<i32>) -> Option<CpuPowerLimits> {
    spl.map(|spl| CpuPowerLimits { spl, sppt, fppt })
}

/// Runs after every reading. Restores kept settings when the keeper asks for it. Returns whether
/// it has just given up, which the user should hear about.
pub(crate) fn keep_cooling(
    queue: &HardwareQueue,
    client: &mut Option<AsusDbusClient>,
    snapshot: &mut Snapshot,
) -> bool {
    if !queue.settings_snapshot().keep_cooling || !snapshot.asus_present {
        return false;
    }
    let seen = CoolingObservation {
        profile: snapshot.profile.map(|p| p as u32),
        on_ac: system_ac_online(),
        curves: snapshot.fan_curves.clone(),
        kernel_modes: kernel_fan_modes().ok(),
        limits_enabled: snapshot.ppt_enabled,
        limits: stored_limits(snapshot.spl, snapshot.sppt, snapshot.fppt),
        limit_ignored: queue.power_limit_ignored(),
    };
    let (decision, kept) = queue.cooling().plan(&seen, Instant::now());
    let reason = match decision {
        KeeperDecision::Wait(delay) => {
            queue.check_cooling_after(delay);
            return false;
        }
        KeeperDecision::Restore(reason) => reason,
        _ => return false,
    };
    let Some(kept) = kept else {
        return false;
    };
    let Ok(asus) = connect(client) else {
        return false;
    };
    let result = asus.apply_cooling(&kept);
    let error = result.as_ref().err().map(|error| error.to_string());
    let curves = asus.get_fan_curves(kept.profile).ok();
    queue.log_fan_operation(
        match reason {
            RestoreReason::Lost => "restore_kept_cooling",
            RestoreReason::LimitsAfterEvent => "rewrite_limits_after_event",
            RestoreReason::LimitIgnored => "rewrite_ignored_limits",
        },
        Some(kept.profile),
        Some(kept.profile),
        curves.as_deref(),
        kernel_fan_modes().ok(),
        error.as_deref(),
    );
    queue.power_limits_rewritten();
    *snapshot = Snapshot::read(asus);
    queue.reconcile_snapshot_thermal_context(snapshot);

    let gave_up = {
        let mut control = queue.cooling();
        let gave_up = control.keeper.restored(result.is_ok(), Instant::now());
        control.state = match (result.is_ok(), gave_up) {
            (true, _) => KeepState::Holding,
            (false, true) => KeepState::GaveUp,
            (false, false) => KeepState::Checking,
        };
        gave_up
    };
    if result.is_err() && !gave_up {
        queue.check_cooling_after(zervelith_core::cooling_keeper::SETTLE_AFTER_EVENT);
    }
    gave_up
}

/// Carries out a request from the user. Returns the message to show.
pub(crate) fn run_request(
    queue: &HardwareQueue,
    asus: &AsusDbusClient,
    request: CoolingRequest,
) -> zbus::Result<String> {
    let before = asus.get_active_profile().ok().map(|p| p as u32);
    let result = match request {
        CoolingRequest::Mode(mode) => start_mode(queue, asus, mode),
        CoolingRequest::EndMode => end_mode(queue, asus),
        CoolingRequest::PutBack => put_back(queue, asus),
        CoolingRequest::FirmwareCurve => use_firmware_curve(queue, asus),
    };
    let after = asus.get_active_profile().ok().map(|p| p as u32);
    let curves = after.and_then(|profile| asus.get_fan_curves(profile).ok());
    queue.log_fan_operation(
        &format!("cooling_request:{}", request.label()),
        before,
        after,
        curves.as_deref(),
        kernel_fan_modes().ok(),
        result.as_ref().err().map(|e| e.to_string()).as_deref(),
    );
    if result.is_ok() {
        queue.cooling().capture = true;
    }
    result
}

fn active_profile(asus: &AsusDbusClient) -> zbus::Result<u32> {
    asus.get_active_profile().map(|profile| profile as u32)
}

fn switch_profile(asus: &AsusDbusClient, profile: u32) -> zbus::Result<()> {
    if active_profile(asus)? != profile {
        asus.set_profile(profile)?;
        thread::sleep(PROFILE_SETTLE);
    }
    Ok(())
}

/// What the active profile uses now, or `None` for automatic cooling. The kernel is not asked,
/// because a curve that the firmware dropped is still what the user had chosen.
fn chosen_cooling(
    queue: &HardwareQueue,
    asus: &AsusDbusClient,
    profile: u32,
) -> Option<CoolingSettings> {
    CoolingObservation {
        profile: Some(profile),
        curves: asus.get_fan_curves(profile).ok(),
        kernel_modes: Some([1, 1]),
        limits_enabled: asus.ppt_enabled().ok(),
        limits: stored_limits(
            asus.get_spl_limit().ok(),
            asus.get_sppt_limit().ok(),
            asus.get_fppt_limit().ok(),
        ),
        ..Default::default()
    }
    .as_settings(&queue.cooling().store)
}

fn use_automatic(asus: &AsusDbusClient, profile: u32) -> zbus::Result<()> {
    match asus.fan_layout_support(profile) {
        // Without custom curves there is nothing to switch off.
        FanLayoutSupport::ReadOnly {
            repairable: false, ..
        } => Ok(()),
        FanLayoutSupport::Supported2Fan {
            active_custom: false,
            ..
        } if !asus.ppt_enabled()? => Ok(()),
        _ => asus.return_to_automatic_without_limits(profile).map(|_| ()),
    }
}

fn apply_or_automatic(
    asus: &AsusDbusClient,
    profile: u32,
    settings: Option<&CoolingSettings>,
) -> zbus::Result<()> {
    match settings {
        Some(settings) => asus.apply_cooling(settings).map(|_| ()),
        None => use_automatic(asus, profile),
    }
}

fn start_mode(
    queue: &HardwareQueue,
    asus: &AsusDbusClient,
    mode: CoolingMode,
) -> zbus::Result<String> {
    let label = mode.label();
    let profile = mode.profile(&asus.choices()?).ok_or_else(|| {
        failure(format!(
            "This laptop does not offer the operating mode that {label} needs; nothing was changed"
        ))
    })?;
    let settings = if mode == CoolingMode::Cool {
        let board = queue.preset_gate().board_name().map(String::from);
        Some(tested_cool_settings(board.as_deref()).ok_or_else(|| {
            failure("Cool is not tested on this laptop model; nothing was changed")
        })?)
    } else {
        None
    };
    let current = active_profile(asus)?;
    let running = queue.cooling().store.mode.clone();
    let previous_profile = running.as_ref().map_or(current, |m| m.previous_profile);
    let mut before = running.map(|m| m.before).unwrap_or_default();

    switch_profile(asus, profile)?;
    let chosen = chosen_cooling(queue, asus, profile);
    if let Err(error) = apply_or_automatic(asus, profile, settings.as_ref()) {
        let returned = apply_or_automatic(asus, profile, chosen.as_ref())
            .and_then(|()| switch_profile(asus, current));
        return Err(undone(label, &error, returned));
    }
    if !before.iter().any(|b: &BeforeMode| b.profile == profile) {
        before.push(BeforeMode {
            profile,
            settings: chosen,
        });
    }
    let mut control = queue.cooling();
    control.store.mode = Some(ActiveMode {
        mode,
        profile,
        previous_profile,
        before,
    });
    control.save();
    Ok(match mode {
        CoolingMode::Cool => {
            "Cool is on. asusd accepted the 25 W limit, and the CPU Limit Check confirms it under load.".into()
        }
        CoolingMode::Quiet | CoolingMode::Fast => format!("{label} is on"),
    })
}

fn end_mode(queue: &HardwareQueue, asus: &AsusDbusClient) -> zbus::Result<String> {
    let Some(active) = queue.cooling().store.mode.clone() else {
        return Err(failure("No cooling mode is on; nothing was changed"));
    };
    for before in &active.before {
        // Quiet and Fast leave an automatic profile as it was, so there is nothing to undo.
        if before.settings.is_none() && Some(before.profile) != CoolingMode::Cool.profile(&[0]) {
            continue;
        }
        switch_profile(asus, before.profile)?;
        apply_or_automatic(asus, before.profile, before.settings.as_ref())?;
    }
    switch_profile(asus, active.previous_profile)?;
    let mut control = queue.cooling();
    control.store.mode = None;
    control.save();
    Ok("Your earlier cooling settings are back".into())
}

fn put_back(queue: &HardwareQueue, asus: &AsusDbusClient) -> zbus::Result<String> {
    let profile = active_profile(asus)?;
    let kept = system_ac_online()
        .and_then(|on_ac| queue.cooling().store.kept_for(profile, on_ac).cloned())
        .ok_or_else(|| {
            failure("Nothing is kept for this mode and power source; nothing was changed")
        })?;
    asus.apply_cooling(&kept)?;
    Ok("Your cooling settings are active again".into())
}

fn use_firmware_curve(queue: &HardwareQueue, asus: &AsusDbusClient) -> zbus::Result<String> {
    let profile = active_profile(asus)?;
    if let Ok(existing) = asus.get_fan_curves(profile) {
        queue.maybe_preserve_user_curve(profile, &existing);
    }
    let chosen = chosen_cooling(queue, asus, profile);
    let curves: Vec<FanCurveProfile> = asus.use_firmware_curve(profile).map_err(|error| {
        let undo = apply_or_automatic(asus, profile, chosen.as_ref());
        undone("The laptop's own curve", &error, undo)
    })?;
    let mut control = queue.cooling();
    control.store.firmware_curves.insert(profile, curves);
    control.store.mode = None;
    control.save();
    Ok("The laptop's own fan curve is active, and CPU Power Tuning can be turned on".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cool() -> CoolingSettings {
        tested_cool_settings(Some("FA507NU")).unwrap()
    }

    fn seen() -> CoolingObservation {
        CoolingObservation {
            profile: Some(0),
            on_ac: Some(true),
            curves: Some(cool().curves),
            kernel_modes: Some([1, 1]),
            limits_enabled: Some(true),
            limits: cool().limits,
            limit_ignored: false,
        }
    }

    #[test]
    fn a_change_made_here_is_kept_and_one_made_elsewhere_is_a_conflict() {
        let mut control = CoolingControl {
            capture: true,
            ..Default::default()
        };
        let start = Instant::now();
        control.plan(&seen(), start);
        assert_eq!(control.store.kept_for(0, true), Some(&cool()));
        assert_eq!(control.store.kept_for(0, false), None);

        let later = start + Duration::from_secs(60);
        assert!(matches!(
            control.plan(&seen(), later).0,
            KeeperDecision::Restore(_)
        ));
        control.keeper.restored(true, later);
        control.plan(&seen(), later);
        assert_eq!(control.state, KeepState::Holding);

        let mut elsewhere = seen();
        elsewhere.curves.as_mut().unwrap()[0].pwm[3] = 99;
        assert_eq!(control.plan(&elsewhere, later).0, KeeperDecision::Conflict);
        assert_eq!(control.state, KeepState::Conflict);
        // Choosing the new settings keeps those instead.
        control.capture = true;
        control.plan(&elsewhere, later);
        assert_eq!(control.state, KeepState::Holding);
    }

    #[test]
    fn a_failed_reading_neither_keeps_nor_forgets_anything() {
        let mut control = CoolingControl {
            capture: true,
            ..Default::default()
        };
        control.store.keep(0, true, Some(cool()));
        let unreadable = CoolingObservation {
            curves: None,
            ..seen()
        };
        assert_eq!(
            control.plan(&unreadable, Instant::now()).0,
            KeeperDecision::Idle
        );
        assert!(control.capture);
        assert_eq!(control.store.kept_for(0, true), Some(&cool()));
    }

    #[test]
    fn a_mode_is_shown_only_while_its_operating_mode_is_active() {
        let mut control = CoolingControl::default();
        control.store.mode = Some(ActiveMode {
            mode: CoolingMode::Cool,
            profile: 0,
            previous_profile: 2,
            before: vec![],
        });
        assert_eq!(control.shown_mode(), None);
        control.active_profile = Some(0);
        assert_eq!(control.shown_mode(), Some(CoolingMode::Cool));
        control.active_profile = Some(2);
        assert_eq!(control.shown_mode(), None);
    }

    #[test]
    fn a_mode_is_described_by_what_is_active_now() {
        use CoolingMode::{Cool, Fast, Quiet};
        let on = Some(true);
        let off = Some(false);
        assert!(mode_in_place(Cool, on, true, on, Some(COOL_WATTS)));
        assert_eq!(cool().limits.unwrap().spl, COOL_WATTS);
        // The charger was unplugged and asusd turned the limits off, or something changed them.
        assert!(!mode_in_place(Cool, on, true, off, Some(COOL_WATTS)));
        assert!(!mode_in_place(Cool, off, true, on, Some(COOL_WATTS)));
        assert!(!mode_in_place(Cool, on, false, on, Some(COOL_WATTS)));
        assert!(!mode_in_place(Cool, on, true, on, Some(80)));
        assert!(!mode_in_place(Cool, None, false, None, None));
        let mut curves = cool().curves;
        assert!(has_cool_curve(Some(&curves)));
        curves[0].pwm[4] += 10;
        assert!(!has_cool_curve(Some(&curves)));
        assert!(!has_cool_curve(None));
        // Another program put a custom curve on.
        for mode in [Quiet, Fast] {
            assert!(mode_in_place(mode, off, false, off, Some(COOL_WATTS)));
            assert!(!mode_in_place(mode, on, false, off, None));
            assert!(!mode_in_place(mode, off, false, on, None));
        }
        assert!(mode_note(Cool, false, false).contains("not fully active"));
        assert!(mode_note(Cool, true, true).contains("more power than"));
        assert!(!mode_note(Quiet, false, false).starts_with("Uses"));
    }

    #[test]
    fn a_change_that_was_undone_is_not_reported_as_unknown() {
        let refused = failure("The laptop's own curve stops at 32%");
        let queue = HardwareQueue::new();
        let state_after = |error: &zbus::Error| {
            let text = error.to_string();
            queue.log_fan_operation("test", Some(0), Some(0), None, None, Some(&text));
            let ctx = queue.thermal_ctx.lock().unwrap();
            (ctx.last_verification_failed, ctx.recovery_required)
        };
        let restored = undone("Cool", &refused, Ok(()));
        assert!(restored.to_string().contains(SETTINGS_RESTORED));
        assert_eq!(state_after(&restored), (false, false));

        let lost = undone("Cool", &refused, Err(failure("no reply")));
        assert!(!lost.to_string().contains(SETTINGS_RESTORED));
        assert_eq!(state_after(&lost), (true, false));
    }

    #[test]
    fn changing_cooling_by_hand_ends_the_mode() {
        let queue = HardwareQueue::new();
        queue.cooling().store.mode = Some(ActiveMode {
            mode: CoolingMode::Fast,
            profile: 1,
            previous_profile: 0,
            before: vec![],
        });
        queue.cooling_changed_by_user();
        assert!(queue.cooling().store.mode.is_none());
        assert!(queue.cooling().capture);
    }
}
