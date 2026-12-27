use super::*;
use std::process::{Child, Command, Stdio};

struct PrivateBus {
    child: Child,
    address: String,
    _directory: tempfile::TempDir,
}

impl PrivateBus {
    fn start() -> Self {
        use std::io::{BufRead, BufReader};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("bus");
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .arg(format!("--address=unix:path={}", socket.display()))
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is required for the isolated D-Bus test");
        let mut address = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        Self {
            child,
            address: address.trim().into(),
            _directory: directory,
        }
    }

    fn connection(&self) -> Builder<'_> {
        Builder::address(self.address.as_str())
            .unwrap()
            .method_timeout(Duration::from_secs(2))
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Platform {
    profile: u32,
    choices: Vec<u32>,
    enable_ppt_group: bool,
    limit: u8,
    requests: Vec<u8>,
    one_shot_calls: u32,
    fail_one_shot: bool,
    change_on_ac: bool,
    change_on_battery: bool,
    profile_on_ac: u32,
    profile_on_battery: u32,
    disable_nvidia_powerd_on_battery: bool,
    linked_epp: bool,
    ignore_automation_writes: bool,
    fail_automation_writes: bool,
    fail_automation_enable_writes: bool,
    fail_second_automation_target_write: bool,
    automation_target_writes: usize,
}

impl Platform {
    fn new(profile: u32, limit: u8) -> Self {
        Self {
            profile,
            choices: vec![0, 1, 3],
            enable_ppt_group: false,
            limit,
            requests: vec![],
            one_shot_calls: 0,
            fail_one_shot: false,
            change_on_ac: false,
            change_on_battery: false,
            profile_on_ac: 1,
            profile_on_battery: 3,
            disable_nvidia_powerd_on_battery: false,
            linked_epp: true,
            ignore_automation_writes: false,
            fail_automation_writes: false,
            fail_automation_enable_writes: false,
            fail_second_automation_target_write: false,
            automation_target_writes: 0,
        }
    }

    fn write_automation_bool(
        field: &mut bool,
        value: bool,
        ignore: bool,
        fail: bool,
    ) -> zbus::fdo::Result<()> {
        if fail {
            return Err(zbus::fdo::Error::Failed("automation write rejected".into()));
        }
        if !ignore {
            *field = value;
        }
        Ok(())
    }

    fn write_automation_u32(
        field: &mut u32,
        value: u32,
        ignore: bool,
        fail: bool,
    ) -> zbus::fdo::Result<()> {
        if fail {
            return Err(zbus::fdo::Error::Failed("automation write rejected".into()));
        }
        if !ignore {
            *field = value;
        }
        Ok(())
    }
}

#[zbus::interface(name = "xyz.ljones.Platform")]
impl Platform {
    #[zbus(property)]
    fn platform_profile(&self) -> u32 {
        self.profile
    }

    #[zbus(property)]
    fn enable_ppt_group(&self) -> bool {
        self.enable_ppt_group
    }

    #[zbus(property)]
    fn platform_profile_choices(&self) -> Vec<u32> {
        self.choices.clone()
    }

    #[zbus(property)]
    fn set_platform_profile(&mut self, requested: u32) {
        self.profile = requested;
    }

    #[zbus(property)]
    fn charge_control_end_threshold(&self) -> u8 {
        self.limit
    }

    #[zbus(property)]
    fn set_charge_control_end_threshold(&mut self, limit: u8) -> zbus::fdo::Result<()> {
        self.requests.push(limit);
        match limit {
            60 => Err(zbus::fdo::Error::Failed(
                "firmware refused threshold".into(),
            )),
            100 => Ok(()), // An acknowledgement alone must not count as a confirmed change.
            _ => {
                self.limit = limit;
                Ok(())
            }
        }
    }

    fn one_shot_full_charge(&mut self) -> zbus::fdo::Result<()> {
        if self.fail_one_shot {
            return Err(zbus::fdo::Error::Failed("one-shot rejected".into()));
        }
        self.one_shot_calls += 1;
        Ok(())
    }

    #[zbus(property)]
    fn change_platform_profile_on_ac(&self) -> bool {
        self.change_on_ac
    }

    #[zbus(property)]
    fn set_change_platform_profile_on_ac(&mut self, enabled: bool) -> zbus::fdo::Result<()> {
        Self::write_automation_bool(
            &mut self.change_on_ac,
            enabled,
            self.ignore_automation_writes,
            self.fail_automation_writes || self.fail_automation_enable_writes,
        )
    }

    #[zbus(property)]
    fn change_platform_profile_on_battery(&self) -> bool {
        self.change_on_battery
    }

    #[zbus(property)]
    fn set_change_platform_profile_on_battery(&mut self, enabled: bool) -> zbus::fdo::Result<()> {
        Self::write_automation_bool(
            &mut self.change_on_battery,
            enabled,
            self.ignore_automation_writes,
            self.fail_automation_writes || self.fail_automation_enable_writes,
        )
    }

    #[zbus(property)]
    fn platform_profile_on_ac(&self) -> u32 {
        self.profile_on_ac
    }

    #[zbus(property)]
    fn set_platform_profile_on_ac(&mut self, profile: u32) -> zbus::fdo::Result<()> {
        self.automation_target_writes += 1;
        if self.fail_second_automation_target_write && self.automation_target_writes >= 2 {
            return Err(zbus::fdo::Error::Failed("restore write rejected".into()));
        }
        Self::write_automation_u32(
            &mut self.profile_on_ac,
            profile,
            self.ignore_automation_writes,
            self.fail_automation_writes,
        )
    }

    #[zbus(property)]
    fn platform_profile_on_battery(&self) -> u32 {
        self.profile_on_battery
    }

    #[zbus(property)]
    fn set_platform_profile_on_battery(&mut self, profile: u32) -> zbus::fdo::Result<()> {
        self.automation_target_writes += 1;
        if self.fail_second_automation_target_write && self.automation_target_writes >= 2 {
            return Err(zbus::fdo::Error::Failed("restore write rejected".into()));
        }
        Self::write_automation_u32(
            &mut self.profile_on_battery,
            profile,
            self.ignore_automation_writes,
            self.fail_automation_writes,
        )
    }

    #[zbus(property)]
    fn disable_nvidia_powerd_on_battery(&self) -> bool {
        self.disable_nvidia_powerd_on_battery
    }

    #[zbus(property)]
    fn set_disable_nvidia_powerd_on_battery(&mut self, enabled: bool) -> zbus::fdo::Result<()> {
        Self::write_automation_bool(
            &mut self.disable_nvidia_powerd_on_battery,
            enabled,
            self.ignore_automation_writes,
            self.fail_automation_writes,
        )
    }

    #[zbus(property)]
    fn platform_profile_linked_epp(&self) -> bool {
        self.linked_epp
    }

    #[zbus(property)]
    fn set_platform_profile_linked_epp(&mut self, enabled: bool) -> zbus::fdo::Result<()> {
        Self::write_automation_bool(
            &mut self.linked_epp,
            enabled,
            self.ignore_automation_writes,
            self.fail_automation_writes,
        )
    }
}

struct Armoury {
    current: i32,
    min: i32,
    max: i32,
    default: i32,
    step: Option<i32>,
    possible_values: Option<Vec<i32>>,
    queued_gpu: i32,
    ignore_writes: bool,
    reject_writes: bool,
}

impl Armoury {
    fn gpu_stub() -> Self {
        Self {
            current: 0,
            min: 0,
            max: 1,
            default: 1,
            step: None,
            possible_values: Some(vec![0, 1]),
            queued_gpu: 1,
            ignore_writes: false,
            reject_writes: false,
        }
    }

    fn new(current: i32, min: i32, max: i32, default: i32) -> Self {
        Self {
            current,
            min,
            max,
            default,
            step: None,
            possible_values: None,
            queued_gpu: -1,
            ignore_writes: false,
            reject_writes: false,
        }
    }
}

#[zbus::interface(name = "xyz.ljones.AsusArmoury")]
impl Armoury {
    #[zbus(property)]
    fn queued_gpu_value(&self) -> i32 {
        self.queued_gpu
    }

    #[zbus(property)]
    fn possible_values(&self) -> Vec<i32> {
        self.possible_values
            .clone()
            .unwrap_or_else(|| (self.min..=self.max).collect())
    }

    #[zbus(property)]
    fn scalar_increment(&self) -> zbus::fdo::Result<i32> {
        self.step
            .ok_or_else(|| zbus::fdo::Error::UnknownProperty("ScalarIncrement".into()))
    }

    #[zbus(property)]
    fn current_value(&self) -> i32 {
        self.current
    }

    #[zbus(property)]
    fn set_current_value(&mut self, value: i32) -> zbus::fdo::Result<()> {
        if self.reject_writes {
            return Err(zbus::fdo::Error::Failed("armoury write rejected".into()));
        }
        if !self.ignore_writes {
            if self.queued_gpu >= 0 && value == self.current {
                self.queued_gpu = -1;
            } else {
                self.current = value;
            }
        }
        Ok(())
    }

    #[zbus(property)]
    fn min_value(&self) -> i32 {
        self.min
    }

    #[zbus(property)]
    fn max_value(&self) -> i32 {
        self.max
    }

    #[zbus(property)]
    fn default_value(&self) -> i32 {
        self.default
    }
}

struct Keyboard {
    requests: Vec<&'static str>,
    effect: AuraModeDataRaw,
}

#[zbus::interface(name = "xyz.ljones.Aura")]
impl Keyboard {
    #[zbus(property)]
    fn brightness(&self) -> u32 {
        1
    }

    #[zbus(property)]
    fn set_brightness(&mut self, _level: u32) {
        self.requests.push("brightness");
    }

    #[zbus(property)]
    fn supported_brightness(&self) -> Vec<u32> {
        vec![0, 1]
    }

    #[zbus(property)]
    fn led_mode(&self) -> u32 {
        self.effect.0
    }

    #[zbus(property)]
    fn set_led_mode(&mut self, _mode: u32) {
        self.requests.push("mode");
    }

    #[zbus(property)]
    fn supported_basic_modes(&self) -> Vec<u32> {
        vec![0, 1]
    }

    #[zbus(property)]
    fn led_mode_data(&self) -> AuraModeDataRaw {
        self.effect.clone()
    }

    #[zbus(property)]
    fn set_led_mode_data(&mut self, effect: AuraModeDataRaw) {
        self.requests.push("effect");
        self.effect = effect;
    }
}

#[test]
fn writes_require_support_and_confirmation_on_a_private_bus() {
    let bus = PrivateBus::start();
    let keyboard = "/xyz/ljones/aura/test_keyboard";
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at("/", zbus::fdo::ObjectManager)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(3, 75))
        .unwrap()
        .serve_at("/xyz/ljones/asus_armoury/dgpu_disable", Armoury::gpu_stub())
        .unwrap()
        .serve_at("/xyz/ljones/asus_armoury/gpu_mux_mode", Armoury::gpu_stub())
        .unwrap()
        .serve_at(
            keyboard,
            Keyboard {
                requests: vec![],
                effect: (1, 0, (0, 0, 0), (0, 0, 0), "Med".into(), "Right".into()),
            },
        )
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    assert_eq!(client.get_active_profile().unwrap(), Profile::LowPower);
    assert!(client.set_profile(4).is_err());
    client.set_profile(2).unwrap();
    assert_eq!(client.get_active_profile().unwrap(), Profile::LowPower);
    client.set_profile(0).unwrap();
    assert_eq!(client.get_active_profile().unwrap(), Profile::Balanced);
    assert_eq!(
        client.graphics_summary().unwrap(),
        "Change queued by asusd for shutdown"
    );
    assert_eq!(client.get_charge_limit().unwrap(), 75);
    assert!(client.set_charge_limit(101).is_err());
    assert!(client
        .set_charge_limit(60)
        .unwrap_err()
        .to_string()
        .contains("firmware refused"));
    assert!(client
        .set_charge_limit(100)
        .unwrap_err()
        .to_string()
        .contains("readback"));
    assert_eq!(client.get_charge_limit().unwrap(), 75);
    client.set_charge_limit(80).unwrap();
    client.set_charge_limit(80).unwrap();
    assert_eq!(client.get_charge_limit().unwrap(), 80);

