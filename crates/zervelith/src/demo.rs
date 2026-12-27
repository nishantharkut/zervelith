use std::sync::atomic::Ordering;
use std::sync::Arc;

use slint::Weak;
use zervelith_core::{
    dbus::asus_client::{
        build_responsive_fan_curves, merge_baseline_with_edits, validate_fan_curves,
        validate_hot_fan_duty, FanCurveProfile, FanLayoutSupport, GpuModeState,
        PlatformAutomationState,
    },
    dbus::display::{
        DisplayOrientation, DisplaySnapshot, DisplayTarget, ExternalDisplaySnapshot,
        MonitorCapabilities, RgbChannel, TopologyApplyStatus, TopologyMode,
    },
    ddcci_linux::{
        VCP_AUDIO_MUTE, VCP_AUDIO_VOLUME, VCP_BRIGHTNESS, VCP_COLOR_PRESET, VCP_CONTRAST,
        VCP_GAIN_B, VCP_GAIN_G, VCP_GAIN_R, VCP_INPUT_SOURCE, VCP_POWER_MODE, VCP_SCALING_MODE,
    },
    tested_cool_settings, AuraStatus, CoolingMode, KeyboardState, Profile,
};

use crate::controls;
use crate::cooling::CoolingRequest;
use crate::hardware::{
    complete_action_work, complete_refresh_work, merge_display_snapshot, ui_preset_to_vcp, Action,
    ActionExecution, ActionOutcome, DisplayRefreshSelection, HardwareQueue, PendingTopologyChange,
    QueuedAction, RefreshKind, Snapshot, WorkItem,
};
use crate::telemetry::DemoTelemetryHint;
use crate::AppWindow;

const DEMO_TEMPS: [u8; 8] = [40, 50, 55, 60, 65, 70, 80, 88];
const BALANCED_CPU_PWM: [u8; 8] = [18, 30, 44, 66, 108, 154, 224, 255];
const BALANCED_GPU_PWM: [u8; 8] = [16, 28, 42, 62, 102, 150, 224, 255];
const PERFORMANCE_PWM: [u8; 8] = [32, 46, 68, 96, 138, 184, 234, 255];
const QUIET_PWM: [u8; 8] = [12, 20, 32, 50, 84, 132, 224, 255];

fn make_curve(fan_name: &str, pwm: [u8; 8], enabled: bool) -> FanCurveProfile {
    FanCurveProfile {
        fan_name: fan_name.into(),
        pwm,
        temp: DEMO_TEMPS,
        enabled,
    }
}

fn default_curves_for_profile(profile: u32) -> Vec<FanCurveProfile> {
    let (cpu_pwm, gpu_pwm) = match profile {
        1 => (PERFORMANCE_PWM, PERFORMANCE_PWM),
        2 => (QUIET_PWM, QUIET_PWM),
        _ => (BALANCED_CPU_PWM, BALANCED_GPU_PWM),
    };
    vec![
        make_curve("CPU", cpu_pwm, false),
        make_curve("GPU", gpu_pwm, false),
    ]
}

fn profile_watt_defaults(profile: Profile) -> (i32, i32, i32) {
    match profile {
        Profile::Quiet | Profile::LowPower => (28, 35, 45),
        Profile::Balanced | Profile::Custom => (45, 65, 80),
        Profile::Performance => (65, 80, 90),
    }
}

fn lenovo_capabilities() -> MonitorCapabilities {
    MonitorCapabilities {
        raw: "(prot(monitor)type(lcd)model(L24i-4A)cmds(01 02 03 07 0C E3 F3)vcp(10 12 14(01 05 06 08 0B) 16 18 1A 60(0F 11 12) 62 86(01 02 03) 8D D6(01 04))mccs_ver(2.1))".into(),
        model_name: Some("L24i-4A".into()),
        mccs_version: Some("2.1".into()),
        supported_vcp: vec![
            VCP_BRIGHTNESS,
            VCP_CONTRAST,
            VCP_COLOR_PRESET,
            VCP_GAIN_R,
            VCP_GAIN_G,
            VCP_GAIN_B,
            VCP_INPUT_SOURCE,
            VCP_AUDIO_VOLUME,
            VCP_SCALING_MODE,
            VCP_AUDIO_MUTE,
            VCP_POWER_MODE,
        ],
        color_presets: vec![
            (0x06, "Native".into()),
            (0x05, "6500K Warm".into()),
            (0x01, "sRGB".into()),
            (0x08, "9300K Cool".into()),
            (0x0B, "User Custom".into()),
        ],
        input_sources: vec![
            (0x11, "HDMI-1".into()),
            (0x12, "HDMI-2".into()),
            (0x0F, "DisplayPort-1".into()),
        ],
        scaling_modes: vec![
            (0x01, "No Scaling".into()),
            (0x02, "Max Image".into()),
            (0x03, "Aspect Ratio".into()),
        ],
        power_modes: vec![0x01, 0x04],
        supports_audio: true,
        partial_or_missing_caps: false,
    }
}

