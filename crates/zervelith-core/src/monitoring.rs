//! How closely to watch the CPU while the window is hidden.

use crate::thermal_diagnostics::INCIDENT_RECOVERY_TEMP_C;

/// Sampling interval while a heat incident is possible.
pub const WATCH_INTERVAL_MS: u64 = 1_000;
/// Sampling interval while hidden and cool, when only the CPU temperature is read.
///
/// A CPU on the test laptop went from cool to 92 C in 7 s. At 3 s that climb gets at least two
/// readings, so full sampling normally starts before the 90 C incident trigger. The price is that
/// an incident can be noticed up to 3 s late, and a spike that rises past 90 C and falls back
/// between two readings is missed. A shorter interval narrows both at the cost of more wakeups.
/// It stays under the chart's 4 s gap limit so the CPU temperature line remains unbroken.
pub const QUIET_INTERVAL_MS: u64 = 3_000;
/// A reading at or above this starts full sampling. It is the temperature an incident must fall
/// below to count as recovered.
pub const WATCH_TEMP_C: f32 = INCIDENT_RECOVERY_TEMP_C;
/// Readings must stay below this before sampling slows down again. The gap up to `WATCH_TEMP_C`
/// stops a temperature hovering at one value from switching the rate back and forth.
pub const CALM_TEMP_C: f32 = 70.0;
/// How long readings must stay below `CALM_TEMP_C`, so a pause between bursts of load does not
/// drop the detail recorded before the next one.
pub const CALM_HOLD_MS: u64 = 30_000;

/// Hidden-window sampling rate, with the state needed to decide when to leave it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pace {
    #[default]
    Quiet,
    Watching {
        calm_since_ms: Option<u64>,
    },
}

impl Pace {
    pub const fn interval_ms(self) -> u64 {
        match self {
            Self::Quiet => QUIET_INTERVAL_MS,
            Self::Watching { .. } => WATCH_INTERVAL_MS,
        }
    }
}

/// Picks the rate to use after a CPU temperature reading taken at `at_ms` (monotonic).
pub fn next_pace(pace: Pace, at_ms: u64, cpu_temp_c: Option<f32>, incident_active: bool) -> Pace {
    let watching = Pace::Watching {
        calm_since_ms: None,
    };
    if incident_active || cpu_temp_c.is_some_and(|t| t >= WATCH_TEMP_C) {
        return watching;
    }
    let Pace::Watching { calm_since_ms } = pace else {
        return Pace::Quiet;
    };
    // An unreadable temperature is not evidence that the CPU is calm.
    if cpu_temp_c.is_none_or(|t| t >= CALM_TEMP_C) {
        return watching;
    }
    let since = calm_since_ms.unwrap_or(at_ms);
    if at_ms.saturating_sub(since) >= CALM_HOLD_MS {
        Pace::Quiet
    } else {
        Pace::Watching {
            calm_since_ms: Some(since),
        }
    }
}