    assert_eq!(client.keyboard_state().unwrap().mode, 1);
    assert!(client.set_kbd_brightness(3).is_err());
    assert!(client.set_aura_mode(10).is_err());
    client.set_aura_color((1, 2, 3)).unwrap();
    let keyboard_state = client.keyboard_state().unwrap();
    assert_eq!(keyboard_state.mode, 0);
    assert_eq!(keyboard_state.static_color, Some((1, 2, 3)));

    let platform = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(platform.get().requests, vec![60, 100, 80]);
    let keyboard = server
        .object_server()
        .interface::<_, Keyboard>(keyboard)
        .unwrap();
    assert_eq!(keyboard.get().requests, vec!["effect"]);
}

#[test]
fn gpu_changes_only_touch_one_attribute_and_require_hybrid_between_extremes() {
    assert_eq!(gpu_transition(1, 0).unwrap(), ("dgpu_disable", 1));
    assert_eq!(gpu_transition(0, 1).unwrap(), ("dgpu_disable", 0));
    assert_eq!(gpu_transition(1, 2).unwrap(), ("gpu_mux_mode", 0));
    assert!(gpu_transition(0, 2).is_err());
    assert!(gpu_transition(2, 0).is_err());
}

#[test]
fn responsive_preset_is_ordered_and_reaches_full_duty() {
    let saved = (
        "CPU".into(),
        (5, 22, 38, 45, 56, 63, 81, 94),
        (45, 49, 54, 68, 74, 79, 84, 89),
        false,
    );
    let curve = responsive_curve(&saved).unwrap();
    let pwm = points(curve.1);
    assert!(pwm.is_sorted());
    assert!(pwm[3] >= 72);
    assert!(pwm[4] >= 115);
    assert_eq!(pwm[7], 255);
    assert!(!curve.3, "stage both curves before enabling either");
}

#[test]
fn responsive_preset_is_idempotent() {
    let saved = (
        "CPU".into(),
        (26, 38, 52, 72, 115, 155, 224, 255),
        (40, 50, 55, 60, 65, 70, 80, 88),
        false,
    );
    let once = responsive_curve(&saved).unwrap();
    let mut current = once.clone();
    for _ in 0..100 {
        current = responsive_curve(&current).unwrap();
    }
    assert_eq!(
        current, once,
        "reapplying the preset must not ratchet duty up"
    );
    assert_eq!(points(once.1), [26, 38, 52, 72, 115, 155, 224, 255]);
}

#[test]
fn responsive_preset_is_idempotent_for_arbitrary_saved_curves() {
    let saved = (
        "GPU".into(),
        (5, 22, 38, 45, 56, 63, 81, 94),
        (45, 49, 54, 68, 74, 79, 84, 89),
        false,
    );
    let once = responsive_curve(&saved).unwrap();
    assert_eq!(responsive_curve(&once).unwrap(), once);
}

#[test]
fn responsive_preset_keeps_higher_saved_duty_at_same_temperature() {
    let saved = (
        "CPU".into(),
        (100, 100, 100, 100, 120, 160, 230, 255),
        (40, 50, 55, 60, 65, 70, 80, 88),
        false,
    );
    let pwm = points(responsive_curve(&saved).unwrap().1);
    assert_eq!(pwm, [100, 100, 100, 100, 120, 160, 230, 255]);
}

#[test]
fn disable_and_reenable_responsive_preset_produces_identical_curve() {
    let bus = PrivateBus::start();
    let curves: Vec<FanCurveRaw> = vec![
        (
            "CPU".into(),
            (5, 22, 38, 45, 56, 63, 81, 94),
            (45, 49, 54, 68, 74, 79, 84, 89),
            false,
        ),
        (
            "GPU".into(),
            (40, 50, 60, 72, 120, 160, 224, 255),
            (40, 50, 55, 60, 65, 70, 80, 88),
            false,
        ),
    ];
    let _server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, FanService::new(curves))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };
    client.set_responsive_fans_with(0, true, mode).unwrap();
    let first = client.get_fan_curves(0).unwrap();
    // CPU and GPU curves retain independent shapes above the preset floor.
    assert_ne!(first[0].pwm, first[1].pwm);
    client.set_responsive_fans_with(0, false, mode).unwrap();
    client.set_responsive_fans_with(0, true, mode).unwrap();
    let second = client.get_fan_curves(0).unwrap();
    assert_eq!(second, first);
}

#[test]
fn profile_switch_and_return_keeps_profile_specific_curve() {
    let cpu = (
        "CPU".into(),
        (10, 22, 38, 52, 90, 140, 200, 240),
        (40, 50, 55, 60, 65, 70, 80, 88),
        false,
    );
    let balanced_once = responsive_curve(&cpu).unwrap();
    let quiet_cpu = (
        "CPU".into(),
        (45, 55, 70, 90, 125, 165, 224, 255),
        (40, 50, 55, 60, 65, 70, 80, 88),
        false,
    );
    let quiet_once = responsive_curve(&quiet_cpu).unwrap();
    assert_ne!(balanced_once.1, quiet_once.1);
    assert_eq!(responsive_curve(&balanced_once).unwrap(), balanced_once);
}

#[test]
fn named_development_fan_presets_pass_validation_and_apply_atomically() {
    for preset in [
        FanPresetKind::BalancedDev,
        FanPresetKind::QuietBattery,
        FanPresetKind::HeavyDev,
    ] {
        let curves = preset.curves(true);
        validate_fan_curves(&curves).unwrap();
        validate_hot_fan_duty(&curves).unwrap();
        assert_eq!(match_named_fan_preset(&curves), Some(preset));
    }

    let bus = PrivateBus::start();
    let initial: Vec<FanCurveRaw> = ["CPU", "GPU"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (5, 22, 38, 45, 56, 63, 81, 94),
                (45, 49, 54, 68, 74, 79, 84, 89),
                false,
            )
        })
        .collect();
    let _server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, FanService::new(initial))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };
    let applied = client
        .apply_named_fan_preset_with(0, FanPresetKind::BalancedDev, mode)
        .unwrap();
    assert_eq!(
        match_named_fan_preset(&applied),
        Some(FanPresetKind::BalancedDev)
    );
    assert!(applied.iter().all(|c| c.enabled));
}

struct FanService {
    curves: Vec<FanCurveRaw>,
    default_curves: Vec<FanCurveRaw>,
    fail_next_gpu_write: bool,
    fail_recovery_curve_write: bool,
    fail_enable: bool,
    ignore_enable: bool,
    ignore_curve_writes: bool,
    fail_reset: bool,
    reset_calls: Vec<u32>,
    write_calls: usize,
    call_log: Vec<String>,
    reject_curve_when_enabled: bool,
}

impl FanService {
    fn new(curves: Vec<FanCurveRaw>) -> Self {
        Self {
            default_curves: curves.clone(),
            curves,
            fail_next_gpu_write: false,
            fail_recovery_curve_write: false,
            fail_enable: false,
            ignore_enable: false,
            ignore_curve_writes: false,
            fail_reset: false,
            reset_calls: vec![],
            write_calls: 0,
            call_log: vec![],
            reject_curve_when_enabled: false,
        }
    }
}

#[zbus::interface(name = "xyz.ljones.FanCurves")]
impl FanService {
    fn fan_curve_data(&self, _profile: u32) -> Vec<FanCurveRaw> {
        self.curves.clone()
    }

    fn set_fan_curve(&mut self, profile: u32, curve: FanCurveRaw) -> zbus::fdo::Result<()> {
        self.write_calls += 1;
        self.call_log
            .push(format!("SetFanCurve({profile},{},{})", curve.0, curve.3));
        if self.reject_curve_when_enabled && self.curves.iter().any(|curve| curve.3) {
            return Err(zbus::fdo::Error::Failed(
                "staged while custom mode active".into(),
            ));
        }
        if self.fail_recovery_curve_write && curve.1 == self.default_curves[0].1 {
            return Err(zbus::fdo::Error::Failed("recovery curve rejected".into()));
        }
        if curve.0 == "GPU" && self.fail_next_gpu_write {
            self.fail_next_gpu_write = false;
            return Err(zbus::fdo::Error::Failed("GPU curve rejected".into()));
        }
        let saved = self
            .curves
            .iter_mut()
            .find(|c| c.0 == curve.0)
            .ok_or_else(|| zbus::fdo::Error::Failed("Unknown fan".into()))?;
        if !self.ignore_curve_writes {
            *saved = curve;
        }
        Ok(())
    }

    fn set_fan_curves_enabled(&mut self, profile: u32, enabled: bool) -> zbus::fdo::Result<()> {
        self.write_calls += 1;
        self.call_log
            .push(format!("SetFanCurvesEnabled({profile},{enabled})"));
        if self.fail_enable {
            return Err(zbus::fdo::Error::Failed("fan enable rejected".into()));
        }
        if !self.ignore_enable {
            self.curves.iter_mut().for_each(|c| c.3 = enabled);
        }
        Ok(())
    }

    fn set_curves_to_defaults(&mut self, profile: u32) -> zbus::fdo::Result<()> {
        self.call_log
            .push(format!("SetCurvesToDefaults({profile})"));
        if self.fail_reset {
            return Err(zbus::fdo::Error::Failed("fan reset rejected".into()));
        }
        self.reset_calls.push(profile);
        for (current, default) in self.curves.iter_mut().zip(self.default_curves.iter()) {
            // Preserve `enabled` here so tests prove SetFanCurvesEnabled(profile, false) also ran.
            current.1 = default.1;
            current.2 = default.2;
        }
        Ok(())
    }
}

#[test]
fn unsupported_three_fan_layout_is_rejected_before_any_write() {
    let bus = PrivateBus::start();
    let original: Vec<FanCurveRaw> = ["CPU", "GPU", "MID"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (10, 25, 40, 60, 85, 120, 170, 220),
                (45, 50, 55, 65, 72, 80, 86, 92),
                false,
            )
        })
        .collect();
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, FanService::new(original.clone()))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let mut requested = client.get_fan_curves(0).unwrap();
    requested[0].pwm[3] += 1;
    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };
    assert!(client
        .set_custom_fan_curves_with(0, &requested, mode)
        .is_err());
    assert_eq!(client.fan_curves(0).unwrap(), original);
    let fan_iface = server
        .object_server()
        .interface::<_, FanService>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(fan_iface.get().write_calls, 0);
}