fn dell_capabilities() -> MonitorCapabilities {
    MonitorCapabilities {
        raw: "(prot(monitor)type(lcd)model(U2723QE)cmds(01 02 03 07 0C E3 F3)vcp(10 12 14(01 05 06 08 0B) 16 18 1A 60(0F 11 19) 86(01 02 03) D6(01 04))mccs_ver(2.2))".into(),
        model_name: Some("U2723QE".into()),
        mccs_version: Some("2.2".into()),
        supported_vcp: vec![
            VCP_BRIGHTNESS,
            VCP_CONTRAST,
            VCP_COLOR_PRESET,
            VCP_GAIN_R,
            VCP_GAIN_G,
            VCP_GAIN_B,
            VCP_INPUT_SOURCE,
            VCP_SCALING_MODE,
            VCP_POWER_MODE,
        ],
        color_presets: vec![
            (0x06, "Standard".into()),
            (0x05, "6500K Warm".into()),
            (0x01, "sRGB".into()),
            (0x08, "7500K Cool".into()),
            (0x0B, "User Custom".into()),
        ],
        input_sources: vec![
            (0x0F, "DisplayPort-1".into()),
            (0x19, "USB-C".into()),
            (0x11, "HDMI-1".into()),
        ],
        scaling_modes: vec![
            (0x01, "No Scaling".into()),
            (0x02, "Fill Aspect".into()),
            (0x03, "1:1 Centered".into()),
        ],
        power_modes: vec![0x01, 0x04],
        supports_audio: false,
        partial_or_missing_caps: false,
    }
}

fn sample_externals() -> Vec<ExternalDisplaySnapshot> {
    vec![
        ExternalDisplaySnapshot {
            id: "HDMI-1".into(),
            drm_device: Some("card1".into()),
            attachment_revision: 1,
            name: "Lenovo L24i-4A (HDMI-1)".into(),
            edid_vendor: "LEN".into(),
            edid_model: "LEN L24i-4A".into(),
            edid_serial: "DEMO-L24I-001".into(),
            edid_product_code: 0x62D8,
            edid_serial_binary: 0x0102_0304,
            bus: Some(6),
            ddc_available: true,
            ddc_status: None,
            ddc_audio_supported: Some(true),
            ddc_volume: Some((50, false)),
            brightness: Some(75),
            contrast: Some(72),
            color_preset: Some(0x01),
            rgb_gain: Some((100, 100, 100)),
            rgb_gain_channels: (Some(100), Some(100), Some(100)),
            input_source: Some(0x11),
            scaling_mode: Some(0x01),
            refresh: Some((100, 60, 100)),
            refresh_mid: Some(75),
            orientation: Some(DisplayOrientation::Normal),
            current_mode_id: Some("1920x1080@100".into()),
            available_modes: vec![
                TopologyMode {
                    id: "1920x1080@100".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 100.0,
                },
                TopologyMode {
                    id: "1920x1080@75".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 75.0,
                },
                TopologyMode {
                    id: "1920x1080@60".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60.0,
                },
            ],
            mirror_group: Vec::new(),
            capabilities: Some(lenovo_capabilities()),
        },
        ExternalDisplaySnapshot {
            id: "DP-1".into(),
            drm_device: Some("card1".into()),
            attachment_revision: 1,
            name: "Dell U2723QE (DP-1)".into(),
            edid_vendor: "DEL".into(),
            edid_model: "DELL U2723QE".into(),
            edid_serial: "DEMO-U2723-002".into(),
            edid_product_code: 0x423A,
            edid_serial_binary: 0x0506_0708,
            bus: Some(7),
            ddc_available: true,
            ddc_status: None,
            ddc_audio_supported: Some(false),
            ddc_volume: None,
            brightness: Some(62),
            contrast: Some(75),
            color_preset: Some(0x05),
            rgb_gain: Some((100, 96, 92)),
            rgb_gain_channels: (Some(100), Some(96), Some(92)),
            input_source: Some(0x0F),
            scaling_mode: Some(0x01),
            refresh: Some((60, 60, 60)),
            refresh_mid: None,
            orientation: Some(DisplayOrientation::Normal),
            current_mode_id: Some("3840x2160@60".into()),
            available_modes: vec![
                TopologyMode {
                    id: "3840x2160@60".into(),
                    width: 3840,
                    height: 2160,
                    refresh_hz: 60.0,
                },
                TopologyMode {
                    id: "2560x1440@60".into(),
                    width: 2560,
                    height: 1440,
                    refresh_hz: 60.0,
                },
            ],
            mirror_group: Vec::new(),
            capabilities: Some(dell_capabilities()),
        },
    ]
}

fn demo_err(msg: impl Into<String>) -> zbus::Error {
    zbus::Error::Failure(msg.into())
}

/// In-memory simulated hardware and multi-monitor state used by `zervelith --demo`.
pub(crate) struct DemoState {
    profile: Profile,
    curves_by_profile: [Vec<FanCurveProfile>; 3],
    automation: PlatformAutomationState,
    gpu_state: GpuModeState,
    ppt_enabled: bool,
    spl: i32,
    sppt: i32,
    fppt: i32,
    nv_target: i32,
    nv_boost: i32,
    charge_limit: u8,
    overdrive: bool,
    keyboard: KeyboardState,
    builtin_brightness: i32,
    builtin_refresh: (i32, i32, i32),
    builtin_current_mode_id: String,
    builtin_modes: Vec<TopologyMode>,
    system_audio: (i32, bool),
    externals: Vec<ExternalDisplaySnapshot>,
}