/// Whether a hidden window needs process names, which are only kept with a heat incident.
pub fn scans_processes(cpu_temp_c: Option<f32>, incident_active: bool) -> bool {
    incident_active || cpu_temp_c.is_some_and(|t| t >= WATCH_TEMP_C)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thermal_diagnostics::{
        FanVerificationState, ThermalHistorySample, ThermalIncident, ThermalIncidentTracker,
    };

    const HOT: Pace = Pace::Watching {
        calm_since_ms: None,
    };

    fn run(pace: Pace, from_s: u64, to_s: u64, temp: f32) -> Pace {
        (from_s..=to_s).fold(pace, |pace, s| {
            next_pace(pace, s * 1_000, Some(temp), false)
        })
    }

    #[test]
    fn warming_speeds_up_sampling() {
        assert_eq!(next_pace(Pace::Quiet, 0, Some(74.9), false), Pace::Quiet);
        assert_eq!(next_pace(Pace::Quiet, 0, Some(75.0), false), HOT);
        assert_eq!(Pace::Quiet.interval_ms(), QUIET_INTERVAL_MS);
        assert_eq!(HOT.interval_ms(), WATCH_INTERVAL_MS);
    }

    #[test]
    fn slows_down_only_after_staying_calm() {
        let cooling = run(HOT, 0, 29, 60.0);
        assert_ne!(cooling, Pace::Quiet);
        assert_eq!(run(cooling, 30, 30, 60.0), Pace::Quiet);
    }

    #[test]
    fn hovering_between_the_thresholds_does_not_flap() {
        assert_eq!(run(HOT, 0, 120, 72.0), HOT);
        // Any reading back at CALM_TEMP_C or above restarts the calm period.
        let cooling = run(HOT, 0, 29, 69.0);
        let interrupted = run(cooling, 30, 30, 71.0);
        assert_eq!(interrupted, HOT);
        assert_ne!(run(interrupted, 31, 59, 69.0), Pace::Quiet);
    }

    #[test]
    fn an_open_incident_keeps_full_sampling() {
        let mut pace = Pace::Quiet;
        for s in 0..120 {
            pace = next_pace(pace, s * 1_000, Some(60.0), true);
            assert_eq!(pace, HOT);
        }
    }

    #[test]
    fn a_missing_temperature_changes_nothing_and_is_not_counted_as_calm() {
        assert_eq!(next_pace(Pace::Quiet, 0, None, false), Pace::Quiet);
        let cooling = run(HOT, 0, 20, 60.0);
        assert_eq!(next_pace(cooling, 60_000, None, false), HOT);
    }

    #[test]
    fn processes_are_scanned_only_during_a_possible_incident() {
        assert!(!scans_processes(Some(74.9), false));
        assert!(!scans_processes(None, false));
        assert!(scans_processes(Some(75.0), false));
        assert!(scans_processes(Some(60.0), true));
    }

    /// Cool, then up to 92 C in 7 s, held for 10 s, then back down.
    fn spike(ms: u64) -> f32 {
        match ms {
            0..=60_000 => 55.0,
            60_001..=67_000 => 55.0 + 37.0 * (ms - 60_000) as f32 / 7_000.0,
            67_001..=77_000 => 92.0,
            _ => 65.0,
        }
    }

    fn temperature_only(at_ms: u64, temp: f32) -> ThermalHistorySample {
        ThermalHistorySample {
            timestamp_unix_ms: at_ms,
            cpu_temp_c: Some(temp),
            gpu_temp_c: None,
            cpu_fan_rpm: None,
            gpu_fan_rpm: None,
            cpu_usage_pct: None,
            cpu_avg_mhz: None,
            cpu_max_mhz: None,
            package_power_watts: None,
            battery_power_watts: None,
            ac_online: None,
            active_profile: None,
            fan_state: FanVerificationState::Automatic,
            kernel_modes: None,
            cpu_boost: None,
            spl_watts: None,
            sppt_watts: None,
            fppt_watts: None,
        }
    }

    #[test]
    fn a_heat_incident_while_hidden_is_recorded_whenever_it_starts() {
        for phase_ms in (0..QUIET_INTERVAL_MS).step_by(100) {
            let mut tracker = ThermalIncidentTracker::default();
            let mut pace = Pace::Quiet;
            let mut at_ms = phase_ms;
            let mut incidents: Vec<ThermalIncident> = Vec::new();
            while at_ms < 130_000 {
                let temp = spike(at_ms);
                pace = next_pace(pace, at_ms, Some(temp), tracker.active_incident());
                incidents.extend(tracker.record_sample(
                    temperature_only(at_ms, temp),
                    &[],
                    None,
                    "Automatic",
                    None,
                    &[],
                ));
                at_ms += pace.interval_ms();
            }

            let [incident] = incidents.as_slice() else {
                panic!("phase {phase_ms}: {} incidents", incidents.len());
            };
            assert_eq!(incident.peak_temp_c, 92.0);
            // The trace passes 90 C at 66.6 s and drops below 75 C at 77 s.
            assert!(incident.started_unix_ms <= 66_700 + QUIET_INTERVAL_MS);
            assert!(incident.ended_unix_ms <= 77_001 + WATCH_INTERVAL_MS);
            assert!(!incident.pre_incident_samples.is_empty());
            assert!(incident
                .pre_incident_samples
                .iter()
                .all(|s| s.timestamp_unix_ms + 60_000 >= incident.started_unix_ms));
            // Slow sampling has slowed down again well after the spike.
            assert_eq!(pace, Pace::Quiet);
        }
    }
}