#[test]
fn mixed_fan_enable_states_are_rejected_before_any_write() {
    let bus = PrivateBus::start();
    let mut original: Vec<FanCurveRaw> = ["CPU", "GPU"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (10, 25, 40, 60, 85, 120, 170, 220),
                (45, 50, 55, 65, 72, 80, 86, 92),
                false,
            )
        })
        .collect();
    original[0].3 = true;
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, FanService::new(original.clone()))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let mut requested = client.get_fan_curves(0).unwrap();
    requested[0].pwm[3] += 1;
    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };
    assert!(client
        .set_custom_fan_curves_with(0, &requested, mode)
        .is_err());
    assert_eq!(client.fan_curves(0).unwrap(), original);
    let fan_iface = server
        .object_server()
        .interface::<_, FanService>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(fan_iface.get().write_calls, 0);
}

#[test]
fn active_curves_are_disabled_before_staging() {
    let bus = PrivateBus::start();
    let mut original: Vec<FanCurveRaw> = ["CPU", "GPU"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (10, 25, 40, 60, 85, 224, 245, 255),
                (45, 50, 55, 65, 72, 80, 86, 88),
                false,
            )
        })
        .collect();
    original.iter_mut().for_each(|curve| curve.3 = true);
    let mut fan_service = FanService::new(original.clone());
    fan_service.reject_curve_when_enabled = true;
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, fan_service)
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let mut requested = client.get_fan_curves(0).unwrap();
    requested[0].pwm[3] += 1;
    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };
    client
        .set_custom_fan_curves_with(0, &requested, mode)
        .unwrap();
    let saved = client.get_fan_curves(0).unwrap();
    assert!(saved.iter().all(|curve| curve.enabled));
    assert_eq!(saved[0].pwm[3], requested[0].pwm[3]);
    let fan_iface = server
        .object_server()
        .interface::<_, FanService>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(fan_iface.get().write_calls, 4);
}

#[test]
fn profile_change_before_fan_staging_causes_zero_writes() {
    let bus = PrivateBus::start();
    let original: Vec<FanCurveRaw> = ["CPU", "GPU"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (10, 25, 40, 60, 85, 224, 245, 255),
                (45, 50, 55, 65, 72, 80, 86, 88),
                false,
            )
        })
        .collect();
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, FanService::new(original.clone()))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let mut requested = client.get_fan_curves(0).unwrap();
    requested[0].pwm[3] += 1;
    let platform_iface = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    let mode = || {
        platform_iface.get_mut().profile = 1;
        Ok([2, 2])
    };
    assert!(client
        .set_custom_fan_curves_with(0, &requested, mode)
        .is_err());
    assert_eq!(client.fan_curves(0).unwrap(), original);
    let fan_iface = server
        .object_server()
        .interface::<_, FanService>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(fan_iface.get().write_calls, 0);
}

#[test]
fn profile_change_during_recovery_is_reported_unknown() {
    let bus = PrivateBus::start();
    let original: Vec<FanCurveRaw> = ["CPU", "GPU"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (10, 25, 40, 60, 85, 224, 245, 255),
                (45, 50, 55, 65, 72, 80, 86, 88),
                false,
            )
        })
        .collect();
    let mut fan_service = FanService::new(original.clone());
    fan_service.fail_next_gpu_write = true;
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, fan_service)
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let mut requested = client.get_fan_curves(0).unwrap();
    requested[0].pwm[3] += 1;
    let platform_iface = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    let reads = std::cell::Cell::new(0);
    let mode = || {
        reads.set(reads.get() + 1);
        if reads.get() == 3 {
            platform_iface.get_mut().profile = 1;
        }
        Ok([2, 2])
    };
    let error = client
        .set_custom_fan_curves_with(0, &requested, mode)
        .unwrap_err();
    assert!(error.to_string().contains("unknown"));
    let fan_iface = server
        .object_server()
        .interface::<_, FanService>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(fan_iface.get().write_calls, 5);
}

#[test]
fn second_fan_failure_restores_the_previous_curves() {
    let bus = PrivateBus::start();
    let curves: Vec<FanCurveRaw> = ["CPU", "GPU"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (5, 22, 38, 45, 56, 63, 81, 94),
                (45, 49, 54, 68, 74, 79, 84, 89),
                false,
            )
        })
        .collect();
    let mut fan_service = FanService::new(curves.clone());
    fan_service.fail_next_gpu_write = true;
    let _server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, fan_service)
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let err = client
        .set_responsive_fans_with(0, true, || Ok([2, 2]))
        .unwrap_err();
    assert!(err.to_string().contains("GPU curve rejected"));
    assert_eq!(client.fan_curves(0).unwrap(), curves);
    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };
    client.set_responsive_fans_with(0, true, mode).unwrap();
    assert!(client.active_custom_fans().unwrap());
    client.set_responsive_fans_with(0, false, mode).unwrap();
    assert!(!client.active_custom_fans().unwrap());
}

#[test]
fn next_cycle_profile_follows_supported_profiles_and_low_power_fallback() {
    assert_eq!(next_cycle_profile(2, &[0, 1, 2]).unwrap(), 0);
    assert_eq!(next_cycle_profile(0, &[0, 1, 2]).unwrap(), 1);
    assert_eq!(next_cycle_profile(1, &[0, 1, 2]).unwrap(), 2);
    assert_eq!(next_cycle_profile(3, &[0, 1, 3]).unwrap(), 0);
    assert_eq!(next_cycle_profile(1, &[0, 1, 3]).unwrap(), 3);
    assert!(next_cycle_profile(0, &[]).is_err());
}

#[test]
fn cycle_profile_advances_and_confirms_on_private_bus() {
    let bus = PrivateBus::start();
    let mut platform = Platform::new(2, 75);
    platform.choices = vec![0, 1, 2];
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, platform)
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    assert_eq!(client.cycle_profile().unwrap(), Profile::Balanced);
    assert_eq!(client.cycle_profile().unwrap(), Profile::Performance);
    assert_eq!(client.cycle_profile().unwrap(), Profile::Quiet);

    let iface = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    {
        let mut p = iface.get_mut();
        p.choices = vec![0, 1, 3];
        p.profile = 3;
    }
    assert_eq!(client.cycle_profile().unwrap(), Profile::Balanced);
    assert_eq!(client.cycle_profile().unwrap(), Profile::Performance);
    assert_eq!(client.cycle_profile().unwrap(), Profile::LowPower);
}

#[test]
fn one_shot_full_charge_invokes_dbus_and_surfaces_errors() {
    let bus = PrivateBus::start();
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 80))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    client.one_shot_full_charge().unwrap();
    let platform = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(platform.get().one_shot_calls, 1);

    platform.get_mut().fail_one_shot = true;
    let err = client.one_shot_full_charge().unwrap_err();
    assert!(err.to_string().contains("one-shot rejected"));
}

#[test]
fn platform_automation_reads_validates_profiles_and_confirms_readback() {
    let bus = PrivateBus::start();
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 80))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    assert_eq!(
        client.platform_automation_state().unwrap(),
        PlatformAutomationState {
            change_on_ac: false,
            change_on_battery: false,
            profile_on_ac: 1,
            profile_on_battery: 3,
            disable_nvidia_powerd_on_battery: false,
            linked_epp: true,
        }
    );

    client.set_change_profile_on_ac(true).unwrap();
    client.set_change_profile_on_battery(true).unwrap();
    client.set_disable_nvidia_powerd_on_battery(true).unwrap();
    client.set_platform_profile_linked_epp(false).unwrap();
    // With choices [0, 1, 3], Quiet (2) maps to LowPower (3) just like set_profile.
    client.set_profile_on_ac(2).unwrap();
    client.set_profile_on_battery(0).unwrap();

    assert_eq!(
        client.platform_automation_state().unwrap(),
        PlatformAutomationState {
            change_on_ac: true,
            change_on_battery: true,
            profile_on_ac: 3,
            profile_on_battery: 0,
            disable_nvidia_powerd_on_battery: true,
            linked_epp: false,
        }
    );

    assert!(client.set_profile_on_ac(4).is_err());
    assert!(client.set_profile_on_battery(99).is_err());

    let platform = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    platform.get_mut().choices = vec![0, 1, 2];
    assert!(client.set_profile_on_ac(3).is_err());
    client.set_profile_on_ac(2).unwrap();
    assert_eq!(client.platform_automation_state().unwrap().profile_on_ac, 2);

    platform.get_mut().ignore_automation_writes = true;
    assert!(client
        .set_change_profile_on_ac(false)
        .unwrap_err()
        .to_string()
        .contains("readback"));
    assert!(client
        .set_change_profile_on_battery(false)
        .unwrap_err()
        .to_string()
        .contains("readback"));
    assert!(client
        .set_profile_on_ac(0)
        .unwrap_err()
        .to_string()
        .contains("readback"));
    assert!(client
        .set_profile_on_battery(1)
        .unwrap_err()
        .to_string()
        .contains("readback"));
    assert!(client
        .set_disable_nvidia_powerd_on_battery(false)
        .unwrap_err()
        .to_string()
        .contains("readback"));
    assert!(client
        .set_platform_profile_linked_epp(true)
        .unwrap_err()
        .to_string()
        .contains("readback"));

    platform.get_mut().ignore_automation_writes = false;
    platform.get_mut().fail_automation_writes = true;
    assert!(client
        .set_profile_on_battery(1)
        .unwrap_err()
        .to_string()
        .contains("automation write rejected"));
}