impl Default for DemoState {
    fn default() -> Self {
        Self {
            profile: Profile::Balanced,
            curves_by_profile: [
                default_curves_for_profile(0),
                default_curves_for_profile(1),
                default_curves_for_profile(2),
            ],
            automation: PlatformAutomationState {
                change_on_ac: false,
                change_on_battery: true,
                profile_on_ac: 1,
                profile_on_battery: 2,
                disable_nvidia_powerd_on_battery: true,
                linked_epp: true,
            },
            gpu_state: GpuModeState {
                active_mode: 1,
                queued_mode: None,
                queued_dgpu_disable: None,
                queued_gpu_mux_mode: None,
                supported_modes: vec![0, 1, 2],
                restart_required: false,
            },
            ppt_enabled: true,
            spl: 45,
            sppt: 65,
            fppt: 80,
            nv_target: 87,
            nv_boost: 25,
            charge_limit: 80,
            overdrive: true,
            keyboard: KeyboardState {
                brightness: 2,
                brightness_levels: vec![0, 1, 2, 3],
                mode: 0,
                modes: vec![0, 1, 2, 10],
                static_color: Some((233, 84, 32)),
            },
            builtin_brightness: 68,
            builtin_refresh: (144, 60, 144),
            builtin_current_mode_id: "1920x1080@144".into(),
            builtin_modes: vec![
                TopologyMode {
                    id: "1920x1080@144".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 144.0,
                },
                TopologyMode {
                    id: "1920x1080@60".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60.0,
                },
            ],
            system_audio: (65, false),
            externals: sample_externals(),
        }
    }
}

impl DemoState {
    fn curves_slot(&self, profile: u32) -> Option<usize> {
        matches!(profile, 0..=2).then_some(profile as usize)
    }

    fn sync_telemetry_hint(&self, hint: &DemoTelemetryHint) {
        hint.profile.store(self.profile as u32, Ordering::Relaxed);
        let active_custom = self
            .curves_slot(self.profile as u32)
            .is_some_and(|slot| self.curves_by_profile[slot].iter().all(|c| c.enabled));
        hint.custom_fans.store(active_custom, Ordering::Relaxed);
    }

    pub(crate) fn display_snapshot(&self) -> DisplaySnapshot {
        let primary = self.externals.first();
        DisplaySnapshot {
            topology_backend: "Demo",
            supports_refresh_switch: true,
            supports_rotation: true,
            builtin_available: true,
            builtin_name: Some("Built-in Display (eDP-1)".into()),
            builtin_brightness: Some(self.builtin_brightness),
            builtin_brightness_actual: Some(self.builtin_brightness),
            builtin_brightness_note: None,
            builtin_mirror_group: Vec::new(),
            builtin_refresh: Some(self.builtin_refresh),
            builtin_current_mode_id: Some(self.builtin_current_mode_id.clone()),
            builtin_available_modes: self.builtin_modes.clone(),
            external_available: !self.externals.is_empty(),
            external_name: primary.map(|e| e.name.clone()),
            external_ddc_available: primary.is_some_and(|e| e.ddc_available),
            external_brightness: primary.and_then(|e| e.brightness),
            external_refresh: primary.and_then(|e| e.refresh),
            external_refresh_mid: primary.and_then(|e| e.refresh_mid),
            mirrored: false,
            contrast: primary.and_then(|e| e.contrast),
            color_preset: primary.and_then(|e| e.color_preset.map(i32::from)),
            rgb_gain: primary.and_then(|e| e.rgb_gain),
            volume: primary.and_then(|e| e.ddc_volume),
            ddc_audio_supported: primary.is_some_and(|e| e.ddc_audio_supported == Some(true)),
            system_audio: Some(self.system_audio),
            external_displays: self.externals.clone(),
        }
    }

    pub(crate) fn hardware_snapshot(&self) -> Snapshot {
        let p = self.profile as u32;
        let curves = self
            .curves_slot(p)
            .map(|slot| self.curves_by_profile[slot].clone());
        let active_custom = curves.as_ref().is_some_and(|c| c.iter().all(|f| f.enabled));
        Snapshot {
            profile: Some(self.profile),
            choices: vec![0, 1, 2],
            asus_present: true,
            power_profiles_only: false,
            automation: Some(self.automation),
            gpu_state: Some(self.gpu_state.clone()),
            ppt_enabled: Some(self.ppt_enabled),
            cpu_spec: Some((15, 65, 1)),
            sppt_spec: Some((25, 80, 1)),
            fppt_spec: Some((30, 90, 1)),
            gpu_spec: Some((75, 87, 1)),
            nv_boost_spec: Some((5, 25, 1)),
            builtin_available: true,
            builtin_name: Some("Built-in Display (eDP-1)".into()),
            builtin_brightness: Some(self.builtin_brightness),
            builtin_brightness_actual: Some(self.builtin_brightness),
            builtin_brightness_note: None,
            builtin_current_mode_id: Some(self.builtin_current_mode_id.clone()),
            builtin_available_modes: self.builtin_modes.clone(),
            builtin_refresh: Some(self.builtin_refresh),
            custom_fans: Some(active_custom),
            fan_curves: curves,
            fan_support: Some(FanLayoutSupport::Supported2Fan {
                active_custom,
                reset_supported: true,
            }),
            asusd_version: Some("6.5.0".into()),
            spl: Some(self.spl),
            sppt: Some(self.sppt),
            fppt: Some(self.fppt),
            nv_target: Some(self.nv_target),
            nv_boost: Some(self.nv_boost),
            limit: Some(self.charge_limit),
            one_shot_charge_supported: true,
            overdrive: Some(self.overdrive),
            aura_status: Some(AuraStatus::Available(self.keyboard.clone())),
        }
    }

