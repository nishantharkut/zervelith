//! Decides from measured package power whether a CPU power limit is really in force.
//!
//! `asusd` returns its saved config and the kernel returns a cached number, so neither proves
//! that the firmware obeys a limit. Only measured power can confirm it.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Share of samples in a window that must agree. The amdgpu reading is spiky (44.7 W then 6.9 W
/// one second apart near idle), so a single sample, or a few, must never decide anything.
const AGREEING_SHARE: f32 = 0.8;

/// Fewest samples a window may be judged on, so a slow sampling rate cannot decide on two readings.
const MIN_WINDOW_SAMPLES: usize = 5;

/// "Clearly above" a limit: 15% over it. Leaves room for sensor error and regulation overshoot,
/// and puts the mark for a 35 W peak limit at 40 W, below the draw seen when a cap was lost.
const EXCEEDED_RATIO: f32 = 1.15;

/// "Held at" the sustained limit: within 10% of it. Narrower than `EXCEEDED_RATIO`, so no reading
/// can count both for and against the limit.
const HELD_TOLERANCE: f32 = 0.10;

/// How long power must stay above the highest limit (normally FPPT) to call it ignored. No boost
/// is allowed up there, so this only has to outlast spikes. It is short because a laptop with a
/// lost cap reached 92°C in 7 seconds.
const PEAK_EXCEEDED_WINDOW_MS: u64 = 10_000;

/// How long power must stay above SPL, but within the boost limits, to call SPL ignored. Firmware
/// compares SPL with a slow moving average, so holding SPPT for minutes from a cool start is
/// legitimate. Ten minutes trades a slow verdict for not accusing a normal boost.
const SUSTAINED_EXCEEDED_WINDOW_MS: u64 = 600_000;

/// How long power must be held at SPL under load to call it confirmed. Long enough that a load
/// ramping up or down through the limit does not count.
const HELD_WINDOW_MS: u64 = 30_000;

/// CPU use that counts as a load wanting more power than the limit allows. Without this, a light
/// task that happens to draw about SPL would look like a working limit.
const LOADED_CPU_PCT: f32 = 80.0;

/// A longer silence between samples (suspend, stalled sampler) discards the evidence, because
/// firmware can drop limits across suspend. Samples carry wall-clock time so suspend is visible.
const MAX_SAMPLE_GAP_MS: u64 = 10_000;

/// How long readings may be missing before measurement counts as unavailable.
const MISSING_READING_GRACE_MS: u64 = 5_000;

/// CPU power limits as stored by `asusd`, in watts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuPowerLimits {
    /// Sustained limit (SPL, PL1).
    pub spl: i32,
    /// Short boost limit (SPPT, PL2).
    pub sppt: Option<i32>,
    /// Peak boost limit (FPPT, PL3).
    pub fppt: Option<i32>,
}

/// Everything that makes earlier evidence worthless when it changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowerLimitContext {
    /// `None` when no custom CPU limit is in use.
    pub limits: Option<CpuPowerLimits>,
    /// A limit was requested and `asusd` has not answered yet.
    pub request_pending: bool,
    pub profile: Option<u32>,
    pub ac_online: Option<bool>,
    /// Bumped on every limit or profile write, so rewriting the same value also starts over.
    pub epoch: u64,
}

/// One telemetry tick. `at_ms` is wall-clock time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PowerSample {
    pub at_ms: u64,
    pub package_watts: Option<f32>,
    pub cpu_usage_pct: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerLimitState {
    Requested,
    AcceptedByAsusd,
    ConfirmedByMeasurement,
    NotFollowed,
    MeasurementUnavailable,
}

impl PowerLimitState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Requested => "Requested",
            Self::AcceptedByAsusd => "Accepted by asusd",
            Self::ConfirmedByMeasurement => "Confirmed by measurement",
            Self::NotFollowed => "Not being followed",
            Self::MeasurementUnavailable => "Cannot be measured",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Requested => "Waiting for asusd to accept the limit",
            Self::AcceptedByAsusd => "Not yet confirmed. Needs a heavy CPU load to check",
            Self::ConfirmedByMeasurement => "Measured power held at the sustained limit under load",
            Self::NotFollowed => "Measured power stayed well above the limit",
            Self::MeasurementUnavailable => {
                "Accepted by asusd. CPU power cannot be read on this system"
            }
        }
    }
}