#[test]
fn extended_armoury_tdp_and_boost_enforce_bounds_ppt_fans_and_missing_objects() {
    let bus = PrivateBus::start();
    let mut platform = Platform::new(1, 80);
    platform.enable_ppt_group = false;

    // MaxValue exceeds DefaultValue intentionally to verify bounds cap at DefaultValue.
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, platform)
        .unwrap()
        .serve_at(
            "/xyz/ljones/asus_armoury/ppt_pl2_sppt",
            Armoury::new(75, 35, 115, 80),
        )
        .unwrap()
        .serve_at(
            "/xyz/ljones/asus_armoury/ppt_pl3_fppt",
            Armoury::new(80, 35, 90, 80),
        )
        .unwrap()
        .serve_at(
            "/xyz/ljones/asus_armoury/nv_dynamic_boost",
            Armoury::new(20, 5, 30, 25),
        )
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    assert_eq!(client.get_sppt_limit().unwrap(), 75);
    assert_eq!(client.get_fppt_limit().unwrap(), 80);
    assert_eq!(client.get_nv_dynamic_boost().unwrap(), 20);
    assert_eq!(client.tuning_bounds("ppt_pl2_sppt").unwrap(), (35, 80));
    assert_eq!(client.tuning_bounds("ppt_pl3_fppt").unwrap(), (35, 80));
    assert_eq!(client.tuning_bounds("nv_dynamic_boost").unwrap(), (5, 25));

    // NVIDIA Dynamic Boost works independently of CPU PPT enablement, but stays capped at DefaultValue.
    assert!(client.set_nv_dynamic_boost(4).is_err());
    assert!(client.set_nv_dynamic_boost(26).is_err());
    client.set_nv_dynamic_boost(25).unwrap();
    assert_eq!(client.get_nv_dynamic_boost().unwrap(), 25);

    // SPPT/FPPT must reject while EnablePptGroup is false or fan modes are not [1, 1].
    assert!(client
        .set_sppt_limit(60)
        .unwrap_err()
        .to_string()
        .contains("Enable CPU tuning"));
    assert!(client
        .set_fppt_limit(60)
        .unwrap_err()
        .to_string()
        .contains("Enable CPU tuning"));
    let err = client
        .set_ppt_armoury_with(
            "ppt_pl2_sppt",
            60,
            TuningContext::default(),
            || Ok([1, 1]),
            || None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("Enable CPU tuning"));
    assert_eq!(client.get_sppt_limit().unwrap(), 75);

    let platform_iface = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    platform_iface.get_mut().enable_ppt_group = true;

    let err = client
        .set_ppt_armoury_with(
            "ppt_pl2_sppt",
            60,
            TuningContext::default(),
            || Ok([2, 2]),
            || None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("readback"));
    assert!(client
        .set_ppt_armoury_with(
            "ppt_pl3_fppt",
            60,
            TuningContext::default(),
            || Ok([1, 2]),
            || None,
        )
        .is_err());
    assert_eq!(client.get_sppt_limit().unwrap(), 75);

    // Reject out-of-range values (< MinValue or > DefaultValue even when <= MaxValue).
    assert!(client
        .set_ppt_armoury_with(
            "ppt_pl2_sppt",
            34,
            TuningContext::default(),
            || Ok([1, 1]),
            || None,
        )
        .is_err());
    assert!(client
        .set_ppt_armoury_with(
            "ppt_pl2_sppt",
            81,
            TuningContext::default(),
            || Ok([1, 1]),
            || None,
        )
        .is_err());
    assert!(client
        .set_ppt_armoury_with(
            "ppt_pl3_fppt",
            85,
            TuningContext::default(),
            || Ok([1, 1]),
            || None,
        )
        .is_err());

    client
        .set_ppt_armoury_with(
            "ppt_pl2_sppt",
            60,
            TuningContext::default(),
            || Ok([1, 1]),
            || None,
        )
        .unwrap();
    client
        .set_ppt_armoury_with(
            "ppt_pl3_fppt",
            65,
            TuningContext::default(),
            || Ok([1, 1]),
            || None,
        )
        .unwrap();
    assert_eq!(client.get_sppt_limit().unwrap(), 60);
    assert_eq!(client.get_fppt_limit().unwrap(), 65);

    // Readback mismatch & invalid bounds checks.
    let sppt_iface = server
        .object_server()
        .interface::<_, Armoury>("/xyz/ljones/asus_armoury/ppt_pl2_sppt")
        .unwrap();
    sppt_iface.get_mut().ignore_writes = true;
    assert!(client
        .set_ppt_armoury_with(
            "ppt_pl2_sppt",
            50,
            TuningContext::default(),
            || Ok([1, 1]),
            || None,
        )
        .unwrap_err()
        .to_string()
        .contains("readback"));
    sppt_iface.get_mut().ignore_writes = false;
    sppt_iface.get_mut().default = 20; // default < min
    assert!(client
        .tuning_bounds("ppt_pl2_sppt")
        .unwrap_err()
        .to_string()
        .contains("usable tuning range"));

    // Missing attribute object on another laptop model returns a clear user error.
    let missing_err = client.tuning_bounds("ppt_pl1_spl").unwrap_err();
    let msg = missing_err.to_string();
    assert!(msg.contains("ppt_pl1_spl") && msg.contains("unavailable on this device"));
    let missing_get = client.get_spl_limit().unwrap_err();
    assert!(missing_get
        .to_string()
        .contains("unavailable on this device"));
    let missing_set = client.set_bounded_armoury("missing_attr", 10).unwrap_err();
    assert!(missing_set.to_string().contains("missing_attr"));
}

#[test]
fn validate_fan_curves_rejects_invalid_inputs_and_accepts_valid_monotonic_curves() {
    let valid = vec![
        FanCurveProfile {
            fan_name: "CPU".into(),
            pwm: [20, 20, 45, 70, 110, 160, 220, 255],
            temp: [40, 50, 50, 65, 75, 85, 95, 110],
            enabled: false,
        },
        FanCurveProfile {
            fan_name: "GPU".into(),
            pwm: [0, 25, 50, 80, 120, 170, 210, 255],
            temp: [45, 52, 58, 64, 72, 80, 88, 96],
            enabled: true,
        },
    ];
    assert!(validate_fan_curves(&valid).is_ok());

    assert!(validate_fan_curves(&[]).is_err());

    let mut empty_name = valid.clone();
    empty_name[0].fan_name = "  ".into();
    assert!(validate_fan_curves(&empty_name).is_err());

    let mut duplicate = valid.clone();
    duplicate[1].fan_name = "CPU".into();
    assert!(validate_fan_curves(&duplicate).is_err());

    let mut bad_pwm = valid.clone();
    bad_pwm[0].pwm[3] = 40; // < pwm[2] = 45
    assert!(validate_fan_curves(&bad_pwm).is_err());

    let mut bad_temp_order = valid.clone();
    bad_temp_order[1].temp[4] = 60; // < temp[3] = 64
    assert!(validate_fan_curves(&bad_temp_order).is_err());

    let mut over_temp = valid.clone();
    over_temp[0].temp[7] = 111;
    assert!(validate_fan_curves(&over_temp).is_err());
}

#[test]
fn custom_fan_curves_apply_atomically_roll_back_on_failure_and_reset_to_defaults() {
    let bus = PrivateBus::start();
    let defaults: Vec<FanCurveRaw> = ["CPU", "GPU"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (10, 25, 40, 60, 85, 120, 170, 220),
                (45, 50, 55, 65, 72, 80, 86, 92),
                false,
            )
        })
        .collect();
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 80))
        .unwrap()
        .serve_at(PLATFORM_PATH, FanService::new(defaults.clone()))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    assert!(client.get_fan_curves(4).is_err());
    let initial = client.get_fan_curves(0).unwrap();
    assert_eq!(initial.len(), 2);
    assert_eq!(initial[0].fan_name, "CPU");
    assert!(!initial[0].enabled);

    let custom = vec![
        FanCurveProfile {
            fan_name: "GPU".into(), // Intentionally reordered vs saved ["CPU", "GPU"]
            pwm: [15, 35, 55, 85, 125, 224, 240, 255],
            temp: [42, 48, 55, 62, 70, 78, 85, 88],
            enabled: false,
        },
        FanCurveProfile {
            fan_name: "CPU".into(),
            pwm: [20, 40, 65, 95, 135, 224, 240, 255],
            temp: [40, 48, 56, 64, 72, 80, 85, 88],
            enabled: false,
        },
    ];

    // Wrong profile, missing fan, and mismatched kernel modes must reject before writing.
    assert!(client
        .set_custom_fan_curves_with(1, &custom, || Ok([2, 2]))
        .is_err());
    assert!(client
        .set_custom_fan_curves_with(0, &custom[..1], || Ok([2, 2]))
        .is_err());
    assert!(client
        .set_custom_fan_curves_with(0, &custom, || Ok([1, 1]))
        .is_err());
    assert_eq!(client.fan_curves(0).unwrap(), defaults);

    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };

    // Enable custom curves from automatic cooling ([2, 2] -> [1, 1]).
    client.set_custom_fan_curves_with(0, &custom, mode).unwrap();
    let active = client.get_fan_curves(0).unwrap();
    assert!(active.iter().all(|c| c.enabled));
    assert_eq!(active[0].pwm, custom[1].pwm);
    assert_eq!(active[1].pwm, custom[0].pwm);

    // Updating an already-active custom curve ([1, 1]) succeeds as well.
    let mut updated = custom.clone();
    updated[1].pwm[3] = 105;
    client
        .set_custom_fan_curves_with(0, &updated, mode)
        .unwrap();
    assert_eq!(client.get_fan_curves(0).unwrap()[0].pwm[3], 105);

    // Block fan changes while CPU PPT tuning is active.
    let platform_iface = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    platform_iface.get_mut().enable_ppt_group = true;
    assert!(client
        .set_custom_fan_curves_with(0, &custom, mode)
        .unwrap_err()
        .to_string()
        .contains("Restore default CPU limits"));
    assert!(client
        .reset_fan_curves_to_defaults_with(0, mode)
        .unwrap_err()
        .to_string()
        .contains("Restore default CPU limits"));
    // Reset may switch profiles internally; reject an inactive target before writing.
    assert!(client
        .reset_fan_curves_to_defaults_with(1, || Ok([1, 1]))
        .is_err());
    platform_iface.get_mut().enable_ppt_group = false;

    // Resetting active profile calls SetCurvesToDefaults + SetFanCurvesEnabled(false) and confirms [2, 2].
    client.reset_fan_curves_to_defaults_with(0, mode).unwrap();
    assert!(!client.active_custom_fans().unwrap());
    assert_eq!(client.fan_curves(0).unwrap(), defaults);

    let fan_iface = server
        .object_server()
        .interface::<_, FanService>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(fan_iface.get().reset_calls, vec![0]);

    // Mid-apply failure on second fan rolls back to BIOS automatic cooling and saved curves.
    fan_iface.get_mut().fail_next_gpu_write = true;
    let err = client
        .set_custom_fan_curves_with(0, &custom, mode)
        .unwrap_err();
    assert!(err.to_string().contains("GPU curve rejected"));
    assert_eq!(client.fan_curves(0).unwrap(), defaults);
    assert!(!client.active_custom_fans().unwrap());

    // Readback mismatch on SetFanCurvesEnabled(true) also rolls back to saved curves.
    fan_iface.get_mut().ignore_enable = true;
    let err = client
        .set_custom_fan_curves_with(0, &custom, mode)
        .unwrap_err();
    assert!(err.to_string().contains("readback"));
    assert_eq!(client.fan_curves(0).unwrap(), defaults);
    fan_iface.get_mut().ignore_enable = false;

    // Post-enable kernel mode verification failure rolls back cleanly to BIOS [2, 2].
    let err = client
        .set_custom_fan_curves_with(0, &custom, || Ok([2, 2]))
        .unwrap_err();
    assert!(err.to_string().contains("readback"));
    assert_eq!(client.fan_curves(0).unwrap(), defaults);

    // If SetFanCurvesEnabled(false) fails during BIOS rollback, surface a clear error.
    fan_iface.get_mut().fail_next_gpu_write = true;
    fan_iface.get_mut().fail_enable = true;
    let err = client
        .set_custom_fan_curves_with(0, &custom, mode)
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("automatic cooling could not be confirmed"));
}

