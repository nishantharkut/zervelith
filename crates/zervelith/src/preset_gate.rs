//! Holds back a fan change until the user confirms it: a preset that is untested on this board, or
//! automatic cooling while custom power limits are on.

use std::time::{Duration, Instant};

use zervelith_core::{preset_tested_on, FanPresetKind};

use crate::AppWindow;

/// How long a confirmation stays open, the same as for the firmware curve reset.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, PartialEq, Eq)]
enum GatedChange {
    Preset(FanPresetKind),
    AutomaticWithoutLimits,
}

pub struct PresetGate {
    board_name: Option<String>,
    is_tested: fn(FanPresetKind, Option<&str>) -> bool,
    /// The change and profile awaiting confirmation, and until when.
    armed: Option<(GatedChange, u32, Instant)>,
}

impl Default for PresetGate {
    fn default() -> Self {
        Self {
            board_name: None,
            is_tested: preset_tested_on,
            armed: None,
        }
    }
}

impl PresetGate {
    pub fn set_board_name(&mut self, board_name: Option<String>) {
        self.board_name = board_name;
        self.armed = None;
    }

    pub fn board_name(&self) -> Option<&str> {
        self.board_name.as_deref()
    }

    /// Returns whether to apply `preset` now. On an untested board the first request only
    /// opens the confirmation, and a second one for the same preset and profile applies it.
    pub fn request(&mut self, preset: FanPresetKind, profile: u32, now: Instant) -> bool {
        if (self.is_tested)(preset, self.board_name.as_deref()) {
            self.armed = None;
            return true;
        }
        self.confirm(GatedChange::Preset(preset), profile, now)
    }

    /// Returns whether to remove the power limits and return to automatic cooling now. The first
    /// request only opens the confirmation.
    pub fn request_automatic_without_limits(&mut self, profile: u32, now: Instant) -> bool {
        self.confirm(GatedChange::AutomaticWithoutLimits, profile, now)
    }

    fn confirm(&mut self, change: GatedChange, profile: u32, now: Instant) -> bool {
        let confirmed = self
            .armed
            .take()
            .is_some_and(|(armed, for_profile, deadline)| {
                armed == change && for_profile == profile && now <= deadline
            });
        if !confirmed {
            self.armed = Some((change, profile, now + CONFIRM_WINDOW));
        }
        confirmed
    }

    pub fn disarm(&mut self) {
        self.armed = None;
    }

    pub fn push_to_ui(&self, app: &AppWindow, now: Instant) {
        let board = self.board_name.as_deref();
        app.set_fan_presets_tested(
            FanPresetKind::ALL
                .iter()
                .all(|&preset| (self.is_tested)(preset, board)),
        );
        let armed = self.armed.filter(|&(_, _, deadline)| now <= deadline);
        let armed_preset = match armed {
            Some((GatedChange::Preset(preset), _, _)) => preset.as_id(),
            _ => "",
        };
        app.set_fan_preset_armed(armed_preset.into());
        app.set_fan_automatic_armed(matches!(
            armed,
            Some((GatedChange::AutomaticWithoutLimits, _, _))
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAVY: FanPresetKind = FanPresetKind::HeavyDev;
    const QUIET: FanPresetKind = FanPresetKind::QuietBattery;

    fn gate(board: Option<&str>) -> PresetGate {
        let mut gate = PresetGate::default();
        gate.set_board_name(board.map(String::from));
        gate
    }

    /// No preset lists a tested board yet, so this stands in for one.
    fn tested_gate() -> PresetGate {
        PresetGate {
            is_tested: |_, _| true,
            ..PresetGate::default()
        }
    }

    #[test]
    fn a_tested_board_applies_at_once() {
        assert!(tested_gate().request(HEAVY, 0, Instant::now()));
    }

    #[test]
    fn a_different_or_unnamed_board_needs_a_second_request() {
        for board in [Some("FA507NU"), Some("FA506IU"), None] {
            let mut gate = gate(board);
            let start = Instant::now();
            assert!(!gate.request(HEAVY, 0, start));
            assert!(gate.request(HEAVY, 0, start + CONFIRM_WINDOW));
            // One confirmation applies once.
            assert!(!gate.request(HEAVY, 0, start + CONFIRM_WINDOW));
        }
    }

    #[test]
    fn a_confirmation_covers_only_its_preset_profile_and_window() {
        let mut gate = gate(None);
        let start = Instant::now();
        assert!(!gate.request(HEAVY, 0, start));
        assert!(!gate.request(QUIET, 0, start));
        assert!(!gate.request(QUIET, 1, start));
        let late = start + CONFIRM_WINDOW + Duration::from_millis(1);
        assert!(!gate.request(QUIET, 1, late));
        gate.disarm();
        assert!(!gate.request(QUIET, 1, late));
    }

    #[test]
    fn removing_the_limits_needs_a_second_request_even_on_a_tested_board() {
        let mut gate = tested_gate();
        let start = Instant::now();
        assert!(!gate.request_automatic_without_limits(0, start));
        assert!(!gate.request_automatic_without_limits(1, start));
        assert!(gate.request_automatic_without_limits(1, start));
        assert!(!gate.request_automatic_without_limits(1, start));
        // Choosing something else withdraws it.
        assert!(gate.request(HEAVY, 1, start));
        assert!(!gate.request_automatic_without_limits(1, start));
    }
}