/// Collects power samples for the current limits and keeps the latest verdict until the limits,
/// profile or power source change.
#[derive(Debug, Default)]
pub struct PowerLimitMonitor {
    context: PowerLimitContext,
    samples: VecDeque<PowerSample>,
    verdict: Option<PowerLimitState>,
    last_seen_ms: Option<u64>,
    last_reading_ms: Option<u64>,
}

impl PowerLimitMonitor {
    /// Adds one tick and returns the current state, or `None` when no custom limit is in use.
    pub fn observe(
        &mut self,
        context: PowerLimitContext,
        sample: PowerSample,
    ) -> Option<PowerLimitState> {
        let now = sample.at_ms;
        let interrupted = self
            .last_seen_ms
            .is_some_and(|last| now < last || now - last > MAX_SAMPLE_GAP_MS);
        if context != self.context || interrupted {
            self.context = context;
            self.forget_evidence();
        }
        if interrupted {
            self.last_reading_ms = None;
        }
        self.last_seen_ms = Some(now);
        if sample.package_watts.is_some() {
            self.last_reading_ms = Some(now);
        }

        if context.request_pending {
            return Some(PowerLimitState::Requested);
        }
        let limits = context.limits?;
        if self
            .last_reading_ms
            .is_none_or(|last| now - last > MISSING_READING_GRACE_MS)
        {
            self.forget_evidence();
            return Some(PowerLimitState::MeasurementUnavailable);
        }
        if sample.package_watts.is_some() {
            self.samples.push_back(sample);
            self.judge(limits, now);
        }
        Some(self.verdict.unwrap_or(PowerLimitState::AcceptedByAsusd))
    }

    fn forget_evidence(&mut self) {
        self.samples.clear();
        self.verdict = None;
    }

    fn judge(&mut self, limits: CpuPowerLimits, now: u64) {
        let spl = limits.spl as f32;
        // Without FPPT the height of a legitimate boost is unknown, so only the slow check applies.
        let peak = limits
            .fppt
            .map(|fppt| fppt.max(limits.spl).max(limits.sppt.unwrap_or(0)) as f32);

        if peak.is_some_and(|w| self.stayed_above(w * EXCEEDED_RATIO, now, PEAK_EXCEEDED_WINDOW_MS))
        {
            self.verdict = Some(PowerLimitState::NotFollowed);
        } else if self.held_under_load(spl, now) {
            self.verdict = Some(PowerLimitState::ConfirmedByMeasurement);
            // A boost before this point was legitimate, so it must not count against the limit.
            self.keep_since(now.saturating_sub(HELD_WINDOW_MS));
        } else if self.stayed_above(spl * EXCEEDED_RATIO, now, SUSTAINED_EXCEEDED_WINDOW_MS) {
            self.verdict = Some(PowerLimitState::NotFollowed);
        }
        self.keep_since(now.saturating_sub(SUSTAINED_EXCEEDED_WINDOW_MS));
    }

    /// Most samples were above `watts`, and so was the average. The average keeps short rests
    /// between bursts from being ignored, since the firmware credits them too.
    fn stayed_above(&self, watts: f32, now: u64, window_ms: u64) -> bool {
        let Some(readings) = self.window(now, window_ms) else {
            return false;
        };
        let powers = || readings.iter().filter_map(|s| s.package_watts);
        let above = powers().filter(|w| *w > watts).count();
        let average = powers().sum::<f32>() / readings.len() as f32;
        agrees(above, readings.len()) && average > watts
    }

    /// Power sat at the sustained limit while the CPU was busy enough to want more.
    fn held_under_load(&self, spl: f32, now: u64) -> bool {
        self.window(now, HELD_WINDOW_MS).is_some_and(|readings| {
            let held = readings
                .iter()
                .filter(|s| {
                    s.cpu_usage_pct.is_some_and(|pct| pct >= LOADED_CPU_PCT)
                        && s.package_watts
                            .is_some_and(|w| (w - spl).abs() <= spl * HELD_TOLERANCE)
                })
                .count();
            agrees(held, readings.len())
        })
    }

    /// Samples from the last `window_ms`, once evidence reaches back that far.
    fn window(&self, now: u64, window_ms: u64) -> Option<Vec<&PowerSample>> {
        let start = now.saturating_sub(window_ms);
        self.samples.front().filter(|s| s.at_ms <= start)?;
        let readings: Vec<_> = self.samples.iter().filter(|s| s.at_ms >= start).collect();
        (readings.len() >= MIN_WINDOW_SAMPLES).then_some(readings)
    }