#[test]
fn fan_baseline_edits_preserve_pwm_22_skip_noop_and_check_identities() {
    let bus = PrivateBus::start();
    // Reordered pair with raw PWM 22 at index 1.
    let initial_raw: Vec<FanCurveRaw> = vec![
        (
            "GPU".into(),
            (10, 22, 42, 65, 95, 224, 240, 255),
            (44, 51, 58, 65, 72, 80, 87, 88),
            false,
        ),
        (
            "CPU".into(),
            (8, 22, 40, 62, 90, 224, 240, 255),
            (42, 49, 56, 63, 71, 79, 86, 88),
            false,
        ),
    ];
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, FanService::new(initial_raw.clone()))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    let baseline = client.get_fan_curves(0).unwrap();
    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };

    assert_eq!(
        client.fan_layout_support_with(0, mode),
        FanLayoutSupport::Supported2Fan {
            active_custom: false,
            reset_supported: true,
        }
    );
    assert!(matches!(
        client.fan_layout_support_with(0, || Err(failure("missing hwmon"))),
        FanLayoutSupport::ReadOnly { .. }
    ));

    // Reject stale baseline before any write.
    let mut stale_baseline = baseline.clone();
    stale_baseline[0].pwm[1] = 23;
    let edit_cpu = vec![FanCurveEdit {
        fan_name: "CPU".into(),
        points: [
            (None, None),
            (None, None),
            (None, None),
            (None, Some(77)),
            (None, None),
            (None, None),
            (None, None),
            (None, None),
        ],
    }];
    assert!(client
        .apply_fan_curve_edits_with(0, &stale_baseline, &edit_cpu, true, mode)
        .unwrap_err()
        .to_string()
        .contains("changed externally"));
    let fan_iface = server
        .object_server()
        .interface::<_, FanService>(PLATFORM_PATH)
        .unwrap();
    assert_eq!(fan_iface.get().write_calls, 0);

    let weak_curve = FanCurveEdit {
        fan_name: "CPU".into(),
        points: [(None, Some(0)); 8],
    };
    let error = client
        .apply_fan_curve_edits_with(0, &baseline, &[weak_curve], true, mode)
        .unwrap_err();
    assert!(error.to_string().contains("cooling duty"), "{error}");
    assert_eq!(fan_iface.get().write_calls, 0);

    // Apply edit on CPU[3] while keeping untouched raw PWM 22 verbatim on both GPU and CPU.
    let res = client
        .apply_fan_curve_edits_with(0, &baseline, &edit_cpu, true, mode)
        .unwrap();
    assert!(res.written);
    assert_eq!(res.curves[0].fan_name, "GPU");
    assert_eq!(res.curves[0].pwm[1], 22);
    assert_eq!(res.curves[1].fan_name, "CPU");
    assert_eq!(res.curves[1].pwm[1], 22);
    assert_eq!(res.curves[1].pwm[3], 77);
    assert!(res.curves.iter().all(|c| c.enabled));

    // Already active with zero effective edits skips Apply with zero D-Bus writes.
    let calls_before_noop = fan_iface.get().write_calls;
    let noop = client
        .apply_fan_curve_edits_with(0, &res.curves, &[], true, mode)
        .unwrap();
    assert!(!noop.written);
    assert_eq!(fan_iface.get().write_calls, calls_before_noop);

    // Verify ordered call sequence when re-editing an active curve (disable -> stage GPU -> stage CPU -> enable).
    fan_iface.get_mut().call_log.clear();
    let edit_cpu2 = vec![FanCurveEdit {
        fan_name: "CPU".into(),
        points: [
            (None, None),
            (None, None),
            (None, None),
            (None, Some(82)),
            (None, None),
            (None, None),
            (None, None),
            (None, None),
        ],
    }];
    let updated = client
        .apply_fan_curve_edits_with(0, &res.curves, &edit_cpu2, true, mode)
        .unwrap();
    assert!(updated.written);
    assert_eq!(
        fan_iface.get().call_log,
        vec![
            "SetFanCurvesEnabled(0,false)",
            "SetFanCurve(0,GPU,false)",
            "SetFanCurve(0,CPU,false)",
            "SetFanCurvesEnabled(0,true)",
        ]
    );

    // Reject duplicate daemon identities before any write.
    fan_iface.get_mut().curves = vec![initial_raw[1].clone(), initial_raw[1].clone()];
    let calls_before_dup = fan_iface.get().write_calls;
    assert!(client
        .apply_fan_curve_edits_with(0, &updated.curves, &edit_cpu, true, mode)
        .is_err());
    assert_eq!(fan_iface.get().write_calls, calls_before_dup);
    assert!(matches!(
        client.fan_layout_support_with(0, mode),
        FanLayoutSupport::ReadOnly { .. }
    ));
}

#[test]
fn kernel_hwmon_rejects_hidden_pwm3_enable() {
    let dir = std::env::temp_dir().join(format!("tuf-hwmon-test-{}", std::process::id()));
    let hwmon0 = dir.join("hwmon0");
    std::fs::create_dir_all(&hwmon0).unwrap();
    std::fs::write(hwmon0.join("name"), "asus_custom_fan_curve\n").unwrap();
    std::fs::write(hwmon0.join("pwm1_enable"), "2\n").unwrap();
    std::fs::write(hwmon0.join("pwm2_enable"), "2\n").unwrap();
    assert_eq!(kernel_fan_modes_at(&dir).unwrap(), [2, 2]);

    std::fs::write(hwmon0.join("pwm3_enable"), "2\n").unwrap();
    let err = kernel_fan_modes_at(&dir).unwrap_err();
    assert!(err.to_string().contains("3-fan"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fan_reset_and_recovery_report_observed_cooling_state_without_writing_wrong_profile() {
    let bus = PrivateBus::start();
    let initial: Vec<FanCurveRaw> = ["CPU", "GPU"]
        .into_iter()
        .map(|name| {
            (
                name.into(),
                (10, 22, 40, 60, 85, 120, 170, 220),
                (45, 50, 55, 65, 72, 80, 86, 92),
                false,
            )
        })
        .collect();
    let mut fan_service = FanService::new(initial.clone());
    fan_service.fail_reset = true;
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 75))
        .unwrap()
        .serve_at(PLATFORM_PATH, fan_service)
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };
    let mode = || {
        Ok(if client.active_custom_fans()? {
            [1, 1]
        } else {
            [2, 2]
        })
    };

    let err = client
        .reset_fan_curves_to_defaults_with(0, mode)
        .unwrap_err();
    assert!(err.to_string().contains("observed cooling state"));
    assert!(err.to_string().contains("BIOS auto"));

    let fan_iface = server
        .object_server()
        .interface::<_, FanService>(PLATFORM_PATH)
        .unwrap();
    fan_iface.get_mut().fail_reset = false;
    fan_iface.get_mut().fail_next_gpu_write = true;
    fan_iface.get_mut().fail_recovery_curve_write = true;
    let custom = vec![
        FanCurveProfile {
            fan_name: "CPU".into(),
            pwm: [15, 30, 45, 70, 100, 224, 240, 255],
            temp: [42, 48, 55, 62, 70, 78, 86, 88],
            enabled: false,
        },
        FanCurveProfile {
            fan_name: "GPU".into(),
            pwm: [15, 30, 45, 70, 100, 224, 240, 255],
            temp: [42, 48, 55, 62, 70, 78, 86, 88],
            enabled: false,
        },
    ];
    let err = client
        .set_custom_fan_curves_with(0, &custom, mode)
        .unwrap_err();
    assert!(err.to_string().contains("could not be restored"));
}

#[test]
fn ppt_context_bidirectional_spl_sppt_and_scalar_increment_checks() {
    let bus = PrivateBus::start();
    let mut platform = Platform::new(1, 80);
    platform.enable_ppt_group = true;
    let mut spl = Armoury::new(45, 25, 80, 65);
    spl.step = Some(5);
    let mut sppt = Armoury::new(65, 35, 115, 80);
    sppt.step = Some(5);
    let mut fppt = Armoury::new(80, 35, 90, 80);
    fppt.step = Some(5);

    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, platform)
        .unwrap()
        .serve_at("/xyz/ljones/asus_armoury/ppt_pl1_spl", spl)
        .unwrap()
        .serve_at("/xyz/ljones/asus_armoury/ppt_pl2_sppt", sppt)
        .unwrap()
        .serve_at("/xyz/ljones/asus_armoury/ppt_pl3_fppt", fppt)
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    assert_eq!(client.tuning_spec("ppt_pl1_spl").unwrap(), (25, 65, 5));

    // Reject off-step wattage before write.
    assert!(client
        .set_spl_limit_with(
            48,
            TuningContext {
                profile: Some(1),
                ac_online: Some(true),
            },
            || Ok([1, 1]),
            || Some(true),
        )
        .unwrap_err()
        .to_string()
        .contains("step by 5"));
    assert_eq!(client.get_spl_limit().unwrap(), 45);

    // Reject pre-write profile or AC mismatch cleanly before writing.
    assert!(client
        .set_spl_limit_with(
            50,
            TuningContext {
                profile: Some(0),
                ac_online: Some(true),
            },
            || Ok([1, 1]),
            || Some(true),
        )
        .unwrap_err()
        .to_string()
        .contains("profile changed"));
    assert!(client
        .set_spl_limit_with(
            50,
            TuningContext {
                profile: Some(1),
                ac_online: Some(false),
            },
            || Ok([1, 1]),
            || Some(true),
        )
        .unwrap_err()
        .to_string()
        .contains("Power source changed"));
    assert_eq!(client.get_spl_limit().unwrap(), 45);

    // Enforce SPL <= SPPT in both directions (SPL > SPPT AND SPPT < SPL rejected).
    assert!(client
        .set_sppt_limit_with(
            40,
            TuningContext {
                profile: Some(1),
                ac_online: Some(true),
            },
            || Ok([1, 1]),
            || Some(true),
        )
        .unwrap_err()
        .to_string()
        .contains("below the current sustained"));
    assert_eq!(client.get_sppt_limit().unwrap(), 65);

    // FPPT only checks firmware MinValue..=DefaultValue and ScalarIncrement (no fabricated SPPT <= FPPT check).
    client
        .set_ppt_armoury_with(
            "ppt_pl3_fppt",
            55,
            TuningContext {
                profile: Some(1),
                ac_online: Some(true),
            },
            || Ok([1, 1]),
            || Some(true),
        )
        .unwrap();
    assert_eq!(client.get_fppt_limit().unwrap(), 55);

    // Context shift across the call surfaces partial_detail instead of hiding it.
    let ac_flag = std::cell::Cell::new(Some(true));
    let _platform_iface = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    let res = client
        .set_spl_limit_with(
            50,
            TuningContext {
                profile: Some(1),
                ac_online: Some(true),
            },
            || {
                ac_flag.set(Some(false));
                Ok([1, 1])
            },
            || ac_flag.get(),
        )
        .unwrap();
    assert_eq!(res.value, 50);
    assert!(res.partial_detail.unwrap().contains("AC to Battery"));
}

#[test]
fn ac_battery_automation_reports_partial_and_compensates_when_safe() {
    let bus = PrivateBus::start();
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 80))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    // Fail enabling AC automation after changing target 1 -> 0: safely restores target back to 1.
    let platform_iface = server
        .object_server()
        .interface::<_, Platform>(PLATFORM_PATH)
        .unwrap();
    platform_iface.get_mut().fail_automation_enable_writes = true;
    let err = client.apply_ac_automation(true, 0).unwrap_err();
    assert!(err.to_string().contains("restored target"));
    assert_eq!(client.platform_automation_state().unwrap().profile_on_ac, 1);
    assert!(!client.platform_automation_state().unwrap().change_on_ac);

    // If compensation write itself fails, report partial observed state accurately.
    platform_iface.get_mut().automation_target_writes = 0;
    platform_iface.get_mut().fail_second_automation_target_write = true;
    let partial = client.apply_ac_automation(true, 0).unwrap();
    assert_eq!(partial.state.profile_on_ac, 0);
    assert!(!partial.state.change_on_ac);
    assert!(partial.partial_detail.unwrap().contains("Balanced"));
}