    fn find_external_mut(
        &mut self,
        target: Option<&DisplayTarget>,
    ) -> zbus::Result<&mut ExternalDisplaySnapshot> {
        let Some(target) = target else {
            return self
                .externals
                .first_mut()
                .ok_or_else(|| demo_err("No demo monitor available"));
        };
        self.externals
            .iter_mut()
            .find(|ext| ext.target() == *target)
            .ok_or_else(|| demo_err("Selected demo monitor no longer matches"))
    }

    fn set_profile(&mut self, next: Profile) {
        self.profile = next;
        let (spl, sppt, fppt) = profile_watt_defaults(next);
        self.spl = spl;
        self.sppt = sppt;
        self.fppt = fppt;
    }

    fn apply_cooling_request(
        &mut self,
        request: CoolingRequest,
        queue: &HardwareQueue,
    ) -> zbus::Result<()> {
        let set_enabled = |curves: &mut Vec<FanCurveProfile>, enabled| {
            curves.iter_mut().for_each(|curve| curve.enabled = enabled);
        };
        let mode = match request {
            CoolingRequest::Mode(mode) => mode,
            CoolingRequest::EndMode => {
                self.set_profile(Profile::Balanced);
                self.ppt_enabled = false;
                set_enabled(&mut self.curves_by_profile[0], false);
                queue.set_demo_mode_shown(None);
                return Ok(());
            }
            CoolingRequest::FirmwareCurve => {
                let slot = self.profile as usize;
                self.curves_by_profile[slot] = default_curves_for_profile(self.profile as u32);
                set_enabled(&mut self.curves_by_profile[slot], true);
                queue.set_demo_mode_shown(None);
                return Ok(());
            }
            CoolingRequest::PutBack => {
                return Err(demo_err("Nothing else changes the cooling in demo mode"))
            }
        };
        self.set_profile(match mode {
            CoolingMode::Cool => Profile::Balanced,
            CoolingMode::Quiet => Profile::Quiet,
            CoolingMode::Fast => Profile::Performance,
        });
        let slot = self.profile as usize;
        self.ppt_enabled = false;
        set_enabled(&mut self.curves_by_profile[slot], false);
        if mode == CoolingMode::Cool {
            if let Some(cool) = tested_cool_settings(Some("FA507NU")) {
                self.curves_by_profile[slot] = cool.curves;
                self.ppt_enabled = true;
                (self.spl, self.sppt, self.fppt) = (25, 35, 35);
            }
        }
        queue.set_demo_mode_shown(Some((mode, self.profile as u32)));
        Ok(())
    }