    /// Drops samples older than `start`, keeping one at or before it to show the window is covered.
    fn keep_since(&mut self, start: u64) {
        while self.samples.get(1).is_some_and(|s| s.at_ms <= start) {
            self.samples.pop_front();
        }
    }
}

fn agrees(matching: usize, total: usize) -> bool {
    matching as f32 >= total as f32 * AGREEING_SHARE
}

#[cfg(test)]
mod tests {
    use super::*;
    use PowerLimitState::*;

    /// The limits used on the FA507NU test laptop.
    const LIMITS: CpuPowerLimits = CpuPowerLimits {
        spl: 25,
        sppt: Some(35),
        fppt: Some(35),
    };

    struct Rig {
        monitor: PowerLimitMonitor,
        context: PowerLimitContext,
        now_ms: u64,
    }

    impl Rig {
        fn new(limits: CpuPowerLimits) -> Self {
            Self {
                monitor: PowerLimitMonitor::default(),
                context: PowerLimitContext {
                    limits: Some(limits),
                    profile: Some(0),
                    ac_online: Some(true),
                    ..Default::default()
                },
                now_ms: 1_000_000,
            }
        }

        fn tick(&mut self, watts: Option<f32>, cpu: Option<f32>) -> Option<PowerLimitState> {
            self.now_ms += 1_000;
            self.monitor.observe(
                self.context,
                PowerSample {
                    at_ms: self.now_ms,
                    package_watts: watts,
                    cpu_usage_pct: cpu,
                },
            )
        }

        fn run(&mut self, seconds: u32, watts: f32, cpu: f32) -> Option<PowerLimitState> {
            let mut state = None;
            for _ in 0..seconds {
                state = self.tick(Some(watts), Some(cpu));
            }
            state
        }
    }

    #[test]
    fn followed_limit_is_confirmed_only_after_a_held_load() {
        let mut rig = Rig::new(LIMITS);
        assert_eq!(rig.run(20, 25.0, 100.0), Some(AcceptedByAsusd));
        assert_eq!(rig.run(15, 24.6, 100.0), Some(ConfirmedByMeasurement));
        // The verdict survives the load ending.
        assert_eq!(rig.run(700, 7.0, 3.0), Some(ConfirmedByMeasurement));
    }

    #[test]
    fn ignored_limit_is_flagged_quickly_when_power_passes_every_limit() {
        let mut rig = Rig::new(LIMITS);
        rig.run(60, 7.0, 3.0);
        assert_eq!(rig.run(5, 62.0, 100.0), Some(AcceptedByAsusd));
        assert_eq!(rig.run(7, 62.0, 100.0), Some(NotFollowed));
        assert_eq!(rig.run(30, 7.0, 3.0), Some(NotFollowed));
        // Later evidence replaces the verdict.
        assert_eq!(rig.run(35, 25.0, 100.0), Some(ConfirmedByMeasurement));
        assert_eq!(rig.run(12, 62.0, 100.0), Some(NotFollowed));
    }

    #[test]
    fn short_boost_above_spl_is_normal_and_then_confirms() {
        let mut rig = Rig::new(LIMITS);
        rig.run(60, 7.0, 3.0);
        assert_eq!(rig.run(300, 35.5, 100.0), Some(AcceptedByAsusd));
        assert_eq!(rig.run(35, 25.2, 100.0), Some(ConfirmedByMeasurement));
        // The earlier boost must not turn into a complaint once the load ends.
        assert_eq!(rig.run(600, 8.0, 5.0), Some(ConfirmedByMeasurement));
    }

    #[test]
    fn holding_boost_power_far_beyond_a_boost_means_spl_is_ignored() {
        let mut rig = Rig::new(LIMITS);
        assert_eq!(rig.run(595, 35.0, 100.0), Some(AcceptedByAsusd));
        assert_eq!(rig.run(10, 35.0, 100.0), Some(NotFollowed));
    }

    #[test]
    fn bursty_load_averaging_below_spl_is_not_flagged() {
        let mut rig = Rig::new(LIMITS);
        for _ in 0..80 {
            rig.run(9, 29.0, 100.0);
            assert_eq!(rig.run(1, 5.0, 5.0), Some(AcceptedByAsusd));
            assert_eq!(rig.run(1, 5.0, 5.0), Some(AcceptedByAsusd));
        }
    }

    #[test]
    fn unknown_peak_limit_never_gives_the_quick_verdict() {
        let mut rig = Rig::new(CpuPowerLimits {
            fppt: None,
            ..LIMITS
        });
        assert_eq!(rig.run(60, 50.0, 100.0), Some(AcceptedByAsusd));
        assert_eq!(rig.run(545, 50.0, 100.0), Some(NotFollowed));
    }