#[test]
fn gpu_mode_state_reads_queued_pairs_possible_values_and_muxless_support() {
    let bus = PrivateBus::start();
    let mut dgpu = Armoury::new(0, 0, 1, 1);
    dgpu.possible_values = Some(vec![0, 1]);
    dgpu.queued_gpu = 1; // Eco queued for shutdown!
    let _server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 80))
        .unwrap()
        .serve_at("/xyz/ljones/asus_armoury/dgpu_disable", dgpu)
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    // MUX-less laptop: only dgpu_disable exists -> active Hybrid (1), queued Eco (0), Ultimate (2) unsupported.
    let state = client.gpu_mode_state().unwrap();
    assert_eq!(state.active_mode, 1);
    assert_eq!(state.queued_mode, Some(0));
    assert_eq!(state.queued_dgpu_disable, Some(1));
    assert_eq!(state.queued_gpu_mux_mode, None);
    assert_eq!(state.supported_modes, vec![0, 1]);
    assert!(state.restart_required);

    // Canceling queued change clears QueuedGpuValue on available attribute(s).
    client.cancel_gpu_change().unwrap();
    let after = client.gpu_mode_state().unwrap();
    assert_eq!(after.queued_mode, None);
    assert!(!after.restart_required);
}

#[test]
fn one_shot_support_responsive_curve_match_and_multi_aura_guard() {
    let bus = PrivateBus::start();
    let kbd1 = "/xyz/ljones/aura/kbd0";
    let kbd2 = "/xyz/ljones/aura/mouse1";
    let make_kbd = || Keyboard {
        requests: vec![],
        effect: (1, 0, (0, 0, 0), (0, 0, 0), "Med".into(), "Right".into()),
    };
    let server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at("/", zbus::fdo::ObjectManager)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(0, 80))
        .unwrap()
        .serve_at(kbd1, make_kbd())
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    assert!(client.supports_one_shot_charge());
    assert!(matches!(
        client.aura_status().unwrap(),
        AuraStatus::Available(_)
    ));

    let base = FanCurveProfile {
        fan_name: "CPU".into(),
        pwm: [10, 22, 40, 65, 95, 135, 185, 240],
        temp: [40, 50, 55, 60, 65, 70, 80, 88],
        enabled: false,
    };
    assert!(!is_responsive_fan_curve(&base));
    let raw = responsive_curve(&(
        base.fan_name.clone(),
        point_tuple(base.pwm),
        point_tuple(base.temp),
        false,
    ))
    .unwrap();
    let mut active = curve_from_raw(raw);
    active.enabled = true;
    assert!(is_responsive_fan_curve(&active));

    server.object_server().at(kbd2, make_kbd()).unwrap();
    assert_eq!(
        client.aura_status().unwrap(),
        AuraStatus::AmbiguousMultiple { count: 2 }
    );
    assert!(client.set_aura_mode(0).is_err());
    assert!(client.set_aura_color((255, 0, 0)).is_err());
    assert!(client.set_kbd_brightness(1).is_err());
}

/// Imitates how `asusd` and the kernel affect each other, following `write_profile_curve_to_platform`
/// and `set_enable_ppt_group` in asusd and `throttle_thermal_policy_write` in asus-wmi.
struct Machine {
    profile: u32,
    ppt: bool,
    curves: Vec<FanCurveRaw>,
    kernel: [u8; 2],
    log: Vec<String>,
    /// Power limits written while a fan was not in manual mode.
    unsafe_limit_writes: usize,
    /// Switches the profile right after the call with this log entry.
    switch_profile_after: Option<&'static str>,
    /// The kernel keeps custom mode whatever asusd asks for.
    kernel_stuck: bool,
    /// The profile watcher writes the curves it read before they were disabled.
    late_stale_write: bool,
    version: Option<&'static str>,
    /// Stored SPL, SPPT and FPPT.
    limits: [i32; 3],
    fan_writes: usize,
    /// `SetFanCurve` calls that fail, counted from 1.
    failing_fan_writes: Vec<usize>,
    /// A fan curve write changes the stored SPL.
    limit_drifts: bool,
    /// How often a curve write took the fans out of custom mode.
    automatic_passes: usize,
    reject_limit_writes: bool,
    /// Last duty of the curves that `SetCurvesToDefaults` stores.
    firmware_top_duty: u8,
}

type SharedMachine = std::sync::Arc<std::sync::Mutex<Machine>>;

impl Machine {
    fn new(enabled: [bool; 2], kernel: [u8; 2], ppt: bool) -> Self {
        let curve = |name: &str, on| -> FanCurveRaw {
            (
                name.into(),
                (10, 25, 40, 60, 85, 224, 245, 255),
                (45, 50, 55, 65, 72, 80, 86, 88),
                on,
            )
        };
        Self {
            profile: 0,
            ppt,
            curves: vec![curve("CPU", enabled[0]), curve("GPU", enabled[1])],
            kernel,
            log: vec![],
            unsafe_limit_writes: 0,
            switch_profile_after: None,
            kernel_stuck: false,
            late_stale_write: false,
            version: Some("6.3.8"),
            limits: [25, 35, 45],
            fan_writes: 0,
            failing_fan_writes: vec![],
            limit_drifts: false,
            automatic_passes: 0,
            reject_limit_writes: false,
            firmware_top_duty: 181,
        }
    }

    /// One disabled curve rewrites the thermal policy, which disables all of them. Enabled
    /// curves are written last.
    fn write_curves(&mut self, curves: &[FanCurveRaw]) {
        if self.kernel_stuck {
            return;
        }
        if curves.iter().any(|curve| !curve.3) {
            self.automatic_passes += 1;
            self.kernel = [2, 2];
        }
        for (mode, curve) in self.kernel.iter_mut().zip(curves) {
            if curve.3 {
                *mode = 1;
            }
        }
    }

    fn write_curves_and_limits(&mut self) {
        let curves = self.curves.clone();
        self.write_curves(&curves);
        if self.ppt && self.kernel != [1, 1] {
            self.unsafe_limit_writes += 1;
        }
    }

    fn finish_call(&mut self, entry: String) {
        if self.switch_profile_after == Some(entry.as_str()) {
            self.profile = 1;
        }
        self.log.push(entry);
    }
}

struct MachinePlatform(SharedMachine);

#[zbus::interface(name = "xyz.ljones.Platform")]
impl MachinePlatform {
    #[zbus(property)]
    fn version(&self) -> zbus::fdo::Result<String> {
        let version = self.0.lock().unwrap().version;
        version
            .map(String::from)
            .ok_or_else(|| zbus::fdo::Error::UnknownProperty("Version".into()))
    }

    #[zbus(property)]
    fn platform_profile(&self) -> u32 {
        self.0.lock().unwrap().profile
    }

    #[zbus(property)]
    fn enable_ppt_group(&self) -> bool {
        self.0.lock().unwrap().ppt
    }

    #[zbus(property)]
    fn set_enable_ppt_group(&mut self, enabled: bool) {
        let mut machine = self.0.lock().unwrap();
        machine.ppt = enabled;
        if !enabled {
            // Rewriting the profile drops the kernel curves. The profile watcher restores the
            // stored ones a moment later.
            if !machine.kernel_stuck {
                machine.kernel = [2, 2];
            }
            let stale = machine.late_stale_write.then(|| machine.curves.clone());
            let shared = self.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                let mut machine = shared.lock().unwrap();
                let curves = stale.unwrap_or_else(|| machine.curves.clone());
                machine.write_curves(&curves);
            });
        }
        machine.finish_call(format!("EnablePptGroup({enabled})"));
    }
}

struct MachineFans(SharedMachine);

#[zbus::interface(name = "xyz.ljones.FanCurves")]
impl MachineFans {
    fn fan_curve_data(&self, _profile: u32) -> Vec<FanCurveRaw> {
        self.0.lock().unwrap().curves.clone()
    }

    fn set_fan_curve(&mut self, profile: u32, curve: FanCurveRaw) -> zbus::fdo::Result<()> {
        let mut machine = self.0.lock().unwrap();
        let entry = format!("SetFanCurve({profile},{},{})", curve.0, curve.3);
        let fan = machine
            .curves
            .iter()
            .position(|saved| saved.0 == curve.0)
            .ok_or_else(|| zbus::fdo::Error::Failed("Unknown fan".into()))?;
        // asusd stores the curve before it writes it, and the kernel disables a curve while its
        // points change.
        machine.curves[fan] = curve;
        machine.fan_writes += 1;
        if machine.failing_fan_writes.contains(&machine.fan_writes) {
            machine.kernel[fan] = 2;
            machine.finish_call(entry);
            return Err(zbus::fdo::Error::Failed("fan write rejected".into()));
        }
        if machine.limit_drifts {
            machine.limits[0] += 1;
        }
        if machine.profile == profile {
            machine.write_curves_and_limits();
        }
        machine.finish_call(entry);
        Ok(())
    }

    fn set_fan_curves_enabled(&mut self, profile: u32, enabled: bool) {
        let mut machine = self.0.lock().unwrap();
        machine
            .curves
            .iter_mut()
            .for_each(|curve| curve.3 = enabled);
        if machine.profile == profile {
            machine.write_curves_and_limits();
        }
        machine.finish_call(format!("SetFanCurvesEnabled({profile},{enabled})"));
    }

    fn set_curves_to_defaults(&mut self, profile: u32) {
        let mut machine = self.0.lock().unwrap();
        let top = machine.firmware_top_duty;
        for curve in &mut machine.curves {
            curve.1 = (28, 45, 63, 81, 94, 109, top.min(147), top);
            curve.2 = (52, 57, 62, 67, 72, 76, 81, 86);
            curve.3 = false;
        }
        if machine.profile == profile {
            machine.write_curves_and_limits();
        }
        machine.finish_call(format!("SetCurvesToDefaults({profile})"));
    }
}

struct MachineLimit(SharedMachine, usize);

#[zbus::interface(name = "xyz.ljones.AsusArmoury")]
impl MachineLimit {
    #[zbus(property)]
    fn current_value(&self) -> i32 {
        self.0.lock().unwrap().limits[self.1]
    }

    #[zbus(property)]
    fn set_current_value(&mut self, watts: i32) -> zbus::fdo::Result<()> {
        let mut machine = self.0.lock().unwrap();
        if machine.reject_limit_writes {
            return Err(zbus::fdo::Error::Failed("limit write rejected".into()));
        }
        if machine.ppt && machine.kernel != [1, 1] {
            machine.unsafe_limit_writes += 1;
        }
        machine.limits[self.1] = watts;
        machine.finish_call(format!("Limit({},{watts})", self.1));
        Ok(())
    }

    #[zbus(property)]
    fn min_value(&self) -> i32 {
        [15, 35, 35][self.1]
    }

    #[zbus(property)]
    fn max_value(&self) -> i32 {
        80
    }

    #[zbus(property)]
    fn default_value(&self) -> i32 {
        [45, 54, 65][self.1]
    }
}

struct MachineBus {
    client: AsusDbusClient,
    machine: SharedMachine,
    _server: Connection,
    _bus: PrivateBus,
}

impl MachineBus {
    fn start(machine: Machine) -> Self {
        let bus = PrivateBus::start();
        let machine = std::sync::Arc::new(std::sync::Mutex::new(machine));
        let server = bus
            .connection()
            .name(SERVICE)
            .unwrap()
            .serve_at(PLATFORM_PATH, MachinePlatform(machine.clone()))
            .unwrap()
            .serve_at(PLATFORM_PATH, MachineFans(machine.clone()))
            .unwrap()
            .serve_at(
                "/xyz/ljones/asus_armoury/ppt_pl1_spl",
                MachineLimit(machine.clone(), 0),
            )
            .unwrap()
            .serve_at(
                "/xyz/ljones/asus_armoury/ppt_pl2_sppt",
                MachineLimit(machine.clone(), 1),
            )
            .unwrap()
            .serve_at(
                "/xyz/ljones/asus_armoury/ppt_pl3_fppt",
                MachineLimit(machine.clone(), 2),
            )
            .unwrap()
            .build()
            .unwrap();
        Self {
            client: AsusDbusClient {
                conn: bus.connection().build().unwrap(),
            },
            machine,
            _server: server,
            _bus: bus,
        }
    }