    pub(crate) fn apply_action(
        &mut self,
        action: &Action,
        queue: &HardwareQueue,
        hint: &DemoTelemetryHint,
    ) -> ActionExecution {
        let mut outcome = ActionOutcome::Done;
        let mut linked_result = None;
        let mut automation_readback = None;
        let mut fan_readback = None;
        let mut gpu_refresh = None;
        let mut resolved_target = None;
        let mut step_ext_update = None;
        let mut rgb_switched_user = false;
        let mut rgb_preset_applied = None;

        let result: zbus::Result<()> = match action {
            Action::Refresh => Ok(()),
            Action::CycleProfile => {
                let order = [Profile::Balanced, Profile::Performance, Profile::Quiet];
                let idx = order.iter().position(|&p| p == self.profile).unwrap_or(0);
                let next = order[(idx + 1) % order.len()];
                self.set_profile(next);
                outcome = ActionOutcome::Profile(next);
                Ok(())
            }
            Action::Profile(id) => match Profile::from_u32(*id) {
                Some(p)
                    if matches!(p, Profile::Balanced | Profile::Performance | Profile::Quiet) =>
                {
                    self.set_profile(p);
                    Ok(())
                }
                _ => Err(demo_err("Profile is unavailable in demo mode")),
            },
            Action::FanPreset(profile, enabled) => match self.curves_slot(*profile) {
                Some(slot) => {
                    if *enabled {
                        match build_responsive_fan_curves(&self.curves_by_profile[slot]) {
                            Ok(next) => {
                                self.curves_by_profile[slot] = next;
                            }
                            Err(err) => {
                                return ActionExecution {
                                    outcome,
                                    linked_result,
                                    automation_readback,
                                    fan_readback: Some(self.curves_by_profile[slot].clone()),
                                    gpu_refresh,
                                    resolved_target,
                                    step_ext_update,
                                    rgb_switched_user,
                                    rgb_preset_applied,
                                    result: Err(err),
                                };
                            }
                        }
                    } else {
                        for curve in &mut self.curves_by_profile[slot] {
                            curve.enabled = false;
                        }
                    }
                    let updated = self.curves_by_profile[slot].clone();
                    queue.set_fan_baseline(Some((*profile, updated.clone())));
                    fan_readback = Some(updated);
                    Ok(())
                }
                None => Err(demo_err("Profile does not expose customizable fan curves")),
            },
            Action::NamedFanPreset(profile, preset) => match self.curves_slot(*profile) {
                Some(slot) => {
                    let next = preset.curves(true).to_vec();
                    self.curves_by_profile[slot] = next.clone();
                    queue.set_fan_baseline(Some((*profile, next.clone())));
                    fan_readback = Some(next);
                    Ok(())
                }
                None => Err(demo_err("Profile does not expose customizable fan curves")),
            },
            Action::RestoreSavedUserCurves(profile) => match self.curves_slot(*profile) {
                Some(slot) => {
                    let updated = self.curves_by_profile[slot].clone();
                    queue.set_fan_baseline(Some((*profile, updated.clone())));
                    fan_readback = Some(updated);
                    Ok(())
                }
                None => Err(demo_err("Profile does not expose customizable fan curves")),
            },
            Action::AutomaticWithoutLimits(profile) => match self.curves_slot(*profile) {
                Some(slot) => {
                    self.ppt_enabled = false;
                    for curve in &mut self.curves_by_profile[slot] {
                        curve.enabled = false;
                    }
                    let updated = self.curves_by_profile[slot].clone();
                    queue.set_fan_baseline(Some((*profile, updated.clone())));
                    fan_readback = Some(updated);
                    Ok(())
                }
                None => Err(demo_err("Profile does not expose customizable fan curves")),
            },
            Action::Cooling(request) => self.apply_cooling_request(*request, queue),
            Action::RepairCooling { .. } => Err(demo_err(
                "Demo fans never disagree, so there is nothing to repair",
            )),
            Action::ResetFanCurves(profile) => match self.curves_slot(*profile) {
                Some(slot) => {
                    self.curves_by_profile[slot] = default_curves_for_profile(*profile);
                    let updated = self.curves_by_profile[slot].clone();
                    queue.set_fan_baseline(Some((*profile, updated.clone())));
                    fan_readback = Some(updated);
                    Ok(())
                }
                None => Err(demo_err("Profile does not expose customizable fan curves")),
            },
            Action::ApplyFanCurves {
                profile,
                edits,
                enable,
                ..
            } => match self.curves_slot(*profile) {
                Some(slot) => {
                    let current = &self.curves_by_profile[slot];
                    let mut merged = merge_baseline_with_edits(current, edits);
                    for curve in &mut merged {
                        curve.enabled = *enable;
                    }
                    let validation = validate_fan_curves(&merged).and_then(|()| {
                        if *enable {
                            validate_hot_fan_duty(&merged)
                        } else {
                            Ok(())
                        }
                    });
                    match validation {
                        Ok(()) => {
                            self.curves_by_profile[slot] = merged.clone();
                            queue.set_fan_baseline(Some((*profile, merged.clone())));
                            fan_readback = Some(merged);
                            Ok(())
                        }
                        Err(err) => {
                            fan_readback = Some(current.clone());
                            Err(err)
                        }
                    }
                }
                None => Err(demo_err("Profile does not expose customizable fan curves")),
            },
            Action::GpuMode(mode) => {
                if !self.gpu_state.supported_modes.contains(mode) {
                    Err(demo_err("Unsupported GPU mode"))
                } else {
                    self.gpu_state.queued_mode =
                        (*mode != self.gpu_state.active_mode).then_some(*mode);
                    self.gpu_state.restart_required = *mode != self.gpu_state.active_mode;
                    gpu_refresh = Some(self.gpu_state.clone());
                    Ok(())
                }
            }
            Action::CancelGpu => {
                self.gpu_state.queued_mode = None;
                self.gpu_state.restart_required = false;
                gpu_refresh = Some(self.gpu_state.clone());
                Ok(())
            }
            Action::CpuTuning { enabled, .. } => {
                self.ppt_enabled = *enabled;
                Ok(())
            }
            Action::CpuLimit { watts, .. } => {
                self.spl = (*watts).clamp(15, 65);
                Ok(())
            }
            Action::SpptLimit { watts, .. } => {
                self.sppt = (*watts).clamp(25, 80);
                Ok(())
            }
            Action::FpptLimit { watts, .. } => {
                self.fppt = (*watts).clamp(30, 90);
                Ok(())
            }
            Action::GpuTemperature(deg) => {
                self.nv_target = (*deg).clamp(75, 87);
                Ok(())
            }
            Action::NvBoost(watts) => {
                self.nv_boost = (*watts).clamp(5, 25);
                Ok(())
            }
            Action::ChargeLimit(limit) => {
                self.charge_limit = (*limit).clamp(20, 100);
                Ok(())
            }
            Action::OneShotCharge => Ok(()),
            Action::AcAutomation(enabled, profile) => {
                self.automation.change_on_ac = *enabled;
                if *enabled {
                    self.automation.profile_on_ac = *profile;
                }
                automation_readback = Some(self.automation);
                Ok(())
            }
            Action::BatteryAutomation(enabled, profile) => {
                self.automation.change_on_battery = *enabled;
                if *enabled {
                    self.automation.profile_on_battery = *profile;
                }
                automation_readback = Some(self.automation);
                Ok(())
            }
            Action::DisableNvidiaOnBattery(enabled) => {
                self.automation.disable_nvidia_powerd_on_battery = *enabled;
                Ok(())
            }
            Action::LinkedEpp(enabled) => {
                self.automation.linked_epp = *enabled;
                Ok(())
            }
            Action::PanelOverdrive(enabled) => {
                self.overdrive = *enabled;
                Ok(())
            }
            Action::Brightness(level) => {
                self.keyboard.brightness = (*level).min(3);
                Ok(())
            }
            Action::AuraMode(mode) => {
                self.keyboard.mode = *mode;
                Ok(())
            }
            Action::AuraColor(color) => {
                self.keyboard.mode = 0;
                self.keyboard.static_color = Some(*color);
                Ok(())
            }
            Action::BuiltinBrightness(value) => {
                self.builtin_brightness = (*value).clamp(5, 100);
                Ok(())
            }
            Action::StepLaptopBrightness(delta) => {
                let next = (self.builtin_brightness + *delta).clamp(5, 100);
                self.builtin_brightness = next;
                outcome = ActionOutcome::BuiltinBrightness(next);
                Ok(())
            }
            Action::BuiltinRefresh(sel) => {
                match sel {
                    DisplayRefreshSelection::Rate(hz) => {
                        let (_, low, high) = self.builtin_refresh;
                        let target_hz = if *hz <= low { low } else { high };
                        self.builtin_refresh = (target_hz, low, high);
                        self.builtin_current_mode_id = format!("1920x1080@{target_hz}");
                    }
                    DisplayRefreshSelection::Mode(id) => {
                        if let Some(mode) = self.builtin_modes.iter().find(|m| m.id == *id) {
                            let hz = mode.refresh_hz.round() as i32;
                            self.builtin_refresh =
                                (hz, self.builtin_refresh.1, self.builtin_refresh.2);
                            self.builtin_current_mode_id = mode.id.clone();
                        }
                    }
                }
                outcome = ActionOutcome::Topology(TopologyApplyStatus::Applied);
                Ok(())
            }
            Action::StepMonitorBrightness(delta) => {
                if let Some(first) = self.externals.first_mut() {
                    let target = first.target();
                    let floor = queue.floor_for_target(&target);
                    let cur_ui = first
                        .brightness
                        .map_or(50, |hw| controls::ddc_to_ui_brightness(hw, floor));
                    let next_ui = (cur_ui + *delta).clamp(0, 100);
                    let next_hw = controls::ui_brightness_to_ddc(next_ui, floor);
                    first.brightness = Some(next_hw);
                    resolved_target = Some(target.clone());
                    step_ext_update = Some((target, next_hw));
                    outcome = ActionOutcome::Brightness(next_ui);
                    Ok(())
                } else {
                    Err(demo_err("No external monitor in demo"))
                }
            }
            Action::LinkedBrightness(value) => {
                let builtin = (*value).clamp(5, 100);
                self.builtin_brightness = builtin;
                let mut updated = Vec::with_capacity(self.externals.len());
                for ext in &mut self.externals {
                    let target = ext.target();
                    let floor = queue.floor_for_target(&target);
                    let hw_val = controls::ui_brightness_to_ddc(*value, floor);
                    ext.brightness = Some(hw_val);
                    updated.push((target, hw_val));
                }
                linked_result = Some((Some(builtin), updated, Vec::new()));
                Ok(())
            }
            Action::DisplayBrightness { target, value } => {
                let floor = queue.floor_for_target(target);
                let hw_val = controls::ui_brightness_to_ddc(*value, floor);
                self.find_external_mut(Some(target))
                    .map(|ext| ext.brightness = Some(hw_val))
            }
            Action::DisplayRefresh { target, value } => {
                match self.find_external_mut(Some(target)) {
                    Ok(ext) => {
                        match value {
                            DisplayRefreshSelection::Rate(hz) => {
                                if let Some((_, low, high)) = ext.refresh {
                                    ext.refresh = Some((*hz, low, high));
                                }
                                if let Some(mode) = ext
                                    .available_modes
                                    .iter()
                                    .find(|m| m.refresh_hz.round() as i32 == *hz)
                                {
                                    ext.current_mode_id = Some(mode.id.clone());
                                }
                            }
                            DisplayRefreshSelection::Mode(id) => {
                                if let Some(mode) = ext.available_modes.iter().find(|m| m.id == *id)
                                {
                                    let hz = mode.refresh_hz.round() as i32;
                                    if let Some((_, low, high)) = ext.refresh {
                                        ext.refresh = Some((hz, low, high));
                                    }
                                    ext.current_mode_id = Some(mode.id.clone());
                                }
                            }
                        }
                        outcome = ActionOutcome::Topology(
                            zervelith_core::dbus::display::TopologyApplyStatus::Applied,
                        );
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            }
            Action::DisplayContrast { target, value } => self
                .find_external_mut(Some(target))
                .map(|ext| ext.contrast = Some((*value).clamp(0, 100))),
            Action::DisplayColorPreset { target, preset } => {
                let vcp = ui_preset_to_vcp(*preset);
                self.find_external_mut(Some(target))
                    .map(|ext| ext.color_preset = Some(vcp))
            }
            Action::DisplayColorPresetRaw { target, vcp } => self
                .find_external_mut(Some(target))
                .map(|ext| ext.color_preset = Some(*vcp)),
            Action::DisplayRgbChannel {
                target,
                channel,
                value,
            } => self.find_external_mut(Some(target)).map(|ext| {
                let clamped = (*value).clamp(0, 100);
                if ext.color_preset != Some(0x0B) {
                    ext.color_preset = Some(0x0B);
                    rgb_switched_user = true;
                }
                match channel {
                    RgbChannel::Red => ext.rgb_gain_channels.0 = Some(clamped),
                    RgbChannel::Green => ext.rgb_gain_channels.1 = Some(clamped),
                    RgbChannel::Blue => ext.rgb_gain_channels.2 = Some(clamped),
                }
                ext.rgb_gain = match ext.rgb_gain_channels {
                    (Some(r), Some(g), Some(b)) => Some((r, g, b)),
                    _ => None,
                };
            }),
            Action::DisplayRgbPreset {
                target,
                rgb: (r, g, b),
            } => self.find_external_mut(Some(target)).map(|ext| {
                if ext.color_preset != Some(0x0B) {
                    ext.color_preset = Some(0x0B);
                    rgb_switched_user = true;
                }
                let (rc, gc, bc) = ((*r).clamp(0, 100), (*g).clamp(0, 100), (*b).clamp(0, 100));
                ext.rgb_gain_channels = (Some(rc), Some(gc), Some(bc));
                ext.rgb_gain = Some((rc, gc, bc));
                rgb_preset_applied = Some(vec![("Red", rc), ("Green", gc), ("Blue", bc)]);
            }),
            Action::DisplayInput { target, vcp } => match self.find_external_mut(target.as_ref()) {
                Ok(ext) => {
                    ext.input_source = Some(*vcp);
                    resolved_target = Some(ext.target());
                    Ok(())
                }
                Err(err) => Err(err),
            },
            Action::DisplayScaling { target, vcp } => self
                .find_external_mut(Some(target))
                .map(|ext| ext.scaling_mode = Some(*vcp)),
            Action::MonitorVolume { target, value } => {
                self.find_external_mut(Some(target)).and_then(|ext| {
                    if ext.ddc_audio_supported != Some(true) {
                        return Err(demo_err("Monitor audio is unavailable on this display"));
                    }
                    let muted = ext.ddc_volume.is_some_and(|(_, m)| m);
                    ext.ddc_volume = Some(((*value).clamp(0, 100), muted));
                    Ok(())
                })
            }
            Action::MonitorMute { target, muted } => {
                self.find_external_mut(Some(target)).and_then(|ext| {
                    if ext.ddc_audio_supported != Some(true) {
                        return Err(demo_err("Monitor audio is unavailable on this display"));
                    }
                    let vol = ext.ddc_volume.map_or(50, |(v, _)| v);
                    ext.ddc_volume = Some((vol, *muted));
                    Ok(())
                })
            }
            Action::SystemVolume(value) => {
                self.system_audio.0 = (*value).clamp(0, 100);
                Ok(())
            }
            Action::SystemMute(muted) => {
                self.system_audio.1 = *muted;
                Ok(())
            }
            Action::DisplaySleep { target } => match self.find_external_mut(target.as_ref()) {
                Ok(ext) => {
                    resolved_target = Some(ext.target());
                    Ok(())
                }
                Err(err) => Err(err),
            },
            Action::DisplayOrientation { target, value } => {
                match (
                    DisplayOrientation::from_id(*value),
                    self.find_external_mut(Some(target)),
                ) {
                    (Some(orient), Ok(ext)) => {
                        ext.orientation = Some(orient);
                        outcome = ActionOutcome::Topology(
                            zervelith_core::dbus::display::TopologyApplyStatus::Applied,
                        );
                        Ok(())
                    }
                    (None, _) => Err(demo_err("Invalid display orientation")),
                    (_, Err(err)) => Err(err),
                }
            }
        };

        self.sync_telemetry_hint(hint);

        ActionExecution {
            outcome,
            linked_result,
            automation_readback,
            fan_readback,
            gpu_refresh,
            resolved_target,
            step_ext_update,
            rgb_switched_user,
            rgb_preset_applied,
            result,
        }
    }
}

/// Runs the interactive in-memory demo worker without probing or mutating real hardware.
pub fn run(queue: HardwareQueue, ui: Weak<AppWindow>, hint: Arc<DemoTelemetryHint>) {
    let mut state = DemoState::default();
    state.sync_telemetry_hint(&hint);
    let mut pending_topology: Option<PendingTopologyChange> = None;
    loop {
        let status = match queue.next_work() {
            WorkItem::Shutdown => break,
            WorkItem::Action(QueuedAction {
                action,
                sequence,
                request_id,
                ..
            }) => {
                let exec = state.apply_action(&action, &queue, &hint);
                complete_action_work(
                    &queue,
                    &ui,
                    &mut pending_topology,
                    action,
                    sequence,
                    request_id,
                    exec,
                )
            }
            WorkItem::Refresh(kind) => {
                let refresh_seq = queue.current_sequence();
                let force_ddc = matches!(kind, RefreshKind::Full);
                let disp = state.display_snapshot();
                let snapshot = state.hardware_snapshot();
                if let (Some(profile), Some(curves)) =
                    (snapshot.profile, snapshot.fan_curves.as_ref())
                {
                    queue.set_fan_baseline(Some((profile as u32, curves.clone())));
                }
                {
                    let mut cache = queue
                        .display_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let _ = merge_display_snapshot(&mut cache, disp, force_ddc);
                }
                complete_refresh_work(&queue, &ui, force_ddc, refresh_seq, snapshot, None, None)
            }
        };
        if status.is_err() {
            break;
        }
    }
    queue.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use zervelith_core::dbus::asus_client::FanCurveEdit;

    #[test]
    fn demo_state_updates_monitors_and_enforces_fan_safety_in_memory() {
        let queue = HardwareQueue::new_demo(controls::AppSettings::default());
        let hint = DemoTelemetryHint::default();
        let mut state = DemoState::default();

        let disp = state.display_snapshot();
        assert_eq!(disp.external_displays.len(), 2);
        assert_eq!(disp.external_displays[0].id, "HDMI-1");
        assert_eq!(disp.external_displays[1].id, "DP-1");

        // Linked brightness respects per-monitor DDC floor in memory without saving to disk.
        let target_hdmi = disp.external_displays[0].target();
        let key_hdmi = controls::monitor_target_settings_key(&target_hdmi);
        queue
            .update_settings(|s| {
                s.linked_brightness = true;
                s.ddc_min_floor.insert(key_hdmi.clone(), 20);
            })
            .unwrap();

        let linked = state.apply_action(&Action::LinkedBrightness(50), &queue, &hint);
        assert!(linked.result.is_ok());
        assert_eq!(state.builtin_brightness, 50);
        // 50% scaled above a 20% hardware floor = 20 + round(0.5 * 80) = 60%.
        assert_eq!(state.externals[0].brightness, Some(60));
        assert_eq!(state.externals[1].brightness, Some(50));

        // Fan curve validation uses the real safety floor rule (>=88% at 80C, 100% at 88C).
        let profile = state.profile as u32;
        let baseline = state.curves_by_profile[profile as usize].clone();
        let mut bad_points = [(None, None); 8];
        bad_points[6] = (None, Some(120));
        let bad_edit = state.apply_action(
            &Action::ApplyFanCurves {
                profile,
                baseline: baseline.clone(),
                edits: vec![FanCurveEdit {
                    fan_name: "CPU".into(),
                    points: bad_points,
                }],
                enable: true,
            },
            &queue,
            &hint,
        );
        assert!(bad_edit.result.is_err());

        // Cycling profile updates telemetry hint cleanly.
        let cycled = state.apply_action(&Action::CycleProfile, &queue, &hint);
        assert!(cycled.result.is_ok());
        assert_eq!(state.profile, Profile::Performance);
        assert_eq!(
            hint.profile.load(Ordering::Relaxed),
            Profile::Performance as u32
        );

        // Selecting a second monitor and modifying RGB auto-switches color preset to User Custom.
        let dp_target = disp.external_displays[1].target();
        let rgb = state.apply_action(
            &Action::DisplayRgbChannel {
                target: dp_target.clone(),
                channel: RgbChannel::Blue,
                value: 88,
            },
            &queue,
            &hint,
        );
        assert!(rgb.result.is_ok());
        assert!(rgb.rgb_switched_user);
        assert_eq!(state.externals[1].color_preset, Some(0x0B));
        assert_eq!(state.externals[1].rgb_gain_channels.2, Some(88));
        assert_eq!(state.externals[1].rgb_gain, Some((100, 96, 88)));

        // Switching refresh rate updates both refresh tuple and active mode ID.
        let refresh = state.apply_action(
            &Action::DisplayRefresh {
                target: target_hdmi,
                value: DisplayRefreshSelection::Rate(75),
            },
            &queue,
            &hint,
        );
        assert!(refresh.result.is_ok());
        assert_eq!(state.externals[0].refresh, Some((75, 60, 100)));
        assert_eq!(
            state.externals[0].current_mode_id.as_deref(),
            Some("1920x1080@75")
        );
    }

    #[test]
    fn demo_cooling_modes_change_profile_fans_and_limits_together() {
        let queue = HardwareQueue::new_demo(controls::AppSettings::default());
        let hint = DemoTelemetryHint::default();
        let mut state = DemoState::default();
        let mut request = |state: &mut DemoState, request| {
            state
                .apply_action(&Action::Cooling(request), &queue, &hint)
                .result
        };
        request(&mut state, CoolingRequest::Mode(CoolingMode::Cool)).unwrap();
        assert_eq!(state.profile, Profile::Balanced);
        assert!(state.ppt_enabled && state.curves_by_profile[0].iter().all(|c| c.enabled));
        assert_eq!((state.spl, state.sppt, state.fppt), (25, 35, 35));

        request(&mut state, CoolingRequest::Mode(CoolingMode::Fast)).unwrap();
        assert_eq!(state.profile, Profile::Performance);
        assert!(!state.ppt_enabled);

        request(&mut state, CoolingRequest::EndMode).unwrap();
        assert_eq!(state.profile, Profile::Balanced);
        assert!(state.curves_by_profile[0].iter().all(|c| !c.enabled));
    }

    #[test]
    fn demo_queue_and_ui_sync_end_to_end() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new_demo(controls::AppSettings::default());
        let state = DemoState::default();
        let disp = state.display_snapshot();
        let snap = state.hardware_snapshot();
        {
            let mut cache = queue.display_cache.lock().unwrap();
            let _ = merge_display_snapshot(&mut cache, disp, true);
        }
        let cache = queue.display_cache.lock().unwrap();
        let settings = queue.settings_snapshot();
        snap.display(&app, &cache, &settings, None, &queue);
        drop(cache);

        assert!(app.get_display_is_external());
        assert_eq!(app.get_external_display_count(), 2);
        assert_eq!(app.get_display_name().as_str(), "Lenovo L24i-4A (HDMI-1)");
        assert_eq!(app.get_status_summary_label().as_str(), "Demo · 2/2 DDC");

        queue.select_external_display(&app, 1);
        assert_eq!(app.get_display_name().as_str(), "Dell U2723QE (DP-1)");
        assert_eq!(app.get_selected_external_connector().as_str(), "DP-1");
    }
}