    #[test]
    fn idle_with_sensor_spikes_stays_unconfirmed() {
        let mut rig = Rig::new(LIMITS);
        for _ in 0..200 {
            for watts in [44.7, 6.9, 7.5, 25.0] {
                assert_eq!(rig.tick(Some(watts), Some(4.0)), Some(AcceptedByAsusd));
            }
        }
    }

    #[test]
    fn draw_near_spl_without_cpu_load_is_not_proof() {
        let mut rig = Rig::new(LIMITS);
        assert_eq!(rig.run(120, 25.0, 30.0), Some(AcceptedByAsusd));
        for _ in 0..120 {
            assert_eq!(rig.tick(Some(25.0), None), Some(AcceptedByAsusd));
        }
    }

    #[test]
    fn missing_sensor_is_unavailable_but_one_missed_reading_is_not() {
        let mut rig = Rig::new(LIMITS);
        assert_eq!(rig.tick(None, Some(100.0)), Some(MeasurementUnavailable));
        assert_eq!(rig.run(35, 25.0, 100.0), Some(ConfirmedByMeasurement));
        assert_eq!(rig.tick(None, Some(100.0)), Some(ConfirmedByMeasurement));
        for _ in 0..6 {
            rig.tick(None, Some(100.0));
        }
        assert_eq!(rig.tick(None, Some(100.0)), Some(MeasurementUnavailable));
        assert_eq!(rig.run(1, 25.0, 100.0), Some(AcceptedByAsusd));
    }

    #[test]
    fn evidence_resets_on_limit_profile_power_source_or_rewrite() {
        let changes: [fn(&mut PowerLimitContext); 4] = [
            |c| c.limits = Some(CpuPowerLimits { spl: 26, ..LIMITS }),
            |c| c.profile = Some(1),
            |c| c.ac_online = Some(false),
            |c| c.epoch += 1,
        ];
        for change in changes {
            let mut rig = Rig::new(LIMITS);
            assert_eq!(rig.run(40, 25.0, 100.0), Some(ConfirmedByMeasurement));
            change(&mut rig.context);
            assert_eq!(rig.run(20, 25.0, 100.0), Some(AcceptedByAsusd));
            assert_eq!(rig.run(15, 25.0, 100.0), Some(ConfirmedByMeasurement));
        }
    }

    #[test]
    fn evidence_resets_after_suspend_or_a_clock_step_back() {
        for shift in [60_000_i64, -60_000] {
            let mut rig = Rig::new(LIMITS);
            assert_eq!(rig.run(40, 25.0, 100.0), Some(ConfirmedByMeasurement));
            rig.now_ms = rig.now_ms.checked_add_signed(shift).unwrap();
            assert_eq!(rig.run(1, 25.0, 100.0), Some(AcceptedByAsusd));
        }
    }

    #[test]
    fn requested_and_absent_limits() {
        let mut rig = Rig::new(LIMITS);
        rig.context.request_pending = true;
        assert_eq!(rig.run(60, 25.0, 100.0), Some(Requested));
        rig.context.request_pending = false;
        assert_eq!(rig.run(1, 25.0, 100.0), Some(AcceptedByAsusd));
        rig.context.limits = None;
        assert_eq!(rig.run(60, 25.0, 100.0), None);
    }

    #[test]
    fn only_the_measured_state_says_confirmed() {
        for state in [
            Requested,
            AcceptedByAsusd,
            NotFollowed,
            MeasurementUnavailable,
        ] {
            let text = format!("{} {}", state.label(), state.description()).to_lowercase();
            assert!(!text.replace("not yet confirmed", "").contains("confirmed"));
        }
    }

    /// A hidden window reads only the CPU temperature while cool, so the monitor gets nothing.
    #[test]
    fn a_stretch_of_hidden_cool_sampling_drops_the_verdict_without_reporting_a_fault() {
        for (watts, verdict) in [
            (25.0, PowerLimitState::ConfirmedByMeasurement),
            (50.0, PowerLimitState::NotFollowed),
        ] {
            let mut rig = Rig::new(LIMITS);
            assert_eq!(rig.run(40, watts, 90.0), Some(verdict));
            rig.now_ms += 600_000;
            assert_eq!(
                rig.tick(Some(8.0), Some(5.0)),
                Some(PowerLimitState::AcceptedByAsusd)
            );
        }
    }
}