    fn apply(&self, wanted: &CoolingSettings) -> Result<Vec<FanCurveProfile>> {
        self.client
            .apply_cooling_with(wanted, &|| Ok(self.machine.lock().unwrap().kernel))
    }

    fn repair(&self, restore: Option<&[FanCurveProfile]>) -> Result<bool> {
        self.client
            .repair_cooling_with(0, restore, &|| Ok(self.machine.lock().unwrap().kernel))
    }

    /// Raises one mid-curve point on both fans while power limits stay on.
    fn edit_keeping_limits(&self) -> Result<FanCurvesApplyResult> {
        let baseline = self.client.get_fan_curves(0).unwrap();
        self.client
            .edit_fan_curves_keeping_limits_with(0, &baseline, &mid_curve_edits(), &|| {
                Ok(self.machine.lock().unwrap().kernel)
            })
    }

    fn support(&self) -> FanLayoutSupport {
        self.client
            .fan_layout_support_with(0, || Ok(self.machine.lock().unwrap().kernel))
    }
}

/// asusd on and kernel off, asusd off and kernel on, and one fan enabled with either kernel state.
const MISMATCHES: [([bool; 2], [u8; 2]); 4] = [
    ([true, true], [2, 2]),
    ([false, false], [1, 1]),
    ([true, false], [1, 2]),
    ([false, true], [2, 2]),
];

fn user_curves() -> Vec<FanCurveProfile> {
    ["CPU", "GPU"]
        .into_iter()
        .map(|name| FanCurveProfile {
            fan_name: name.into(),
            pwm: [15, 30, 45, 70, 100, 224, 240, 255],
            temp: [42, 48, 55, 62, 70, 78, 86, 88],
            enabled: true,
        })
        .collect()
}

#[test]
fn repair_returns_every_mismatch_to_automatic() {
    for (enabled, kernel) in MISMATCHES {
        for ppt in [false, true] {
            let bus = MachineBus::start(Machine::new(enabled, kernel, ppt));
            assert!(matches!(
                bus.support(),
                FanLayoutSupport::ReadOnly {
                    repairable: true,
                    ..
                }
            ));
            assert_eq!(bus.repair(None).unwrap(), ppt);
            let machine = bus.machine.lock().unwrap();
            assert!(machine.curves.iter().all(|curve| !curve.3));
            assert_eq!(machine.kernel, [2, 2]);
            assert!(!machine.ppt);
            // The limit goes before the fans leave manual mode.
            assert_eq!(machine.unsafe_limit_writes, 0);
            let mut expected = vec!["SetFanCurvesEnabled(0,false)"];
            if ppt {
                expected.insert(0, "EnablePptGroup(false)");
            }
            assert_eq!(machine.log, expected);
        }
    }
}

#[test]
fn repair_restores_the_saved_curve_from_every_mismatch() {
    let saved = user_curves();
    for (enabled, kernel) in MISMATCHES {
        for ppt in [false, true] {
            let bus = MachineBus::start(Machine::new(enabled, kernel, ppt));
            assert_eq!(bus.repair(Some(&saved)).unwrap(), ppt);
            assert_eq!(bus.client.get_fan_curves(0).unwrap(), saved);
            let machine = bus.machine.lock().unwrap();
            assert_eq!(machine.kernel, [1, 1]);
            assert!(!machine.ppt);
            assert_eq!(machine.unsafe_limit_writes, 0);
        }
    }
}

#[test]
fn repair_outlasts_a_late_write_from_the_profile_watcher() {
    let mut machine = Machine::new([true, true], [2, 2], true);
    machine.late_stale_write = true;
    let bus = MachineBus::start(machine);
    assert!(bus.repair(None).unwrap());
    let machine = bus.machine.lock().unwrap();
    assert_eq!(machine.kernel, [2, 2]);
    assert_eq!(
        machine.log,
        [
            "EnablePptGroup(false)",
            "SetFanCurvesEnabled(0,false)",
            "SetFanCurvesEnabled(0,false)",
        ]
    );
}

#[test]
fn repair_stops_when_the_profile_changes_midway() {
    let mut machine = Machine::new([true, true], [2, 2], true);
    machine.switch_profile_after = Some("EnablePptGroup(false)");
    let bus = MachineBus::start(machine);
    let err = bus.repair(Some(&user_curves())).unwrap_err().to_string();
    assert!(err.contains("The operating mode changed to Performance"));
    assert!(err.contains("The custom power limits were removed."));
    assert_eq!(bus.machine.lock().unwrap().log, ["EnablePptGroup(false)"]);

    // Without a limit, the change is noticed while waiting for the fans.
    let mut machine = Machine::new([false, true], [2, 2], false);
    machine.switch_profile_after = Some("SetFanCurvesEnabled(0,false)");
    let bus = MachineBus::start(machine);
    let err = bus.repair(Some(&user_curves())).unwrap_err().to_string();
    assert!(err.contains("The operating mode changed to Performance"));
    assert!(!err.contains("removed"));
    assert_eq!(
        bus.machine.lock().unwrap().log,
        ["SetFanCurvesEnabled(0,false)"]
    );
}

#[test]
fn a_failed_repair_says_what_is_known_about_cooling() {
    let mut machine = Machine::new([false, false], [1, 1], true);
    machine.kernel_stuck = true;
    let bus = MachineBus::start(machine);
    let err = bus.repair(Some(&user_curves())).unwrap_err().to_string();
    for known in [
        "Automatic cooling could not be confirmed",
        "operating mode Balanced",
        "asusd has custom curves on for 0 of 2 fans in Balanced",
        "kernel fan modes [1, 1] (custom)",
        "CPU Power Tuning off",
        "The custom power limits were removed.",
    ] {
        assert!(err.contains(known), "{known:?} missing from {err:?}");
    }
    // The saved curve is never applied on top of an unconfirmed state.
    let machine = bus.machine.lock().unwrap();
    assert!(machine
        .log
        .iter()
        .all(|call| !call.starts_with("SetFanCurve(")));
}

#[test]
fn repair_refuses_what_it_cannot_verify_before_any_write() {
    let refused = |bus: &MachineBus, result: Result<bool>, reason: &str| {
        let err = result.unwrap_err().to_string();
        assert!(err.contains(reason), "{reason:?} missing from {err:?}");
        assert!(err.contains("nothing was changed"));
        assert!(bus.machine.lock().unwrap().log.is_empty());
    };

    let mut three_fans = Machine::new([true, false], [1, 2], true);
    let mut mid = three_fans.curves[1].clone();
    mid.0 = "MID".into();
    three_fans.curves.push(mid);
    let bus = MachineBus::start(three_fans);
    refused(&bus, bus.repair(None), "one CPU and one GPU fan");
    match bus.support() {
        FanLayoutSupport::ReadOnly { reason, repairable } => {
            assert!(!repairable);
            assert!(reason.contains("Cooling repair needs"));
        }
        other => panic!("three fans must stay read-only, got {other:?}"),
    }

    let bus = MachineBus::start(Machine::new([true, true], [2, 2], true));
    let hidden_third_fan = || Err(failure("unverified 3-fan kernel layout"));
    refused(
        &bus,
        bus.client.repair_cooling_with(0, None, &hidden_third_fan),
        "3-fan kernel layout",
    );
    refused(
        &bus,
        bus.client.repair_cooling_with(1, None, &|| Ok([2, 2])),
        "operating mode changed",
    );
    let mut too_quiet = user_curves();
    too_quiet[1].pwm[5] = 100;
    refused(&bus, bus.repair(Some(&too_quiet)), "88% by 80°C");
    refused(
        &bus,
        bus.repair(Some(&user_curves()[..1])),
        "saved curve cannot be used",
    );
    bus.machine.lock().unwrap().profile = 4;
    refused(
        &bus,
        bus.client.repair_cooling_with(4, None, &|| Ok([2, 2])),
        "does not expose customizable fan curves",
    );

    let bus = MachineBus::start(Machine::new([true, true], [1, 1], true));
    refused(&bus, bus.repair(None), "agree about cooling");
}

fn mid_curve_edits() -> Vec<FanCurveEdit> {
    let mut points = [(None, None); 8];
    points[3] = (None, Some(70));
    ["CPU", "GPU"]
        .into_iter()
        .map(|name| FanCurveEdit {
            fan_name: name.into(),
            points,
        })
        .collect()
}

fn limited_machine() -> Machine {
    Machine::new([true, true], [1, 1], true)
}

#[test]
fn curves_change_with_power_limits_on_without_any_disable_call() {
    let bus = MachineBus::start(limited_machine());
    let result = bus.edit_keeping_limits().unwrap();
    assert!(result.written);
    assert!(result
        .curves
        .iter()
        .all(|curve| curve.enabled && curve.pwm[3] == 70));
    assert_eq!(bus.client.get_fan_curves(0).unwrap(), result.curves);
    {
        let machine = bus.machine.lock().unwrap();
        assert_eq!(
            machine.log,
            ["SetFanCurve(0,CPU,true)", "SetFanCurve(0,GPU,true)"]
        );
        assert_eq!(machine.automatic_passes, 0);
        assert_eq!(machine.unsafe_limit_writes, 0);
        assert_eq!(machine.kernel, [1, 1]);
        assert_eq!(machine.limits, [25, 35, 45]);
        assert!(machine.ppt);
    }

    // The same edit again has nothing to write.
    assert!(!bus.edit_keeping_limits().unwrap().written);
    assert_eq!(bus.machine.lock().unwrap().log.len(), 2);
}

#[test]
fn second_fan_failure_with_power_limits_on_restores_the_previous_curves() {
    let mut machine = limited_machine();
    machine.failing_fan_writes = vec![2];
    let before = machine.curves.clone();
    let bus = MachineBus::start(machine);
    let err = bus.edit_keeping_limits().unwrap_err().to_string();
    assert!(err.contains("fan write rejected"));
    assert!(err.contains("The previous curves were restored and read back"));
    let machine = bus.machine.lock().unwrap();
    assert_eq!(machine.curves, before);
    assert_eq!(machine.kernel, [1, 1]);
    assert!(machine.ppt);
    assert_eq!(machine.automatic_passes, 0);
    assert_eq!(
        machine.log,
        [
            "SetFanCurve(0,CPU,true)",
            "SetFanCurve(0,GPU,true)",
            "SetFanCurve(0,CPU,true)",
            "SetFanCurve(0,GPU,true)",
        ]
    );
}

#[test]
fn a_failed_restore_with_power_limits_on_reports_only_what_was_read() {
    let mut machine = limited_machine();
    machine.failing_fan_writes = vec![2, 3];
    let bus = MachineBus::start(machine);
    let err = bus.edit_keeping_limits().unwrap_err().to_string();
    for known in [
        "restoring the previous ones could not be confirmed",
        "asusd stores the previous CPU curve and the new GPU curve",
        "asusd has custom curves on for 2 of 2 fans",
        "kernel fan modes [2, 2] (automatic)",
        "CPU Power Tuning on",
    ] {
        assert!(err.contains(known), "{known:?} missing from {err:?}");
    }
    assert!(!err.contains("were restored"));
}

#[test]
fn a_changed_power_limit_is_not_reported_as_success() {
    let mut machine = limited_machine();
    machine.limit_drifts = true;
    let bus = MachineBus::start(machine);
    let err = bus.edit_keeping_limits().unwrap_err().to_string();
    assert!(err.contains("A stored power limit changed"));
    assert!(!err.contains("were restored"));
}

#[test]
fn an_edit_with_power_limits_on_stops_when_the_profile_changes() {
    let mut machine = limited_machine();
    machine.switch_profile_after = Some("SetFanCurve(0,CPU,true)");
    let bus = MachineBus::start(machine);
    let err = bus.edit_keeping_limits().unwrap_err().to_string();
    assert!(err.contains("The operating mode changed to Performance"));
    assert!(err.contains("asusd stores the new CPU curve and the previous GPU curve"));
    assert_eq!(bus.machine.lock().unwrap().log, ["SetFanCurve(0,CPU,true)"]);
}

#[test]
fn editing_with_power_limits_on_needs_a_known_recent_asusd() {
    for version in ["6.3.8", "6.3.10", "6.4.0", "10.0.0"] {
        assert_eq!(check_limit_edit_version(Some(version)), Ok(()));
    }
    for version in [
        "6.3.7",
        "5.9.9",
        "",
        "garbage",
        "6.3",
        "6.3.8.1",
        "6.3.8-rc1",
        "v6.3.8",
        "+6.3.8",
        "6..8",
        "6.3.99999999999",
    ] {
        assert!(
            check_limit_edit_version(Some(version)).is_err(),
            "{version}"
        );
    }
    for version in [None, Some("6.3.7"), Some("garbage")] {
        let mut machine = limited_machine();
        machine.version = version;
        let bus = MachineBus::start(machine);
        let err = bus.edit_keeping_limits().unwrap_err().to_string();
        assert!(err.contains("asusd 6.3.8 or newer is needed"));
        assert!(err.contains("nothing was changed"));
        assert!(bus.machine.lock().unwrap().log.is_empty());
    }
}

#[test]
fn an_edit_with_power_limits_on_is_refused_before_any_write_when_unsafe() {
    // Automatic cooling, disagreeing layers, and power tuning that is already off.
    for (enabled, kernel, ppt) in [
        ([false, false], [2, 2], true),
        ([true, true], [2, 2], true),
        ([true, false], [1, 2], true),
        ([true, true], [1, 1], false),
    ] {
        let bus = MachineBus::start(Machine::new(enabled, kernel, ppt));
        let err = bus.edit_keeping_limits().unwrap_err().to_string();
        assert!(err.contains("nothing was changed"));
        assert!(bus.machine.lock().unwrap().log.is_empty());
    }

    let bus = MachineBus::start(limited_machine());
    let baseline = bus.client.get_fan_curves(0).unwrap();
    let mut too_quiet = mid_curve_edits();
    too_quiet[0].points[5] = (None, Some(100));
    let modes = || Ok([1, 1]);
    assert!(bus
        .client
        .edit_fan_curves_keeping_limits_with(0, &baseline, &too_quiet, &modes)
        .is_err());
    // The ordinary path, used while the setting is off, still refuses every edit.
    let err = bus
        .client
        .apply_fan_curve_edits_with(0, &baseline, &mid_curve_edits(), true, modes)
        .unwrap_err();
    assert!(err.to_string().contains("Restore default CPU limits"));
    assert!(bus.machine.lock().unwrap().log.is_empty());
}

#[test]
fn automatic_cooling_removes_the_limits_first() {
    let bus = MachineBus::start(limited_machine());
    let modes = || Ok(bus.machine.lock().unwrap().kernel);
    assert!(bus
        .client
        .return_to_automatic_without_limits_with(0, &modes)
        .unwrap());
    let machine = bus.machine.lock().unwrap();
    assert_eq!(
        machine.log,
        ["EnablePptGroup(false)", "SetFanCurvesEnabled(0,false)"]
    );
    assert_eq!(machine.kernel, [2, 2]);
    assert_eq!(machine.unsafe_limit_writes, 0);
}

#[test]
fn cooling_change_completes_after_a_hung_tool() {
    use crate::display::tool::run_change;

    let bus = PrivateBus::start();
    let _server = bus
        .connection()
        .name(SERVICE)
        .unwrap()
        .serve_at(PLATFORM_PATH, Platform::new(3, 75))
        .unwrap()
        .build()
        .unwrap();
    let client = AsusDbusClient {
        conn: bus.connection().build().unwrap(),
    };

    // One thread does both in order, as the hardware worker does.
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let hung = run_change(
            Command::new("/bin/sleep").arg("30"),
            Duration::from_millis(500),
            |e| e.to_string(),
        );
        let cooled = client
            .set_profile(0)
            .and_then(|()| client.get_active_profile());
        let _ = done.send((hung, cooled));
    });
    let (hung, cooled) = finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the hung tool blocked the cooling change");
    assert!(hung
        .unwrap_err()
        .to_string()
        .contains("sleep did not respond"));
    assert_eq!(cooled.unwrap(), Profile::Balanced);
}

fn cool() -> CoolingSettings {
    crate::tested_cool_settings(Some("FA507NU")).unwrap()
}

fn assert_cool(machine: &Machine) {
    let curves: Vec<_> = machine.curves.iter().cloned().map(curve_from_raw).collect();
    assert_eq!(curves, cool().curves);
    assert_eq!(machine.kernel, [1, 1]);
    assert_eq!(machine.limits, [25, 35, 35]);
    assert!(machine.ppt);
    assert_eq!(machine.unsafe_limit_writes, 0);
}

#[test]
fn cooling_settings_apply_from_every_starting_state() {
    let mut starts = vec![([false, false], [2, 2]), ([true, true], [1, 1])];
    starts.extend(MISMATCHES);
    std::thread::scope(|scope| {
        for (enabled, kernel) in starts {
            for ppt in [false, true] {
                scope.spawn(move || {
                    let mut machine = Machine::new(enabled, kernel, ppt);
                    machine.limits = [45, 54, 65];
                    let bus = MachineBus::start(machine);
                    assert_eq!(bus.apply(&cool()).unwrap(), cool().curves);
                    assert_cool(&bus.machine.lock().unwrap());
                });
            }
        }
    });
}

#[test]
fn restoring_settings_that_are_still_active_only_rewrites_the_limits() {
    let bus = MachineBus::start(Machine::new([false, false], [2, 2], false));
    bus.apply(&cool()).unwrap();
    bus.machine.lock().unwrap().log.clear();
    bus.apply(&cool()).unwrap();
    let machine = bus.machine.lock().unwrap();
    assert_cool(&machine);
    assert_eq!(machine.log, ["Limit(0,25)", "Limit(1,35)", "Limit(2,35)"]);
}

#[test]
fn raising_limits_moves_the_boost_limits_first() {
    let bus = MachineBus::start(Machine::new([false, false], [2, 2], false));
    bus.apply(&cool()).unwrap();
    bus.machine.lock().unwrap().log.clear();
    let mut faster = cool();
    faster.limits = Some(CpuPowerLimits {
        spl: 40,
        sppt: Some(50),
        fppt: Some(60),
    });
    bus.apply(&faster).unwrap();
    assert_eq!(
        bus.machine.lock().unwrap().log,
        ["Limit(2,60)", "Limit(1,50)", "Limit(0,40)"]
    );
}

#[test]
fn settings_without_limits_remove_the_ones_that_are_on() {
    let bus = MachineBus::start(Machine::new([false, false], [2, 2], false));
    bus.apply(&cool()).unwrap();
    let unlimited = CoolingSettings {
        limits: None,
        ..cool()
    };
    bus.apply(&unlimited).unwrap();
    let machine = bus.machine.lock().unwrap();
    assert!(!machine.ppt);
    assert_eq!(machine.kernel, [1, 1]);
}

#[test]
fn unusable_cooling_settings_are_refused_before_any_write() {
    let mut weak_curve = cool();
    weak_curve.curves[0].pwm[6] = 100;
    let mut too_low = cool();
    too_low.limits.as_mut().unwrap().sppt = Some(30);
    let mut upside_down = cool();
    upside_down.limits.as_mut().unwrap().spl = 40;
    let mut other_profile = cool();
    other_profile.profile = 1;
    let mut one_fan = cool();
    one_fan.curves.pop();
    let bus = MachineBus::start(Machine::new([false, false], [2, 2], false));
    for wanted in [weak_curve, too_low, upside_down, other_profile, one_fan] {
        let err = bus.apply(&wanted).unwrap_err().to_string();
        assert!(err.contains("nothing was changed"), "{err}");
    }
    assert!(bus.machine.lock().unwrap().log.is_empty());
}

#[test]
fn a_failed_restore_of_cooling_settings_reports_the_last_readings() {
    let mut machine = Machine::new([false, false], [2, 2], false);
    machine.reject_limit_writes = true;
    let bus = MachineBus::start(machine);
    let err = bus.apply(&cool()).unwrap_err().to_string();
    assert!(err.contains("could not be confirmed"), "{err}");
    assert!(err.contains("Last readings"), "{err}");
}

#[test]
fn the_laptops_own_curve_can_unlock_power_limits() {
    let bus = MachineBus::start(Machine::new([false, false], [2, 2], false));
    let read = || Ok(bus.machine.lock().unwrap().kernel);
    let curves = bus.client.use_firmware_curve_with(0, &read).unwrap();
    assert!(curves
        .iter()
        .all(|curve| curve.enabled && curve.pwm[7] == 181));
    assert!(validate_hot_fan_duty(&curves).is_err());
    let settings = CoolingSettings {
        curves,
        firmware_curve: true,
        ..cool()
    };
    bus.apply(&settings).unwrap();
    assert!(bus.machine.lock().unwrap().ppt);
    // The same points are refused when they are not known to come from the firmware.
    let unknown = CoolingSettings {
        firmware_curve: false,
        ..settings
    };
    assert!(bus.apply(&unknown).is_err());
}

#[test]
fn a_firmware_curve_that_stays_slow_when_hot_is_refused_with_the_reason() {
    let mut machine = Machine::new([false, false], [2, 2], false);
    // Read from the Quiet mode of an FA507NU.
    machine.firmware_top_duty = 81;
    let bus = MachineBus::start(machine);
    let read = || Ok(bus.machine.lock().unwrap().kernel);
    let error = bus
        .client
        .use_firmware_curve_with(0, &read)
        .unwrap_err()
        .to_string();
    assert!(error.contains("stops at 32%"), "{error}");
    assert_eq!(bus.machine.lock().unwrap().kernel, [2, 2]);
}

#[test]
fn an_empty_firmware_curve_is_never_turned_on() {
    let mut machine = Machine::new([false, false], [2, 2], false);
    machine.firmware_top_duty = 0;
    let bus = MachineBus::start(machine);
    let read = || Ok(bus.machine.lock().unwrap().kernel);
    assert!(bus.client.use_firmware_curve_with(0, &read).is_err());
    let machine = bus.machine.lock().unwrap();
    assert_eq!(machine.kernel, [2, 2]);
    assert!(machine.curves.iter().all(|curve| !curve.3));
}
