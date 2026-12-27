use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
#[cfg(test)]
use zervelith_core::dbus::display::DdcAccessStatus;
use zervelith_core::{
    dbus::asus_client::{
        AutomationApplyReport, FanCurveEdit, FanCurveProfile, FanLayoutSupport, GpuModeState,
        PlatformAutomationState, TuningContext,
    },
    dbus::display::{
        DisplayClient, DisplaySnapshot, DisplayTarget, ExternalDisplaySnapshot,
        MonitorCapabilities, RgbChannel, TopologyApplyStatus, TopologyMode, VcpWriteStatus,
    },
    ddcci_linux::{
        VCP_CONTRAST, VCP_GAIN_B, VCP_GAIN_G, VCP_GAIN_R, VCP_INPUT_SOURCE, VCP_POWER_MODE,
    },
    evaluate_fan_verification_state, format_asusd_layer_status, format_kernel_layer_status,
    kernel_fan_modes, now_unix_ms,
    platform::PowerProfilesClient,
    AsusDbusClient, AuraStatus, BatteryScanner, CpuPowerLimits, DiagnosticsStore,
    FanOperationRecord, FanPresetKind, FanVerificationState, PowerLimitContext, PowerLimitState,
    Profile, ThermalIncident, UserCurveBackupStore,
};

use crate::cooling::{self, CoolingControl, CoolingRequest};
use crate::{controls, fan_editor::FanEditorModel, preset_gate::PresetGate, AppWindow};

/// Part of the error for an edit that was undone, see `edit_fan_curves_keeping_limits`.
const CURVES_RESTORED: &str = "The previous curves were restored and read back";
/// The same, for everything that a cooling mode changes.
pub(crate) const SETTINGS_RESTORED: &str = "Your earlier settings are back";
const MAX_QUEUED_ACTIONS: usize = 16;
type FanBaseline = Option<(u32, Vec<FanCurveProfile>)>;
type LinkedBrightnessResult = (
    Option<i32>,
    Vec<(DisplayTarget, i32)>,
    Vec<String>,
    Vec<String>,
);
// Mutter's persistence prompt times out after 20 seconds. Allow a margin for
// compositor scheduling before treating the live mode as the final result.
const TOPOLOGY_CONFIRM_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshKind {
    Fast,
    Full,
}

impl RefreshKind {
    pub fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Full, _) | (_, Self::Full) => Self::Full,
            (Self::Fast, Self::Fast) => Self::Fast,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    Done,
    Completed(String),
    Profile(Profile),
    Brightness(i32),
    BuiltinBrightness(i32),
    PartiallyApplied { detail: String },
    AcceptedUnverified { detail: String },
    Topology(TopologyApplyStatus),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeState {
    Confirmed,
    /// `asusd` stored the value, which does not prove the firmware follows it.
    Accepted,
    PartiallyApplied,
    RejectedBeforeWrite,
    /// The change failed and the previous values were restored and read back.
    Restored,
    OutcomeUnknown,
    PendingConfirmation,
}

impl OutcomeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Accepted => "accepted",
            Self::PartiallyApplied => "partial",
            Self::RejectedBeforeWrite => "rejected",
            Self::Restored => "restored",
            Self::OutcomeUnknown => "unknown",
            Self::PendingConfirmation => "pending",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionTarget {
    Global,
    Profile(u32),
    BuiltinDisplay,
    ExternalMonitor(String),
    LinkedDisplays,
    Keyboard,
    Battery,
}

impl ActionTarget {
    pub fn as_label(&self) -> String {
        match self {
            Self::Global => "system".into(),
            Self::Profile(p) => format!("profile:{p}"),
            Self::BuiltinDisplay => "builtin".into(),
            Self::ExternalMonitor(conn) => format!("monitor:{conn}"),
            Self::LinkedDisplays => "linked-displays".into(),
            Self::Keyboard => "keyboard".into(),
            Self::Battery => "battery".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PropKey {
    BuiltinBrightness,
    BuiltinRefresh,
    LinkedBrightness,
    DisplayBrightness(Option<String>),
    DisplayRefresh(Option<String>),
    DisplayContrast(Option<String>),
    DisplayColorPreset(Option<String>),
    DisplayRgb(Option<String>),
    DisplayRgbChannel(String, RgbChannel),
    DisplayInput(Option<String>),
    DisplayScaling(Option<String>),
    DisplayOrientation(Option<String>),
    MonitorVolume(Option<DisplayTarget>),
    MonitorMute(DisplayTarget),
    SystemVolume,
    SystemMute,
    Profile,
    ChargeLimit,
    FanCurves(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResultReport {
    pub sequence: u64,
    pub target: ActionTarget,
    pub state: OutcomeState,
    pub label: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RequestState {
    Queued,
    Started,
    TimedOutAfterStart,
    Finished(Result<ActionOutcome, String>),
    Expired,
}

pub(crate) struct QueuedAction {
    pub(crate) action: Action,
    pub(crate) sequence: u64,
    pub(crate) request_id: Option<u64>,
    pub(crate) deadline: Option<Instant>,
}

pub(crate) enum WorkItem {
    Action(QueuedAction),
    Refresh(RefreshKind),
    Shutdown,
}

#[derive(Default)]
struct QueueState {
    shutdown: bool,
    next_request_id: u64,
    next_sequence: u64,
    actions: VecDeque<QueuedAction>,
    requests: HashMap<u64, RequestState>,
    latest_prop_seq: HashMap<PropKey, u64>,
    draft_prop_seq: HashMap<PropKey, u64>,
    pending_refresh: Option<RefreshKind>,
    refresh_in_flight: Option<RefreshKind>,
    action_in_flight: bool,
    resync_before_next_action: bool,
}

impl QueueState {
    fn remove_queued_request(&mut self, request_id: u64) {
        if let Some(pos) = self
            .actions
            .iter()
            .position(|item| item.request_id == Some(request_id))
        {
            self.actions.remove(pos);
        }
    }
}

#[derive(Default)]
pub(crate) struct DisplaySelectionState {
    pub(crate) topology_backend: &'static str,
    pub(crate) supports_refresh_switch: bool,
    pub(crate) supports_rotation: bool,
    pub(crate) externals: Vec<ExternalDisplaySnapshot>,
    pub(crate) selected_connector: Option<String>,
    pub(crate) ddc_polled: bool,
    pub(crate) mirrored: bool,
    pub(crate) system_audio: Option<(i32, bool)>,
    pub(crate) stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingConfirmationKind {
    InputSwitch,
    Standby,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingConfirmation {
    kind: PendingConfirmationKind,
    target: DisplayTarget,
    value: u16,
    caps_fingerprint: String,
    deadline: Instant,
}

impl DisplaySelectionState {
    fn selected_index(&self) -> usize {
        if let Some(conn) = &self.selected_connector {
            if let Some(idx) = self.externals.iter().position(|d| &d.id == conn) {
                return idx;
            }
        }
        0
    }

    fn selected_external(&self) -> Option<&ExternalDisplaySnapshot> {
        self.externals.get(self.selected_index())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ThermalRuntimeContext {
    pub(crate) diagnostics: Option<DiagnosticsStore>,
    pub(crate) user_curve_backups: UserCurveBackupStore,
    pub(crate) op_seq: u64,
    pub(crate) active_profile: Option<u32>,
    pub(crate) fan_state: FanVerificationState,
    pub(crate) requested_fan_mode: String,
    pub(crate) observed_asusd_custom: Option<bool>,
    pub(crate) kernel_modes: Option<[u8; 2]>,
    pub(crate) asusd_layer_text: String,
    pub(crate) kernel_layer_text: String,
    pub(crate) recovery_required: bool,
    pub(crate) last_verification_failed: bool,
    pub(crate) applying_fans: bool,
    /// Shown again if a fan change ends without a reading of its own.
    state_before_applying: FanVerificationState,
    pub(crate) spl_watts: Option<i32>,
    pub(crate) sppt_watts: Option<i32>,
    pub(crate) fppt_watts: Option<i32>,
    pub(crate) ppt_enabled: bool,
    pub(crate) power_limit_pending: bool,
    pub(crate) power_limit_epoch: u64,
    /// Measured power stayed above the limit since the last write.
    pub(crate) power_limit_ignored: bool,
    pub(crate) last_logged_snapshot_state:
        Option<(Option<u32>, FanVerificationState, Option<bool>)>,
    pub(crate) last_op_summary: String,
    pub(crate) fan_ops_history_summary: String,
    pub(crate) thermal_incidents_summary: String,
}

impl Default for ThermalRuntimeContext {
    fn default() -> Self {
        Self {
            diagnostics: None,
            user_curve_backups: UserCurveBackupStore::default(),
            op_seq: 0,
            active_profile: None,
            fan_state: FanVerificationState::Automatic,
            requested_fan_mode: "Automatic".into(),
            observed_asusd_custom: None,
            kernel_modes: None,
            asusd_layer_text: "Unavailable".into(),
            kernel_layer_text: "Unavailable".into(),
            recovery_required: false,
            last_verification_failed: false,
            applying_fans: false,
            state_before_applying: FanVerificationState::Automatic,
            spl_watts: None,
            sppt_watts: None,
            fppt_watts: None,
            ppt_enabled: false,
            power_limit_pending: false,
            power_limit_epoch: 0,
            power_limit_ignored: false,
            last_logged_snapshot_state: None,
            last_op_summary: "No fan operations logged yet".into(),
            fan_ops_history_summary: "No fan control operations logged yet".into(),
            thermal_incidents_summary: "No >90°C thermal incidents recorded".into(),
        }
    }
}

impl ThermalRuntimeContext {
    pub(crate) fn power_limit_context(&self, ac_online: Option<bool>) -> PowerLimitContext {
        PowerLimitContext {
            limits: self
                .spl_watts
                .filter(|spl| self.ppt_enabled && *spl > 0)
                .map(|spl| CpuPowerLimits {
                    spl,
                    sppt: self.sppt_watts,
                    fppt: self.fppt_watts,
                }),
            request_pending: self.power_limit_pending,
            profile: self.active_profile,
            ac_online,
            epoch: self.power_limit_epoch,
        }
    }
}

#[derive(Clone, Default)]
pub struct HardwareQueue {
    inner: Arc<(Mutex<QueueState>, Condvar)>,
    demo_mode: bool,
    auto_refresh: Arc<AtomicBool>,
    auto_refresh_epoch: Arc<AtomicU64>,
    pub(crate) display_cache: Arc<Mutex<DisplaySelectionState>>,
    settings: Arc<Mutex<controls::AppSettings>>,
    charge_available: Arc<AtomicBool>,
    profile_available: Arc<AtomicBool>,
    fan_baseline: Arc<Mutex<FanBaseline>>,
    pub(crate) fan_editor: Arc<Mutex<FanEditorModel>>,
    pub(crate) thermal_ctx: Arc<Mutex<ThermalRuntimeContext>>,
    preset_gate: Arc<Mutex<PresetGate>>,
    pub(crate) cooling: Arc<Mutex<CoolingControl>>,
    pending_confirmation: Arc<Mutex<Option<PendingConfirmation>>>,
    failed_brightness_draft: Arc<Mutex<Option<(DisplayTarget, i32)>>>,
}

impl HardwareQueue {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_settings(settings: controls::AppSettings) -> Self {
        let auto_refresh = settings.auto_refresh;
        let store = DiagnosticsStore::default();
        let backups = UserCurveBackupStore::load(&store.user_curves_path());
        let cooling = CoolingControl::load(store.cooling_path());
        let recent_ops = store.recent_fan_ops(5);
        let recent_inc = store.recent_incidents(5);
        let mut ctx = ThermalRuntimeContext {
            diagnostics: Some(store),
            user_curve_backups: backups,
            op_seq: recent_ops
                .last()
                .and_then(|op| op.op_id.strip_prefix("op-"))
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0),
            ..ThermalRuntimeContext::default()
        };
        if let Some(last) = recent_ops.last() {
            ctx.last_op_summary = format_fan_op_line(last);
        }
        ctx.fan_ops_history_summary = format_fan_ops_summary(&recent_ops);
        ctx.thermal_incidents_summary = format_incidents_summary(&recent_inc);
        Self {
            auto_refresh: Arc::new(AtomicBool::new(auto_refresh)),
            settings: Arc::new(Mutex::new(settings)),
            thermal_ctx: Arc::new(Mutex::new(ctx)),
            cooling: Arc::new(Mutex::new(cooling)),
            ..Self::default()
        }
    }

    /// Creates an isolated in-memory queue for `--demo` without persisting config writes.
    pub fn new_demo(settings: controls::AppSettings) -> Self {
        let auto_refresh = settings.auto_refresh;
        Self {
            demo_mode: true,
            auto_refresh: Arc::new(AtomicBool::new(auto_refresh)),
            settings: Arc::new(Mutex::new(settings)),
            ..Self::default()
        }
    }

    pub fn is_demo_mode(&self) -> bool {
        self.demo_mode
    }

    pub(crate) fn preset_gate(&self) -> MutexGuard<'_, PresetGate> {
        self.preset_gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn update_settings(
        &self,
        edit: impl FnOnce(&mut controls::AppSettings),
    ) -> std::io::Result<()> {
        if self.demo_mode {
            self.update_settings_with(edit, |_| Ok(()))
        } else {
            self.update_settings_with(edit, controls::save_settings)
        }
    }

    pub(crate) fn update_settings_with(
        &self,
        edit: impl FnOnce(&mut controls::AppSettings),
        save: impl FnOnce(&controls::AppSettings) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        let mut candidate = settings.clone();
        edit(&mut candidate);
        if candidate == *settings {
            return Ok(());
        }
        save(&candidate)?;
        if settings.auto_refresh != candidate.auto_refresh {
            self.auto_refresh_epoch.fetch_add(1, Ordering::Relaxed);
            self.auto_refresh
                .store(candidate.auto_refresh, Ordering::Release);
        }
        *settings = candidate;
        Ok(())
    }

    pub fn recover_settings(&self) -> std::io::Result<std::path::PathBuf> {
        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        controls::recover_settings(&settings)
    }

    pub fn settings_snapshot(&self) -> controls::AppSettings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn floor_for_target(&self, target: &DisplayTarget) -> i32 {
        controls::floor_for_target(&self.settings_snapshot(), target)
    }

    pub fn selected_monitor_settings_key(&self) -> Option<String> {
        let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        let ext = cache.externals.get(cache.selected_index())?;
        Some(controls::monitor_target_settings_key(&ext.target()))
    }

    pub fn selected_target(&self, app: &AppWindow) -> Option<DisplayTarget> {
        let conn = app.get_selected_external_connector();
        let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.stale {
            return None;
        }
        if !conn.is_empty() {
            return cache
                .externals
                .iter()
                .find(|e| e.id == conn.as_str())
                .map(ExternalDisplaySnapshot::target);
        }
        cache
            .selected_external()
            .map(ExternalDisplaySnapshot::target)
    }

    pub fn refresh_selected_floor_ui(&self, app: &AppWindow) {
        let settings = self.settings_snapshot();
        let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        let failed = self.failed_draft_for_selected(&cache);
        apply_display_cache_to_ui(app, &cache, &settings, failed);
    }

    fn failed_draft_for_selected(&self, cache: &DisplaySelectionState) -> Option<i32> {
        let sel = cache.selected_external()?.target();
        self.failed_brightness_draft
            .lock()
            .ok()
            .and_then(|g| g.as_ref().filter(|(t, _)| *t == sel).map(|(_, v)| *v))
    }

    fn set_failed_brightness_draft(&self, target: Option<(DisplayTarget, i32)>) {
        if let Ok(mut g) = self.failed_brightness_draft.lock() {
            *g = target;
        }
    }

    fn clear_failed_brightness_if_target(&self, target: &DisplayTarget) {
        if let Ok(mut g) = self.failed_brightness_draft.lock() {
            if g.as_ref().is_some_and(|(t, _)| t == target) {
                *g = None;
            }
        }
    }

    pub fn matches_selected_target(&self, app: &AppWindow, target: &DisplayTarget) -> bool {
        let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ext) = cache.selected_external() {
            return ext.target() == *target
                && (app.get_selected_external_connector().is_empty()
                    || app.get_selected_external_connector().as_str() == ext.id);
        }
        app.get_selected_external_connector().as_str() == target.connector
            && target.drm_device.is_none()
            && target.revision == 0
            && target.edid.is_none()
    }

    pub fn disarm_display_confirmations(&self, app: &AppWindow) {
        if let Ok(mut g) = self.pending_confirmation.lock() {
            *g = None;
        }
        app.set_display_input_armed(false);
        app.set_display_sleep_armed(false);
        app.set_display_pending_input_label("".into());
    }

    fn sync_confirmations_after_snapshot(&self, app: &AppWindow, cache: &DisplaySelectionState) {
        let valid = {
            let mut g = self
                .pending_confirmation
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let keep = g.as_ref().is_some_and(|pending| {
                if Instant::now() > pending.deadline {
                    return false;
                }
                let Some(ext) = cache.selected_external() else {
                    return false;
                };
                if !ext.ddc_available || ext.target() != pending.target {
                    return false;
                }
                caps_fingerprint(ext.capabilities.as_ref()) == pending.caps_fingerprint
                    && ext
                        .capabilities
                        .as_ref()
                        .is_some_and(|c| match pending.kind {
                            PendingConfirmationKind::InputSwitch => {
                                c.supports_discrete_value(VCP_INPUT_SOURCE, pending.value)
                            }
                            PendingConfirmationKind::Standby => {
                                c.supports_discrete_value(VCP_POWER_MODE, pending.value)
                            }
                        })
            });
            if !keep {
                *g = None;
            }
            keep
        };
        if !valid {
            app.set_display_input_armed(false);
            app.set_display_sleep_armed(false);
            app.set_display_pending_input_label("".into());
        }
    }

    pub fn trigger_input_confirmation(&self, app: &AppWindow, code: i32) -> Option<Action> {
        let Ok(vcp) = u16::try_from(code) else {
            self.disarm_display_confirmations(app);
            return None;
        };
        let (target, fp, label) = {
            let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
            let Some(ext) = cache.selected_external().filter(|e| e.ddc_available) else {
                drop(cache);
                self.disarm_display_confirmations(app);
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("No external monitor with active DDC/CI selected".into());
                return None;
            };
            let Some(caps) = ext.capabilities.as_ref() else {
                drop(cache);
                self.disarm_display_confirmations(app);
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Monitor input capabilities could not be verified".into());
                return None;
            };
            if !caps.supports_discrete_value(VCP_INPUT_SOURCE, vcp) {
                drop(cache);
                self.disarm_display_confirmations(app);
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Selected input source is not advertised by this monitor".into());
                return None;
            }
            let lbl = caps
                .input_sources
                .iter()
                .find(|(c, _)| *c == vcp)
                .map_or_else(|| format!("Input 0x{vcp:02X}"), |(_, l)| l.clone());
            (ext.target(), caps_fingerprint(Some(caps)), lbl)
        };

        let now = Instant::now();
        let mut guard = self
            .pending_confirmation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let confirmed = guard.as_ref().is_some_and(|p| {
            now <= p.deadline
                && p.kind == PendingConfirmationKind::InputSwitch
                && p.value == vcp
                && p.target == target
                && p.caps_fingerprint == fp
        });
        if confirmed {
            *guard = None;
            drop(guard);
            self.disarm_display_confirmations(app);
            return Some(Action::DisplayInput {
                target: Some(target),
                vcp,
            });
        }
        *guard = Some(PendingConfirmation {
            kind: PendingConfirmationKind::InputSwitch,
            target,
            value: vcp,
            caps_fingerprint: fp,
            deadline: now + Duration::from_secs(4),
        });
        drop(guard);
        app.set_display_sleep_armed(false);
        app.set_display_input_armed(true);
        app.set_display_pending_input_label(label.into());
        None
    }

    pub fn trigger_standby_confirmation(&self, app: &AppWindow) -> Option<Action> {
        let (target, fp) = {
            let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
            let Some(ext) = cache.selected_external().filter(|e| e.ddc_available) else {
                drop(cache);
                self.disarm_display_confirmations(app);
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("No external monitor with active DDC/CI selected".into());
                return None;
            };
            let Some(caps) = ext
                .capabilities
                .as_ref()
                .filter(|c| c.supports_discrete_value(VCP_POWER_MODE, 4))
            else {
                drop(cache);
                self.disarm_display_confirmations(app);
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Standby (VCP 0xD6) is not verified for this monitor".into());
                return None;
            };
            (ext.target(), caps_fingerprint(Some(caps)))
        };

        let now = Instant::now();
        let mut guard = self
            .pending_confirmation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let confirmed = guard.as_ref().is_some_and(|p| {
            now <= p.deadline
                && p.kind == PendingConfirmationKind::Standby
                && p.value == 4
                && p.target == target
                && p.caps_fingerprint == fp
        });
        if confirmed {
            *guard = None;
            drop(guard);
            self.disarm_display_confirmations(app);
            return Some(Action::DisplaySleep {
                target: Some(target),
            });
        }
        *guard = Some(PendingConfirmation {
            kind: PendingConfirmationKind::Standby,
            target,
            value: 4,
            caps_fingerprint: fp,
            deadline: now + Duration::from_secs(4),
        });
        drop(guard);
        app.set_display_input_armed(false);
        app.set_display_sleep_armed(true);
        app.set_display_pending_input_label("".into());
        None
    }

    pub fn retry_failed_brightness_action(&self, app: &AppWindow) -> Option<Action> {
        let target = self.selected_target(app)?;
        let val = self
            .failed_brightness_draft
            .lock()
            .ok()
            .and_then(|g| g.as_ref().filter(|(t, _)| *t == target).map(|(_, v)| *v))?;
        Some(Action::DisplayBrightness { target, value: val })
    }

    pub fn discard_failed_brightness_draft(&self, app: &AppWindow) {
        self.set_failed_brightness_draft(None);
        app.set_display_failed_brightness_draft(-1);
    }

    pub fn build_fan_curve_edits(
        &self,
        profile: u32,
        cpu_temps: &[i32],
        cpu_pwms: &[i32],
        gpu_temps: &[i32],
        gpu_pwms: &[i32],
    ) -> Result<(Vec<FanCurveProfile>, Vec<FanCurveEdit>), String> {
        let (parsed_cpu_t, parsed_cpu_p) = controls::parse_fan_curve_points(cpu_temps, cpu_pwms)?;
        let (parsed_gpu_t, parsed_gpu_p) = controls::parse_fan_curve_points(gpu_temps, gpu_pwms)?;

        let guard = self.fan_baseline.lock().unwrap_or_else(|e| e.into_inner());
        let Some((base_profile, ref baseline)) = *guard else {
            return Err("Refresh fan curves for the active profile before applying".into());
        };
        if base_profile != profile {
            return Err("Platform profile changed; refresh fan curves before applying".into());
        }
        let edits = ["CPU", "GPU"]
            .into_iter()
            .filter_map(|name| {
                let base = baseline.iter().find(|c| c.fan_name == name)?;
                let (temps, pwms, raw_temps, raw_pwms) = if name == "CPU" {
                    (cpu_temps, cpu_pwms, parsed_cpu_t, parsed_cpu_p)
                } else {
                    (gpu_temps, gpu_pwms, parsed_gpu_t, parsed_gpu_p)
                };
                let mut points = [(None, None); 8];
                let mut any = false;
                for i in 0..8 {
                    if temps[i] != i32::from(base.temp[i]) {
                        points[i].0 = Some(raw_temps[i]);
                        any = true;
                    }
                    if pwms[i] != controls::pwm_to_percent(base.pwm[i]) {
                        points[i].1 = Some(raw_pwms[i]);
                        any = true;
                    }
                }
                any.then(|| FanCurveEdit {
                    fan_name: name.into(),
                    points,
                })
            })
            .collect();
        Ok((baseline.clone(), edits))
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn seed_fan_editor_for_test(
        &self,
        app: &AppWindow,
        profile: Option<u32>,
        custom_fans: Option<bool>,
        curves: Option<&[FanCurveProfile]>,
        fan_curves_available: bool,
        fan_reset_available: bool,
        ppt_enabled: bool,
    ) {
        let now = Instant::now();
        if let (Some(p), Some(c)) = (profile, curves) {
            self.set_fan_baseline(Some((p, c.to_vec())));
        }
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.sync_hardware(
            profile,
            custom_fans,
            curves,
            fan_curves_available,
            fan_reset_available,
            ppt_enabled,
            now,
        );
        editor.push_to_ui(app, now);
    }

    #[cfg(test)]
    pub(crate) fn set_fan_baseline_for_test(&self, profile: u32, curves: Vec<FanCurveProfile>) {
        self.set_fan_baseline(Some((profile, curves)));
    }

    #[cfg(test)]
    pub(crate) fn seed_external_displays_for_test(&self, externals: Vec<ExternalDisplaySnapshot>) {
        self.display_cache.lock().unwrap().externals = externals;
    }

    pub fn sync_fan_editor_to_ui(&self, app: &AppWindow) {
        let editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_select_fan(&self, app: &AppWindow, idx: i32) {
        if let Some(fan) = crate::fan_editor::FanChannel::from_index(idx) {
            let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
            editor.select_fan(fan);
            editor.push_to_ui(app, Instant::now());
        }
    }

    pub fn fan_editor_select_point(&self, app: &AppWindow, idx: i32) {
        if let Ok(point) = usize::try_from(idx) {
            let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
            editor.select_point(point);
            editor.push_to_ui(app, Instant::now());
        }
    }

    pub fn fan_editor_step_point(&self, app: &AppWindow, delta: i32) {
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.step_selected_point(delta as isize);
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_click_plot(&self, app: &AppWindow, nx: f32, ny: f32) {
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.click_plot_at(nx, ny);
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_drag_plot(&self, app: &AppWindow, nx: f32, ny: f32) {
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.drag_selected_to(nx, ny);
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_nudge(&self, app: &AppWindow, dt: i32, dp: i32) {
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.nudge_selected(dt, dp);
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_set_numeric(&self, app: &AppWindow, temp: Option<i32>, pwm: Option<i32>) {
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.set_selected_numeric(temp, pwm);
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_discard(&self, app: &AppWindow) {
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.discard_edits();
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_disarm_reset(&self, app: &AppWindow) {
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.disarm_reset();
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_set_limit_edit(&self, app: &AppWindow, enabled: bool) {
        let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        editor.set_limit_edit(enabled);
        editor.push_to_ui(app, Instant::now());
    }

    pub fn fan_editor_build_apply_action(&self, app: &AppWindow) -> Result<Action, String> {
        let Ok(profile) = u32::try_from(app.get_profile_id()) else {
            return Err(
                "Wait for an active operating mode before applying custom fan curves".into(),
            );
        };
        let editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
        let (baseline, edits) = editor.build_edits(profile)?;
        if edits.is_empty() && app.get_custom_fans() {
            return Err("Custom fan curves already match the draft".into());
        }
        Ok(Action::ApplyFanCurves {
            profile,
            baseline,
            edits,
            enable: true,
        })
    }

    pub fn fan_editor_trigger_reset_action(
        &self,
        app: &AppWindow,
    ) -> Result<Option<Action>, String> {
        let Ok(profile) = u32::try_from(app.get_profile_id()) else {
            return Err("Wait for an active operating mode before resetting fan curves".into());
        };
        let now = Instant::now();
        let confirmed = {
            let mut editor = self.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
            let fire = editor.arm_or_confirm_reset(now);
            editor.push_to_ui(app, now);
            fire
        };
        Ok(confirmed.then_some(Action::ResetFanCurves(profile)))
    }

    pub(crate) fn set_fan_baseline(&self, next: Option<(u32, Vec<FanCurveProfile>)>) {
        if let Ok(mut guard) = self.fan_baseline.lock() {
            *guard = next;
        }
    }

    /// Call before queueing a fan change, so the worker cannot finish it first.
    pub(crate) fn fan_change_started(&self) {
        let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
        if !ctx.applying_fans {
            ctx.applying_fans = true;
            ctx.state_before_applying = ctx.fan_state;
            ctx.fan_state = FanVerificationState::Applying;
        }
    }

    /// Clears "Applying" if the change ended without `log_fan_operation`, for example because
    /// `asusd` could not be reached.
    pub(crate) fn fan_change_finished(&self) {
        let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
        if ctx.applying_fans {
            ctx.applying_fans = false;
            ctx.fan_state = ctx.state_before_applying;
            ctx.requested_fan_mode = ctx.fan_state.label().into();
        }
    }

    pub(crate) fn refresh_incident_summary(&self) {
        if let Ok(mut ctx) = self.thermal_ctx.lock() {
            if let Some(ref store) = ctx.diagnostics {
                let inc = store.recent_incidents(5);
                ctx.thermal_incidents_summary = format_incidents_summary(&inc);
            }
        }
    }

    pub(crate) fn push_fan_verification_to_ui(&self, app: &AppWindow) {
        let (state, asusd_layer, kernel_layer, last_op, has_backup, ops_hist, inc_hist) = {
            let ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
            let has_backup = ctx
                .active_profile
                .and_then(|p| ctx.user_curve_backups.get(p))
                .is_some();
            (
                ctx.fan_state,
                ctx.asusd_layer_text.clone(),
                ctx.kernel_layer_text.clone(),
                ctx.last_op_summary.clone(),
                has_backup,
                ctx.fan_ops_history_summary.clone(),
                ctx.thermal_incidents_summary.clone(),
            )
        };
        app.set_fan_sync_state(state.label().into());
        app.set_fan_sync_is_error(state.is_error());
        app.set_fan_asusd_layer(asusd_layer.into());
        app.set_fan_kernel_layer(kernel_layer.into());
        app.set_fan_last_op_summary(last_op.into());
        app.set_fan_has_user_backup(has_backup);
        app.set_fan_ops_history_summary(ops_hist.into());
        app.set_thermal_incidents_summary(inc_hist.into());
        self.push_cooling_to_ui(app);
    }

    pub(crate) fn power_limit_ignored(&self) -> bool {
        let ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
        ctx.power_limit_ignored
    }

    /// Takes the latest verdict from the power measurement. A new "ignored" is acted on at once.
    pub(crate) fn report_power_limit(&self, state: Option<PowerLimitState>, epoch: u64) {
        let ignored = state == Some(PowerLimitState::NotFollowed);
        let newly_ignored = {
            let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
            // A verdict about limits from before the last write says nothing about the new ones.
            let ignored = ignored && ctx.power_limit_epoch == epoch;
            let newly = ignored && !ctx.power_limit_ignored;
            ctx.power_limit_ignored = ignored;
            newly
        };
        if newly_ignored && self.settings_snapshot().keep_cooling {
            self.request_reconcile();
        }
    }

    /// Starts measuring again after limits were written outside an action.
    pub(crate) fn power_limits_rewritten(&self) {
        let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
        ctx.power_limit_epoch += 1;
        ctx.power_limit_ignored = false;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn log_fan_operation(
        &self,
        initiating_action: &str,
        profile_before: Option<u32>,
        profile_after: Option<u32>,
        curves: Option<&[FanCurveProfile]>,
        kernel_modes: Option<[u8; 2]>,
        err: Option<&str>,
    ) {
        let ac_online = zervelith_core::battery::system_ac_online();
        let battery_status = BatteryScanner::new().read_battery().and_then(|b| b.status);
        let recovery_attempted = err.is_some();
        let recovery_reason = err.map(str::to_string);
        let settings_restored = err.is_some_and(|msg| msg.contains(SETTINGS_RESTORED));
        let recovery_required =
            !settings_restored && err.is_some_and(|msg| msg.contains("unknown"));
        // Refused before any write, or undone and read back: the readings below are the state.
        let state_is_known = settings_restored
            || err.is_some_and(|msg| {
                msg.contains("nothing was changed") || msg.contains(CURVES_RESTORED)
            });
        let verification_failed = err.is_some() && !recovery_required && !state_is_known;

        let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
        ctx.applying_fans = false;
        ctx.recovery_required = recovery_required;
        ctx.last_verification_failed = verification_failed;
        ctx.active_profile = profile_after.or(profile_before);
        ctx.kernel_modes = kernel_modes;
        ctx.observed_asusd_custom = curves.map(|cs| !cs.is_empty() && cs.iter().all(|c| c.enabled));
        ctx.asusd_layer_text = format_asusd_layer_status(curves);
        ctx.kernel_layer_text = format_kernel_layer_status(kernel_modes);

        let has_saved_custom = ctx
            .active_profile
            .and_then(|p| ctx.user_curve_backups.get(p))
            .is_some();
        let state = evaluate_fan_verification_state(
            false,
            recovery_required,
            verification_failed,
            curves,
            kernel_modes,
            has_saved_custom,
        );
        ctx.fan_state = state;
        ctx.requested_fan_mode = state.label().into();
        ctx.op_seq += 1;
        let op_id = format!("op-{:06}", ctx.op_seq);
        let record = FanOperationRecord {
            op_id,
            timestamp_unix_ms: now_unix_ms(),
            initiating_action: initiating_action.into(),
            profile_before,
            profile_after,
            saved_curves: curves
                .map(|cs| cs.iter().map(Into::into).collect())
                .unwrap_or_default(),
            kernel_fan_modes: kernel_modes,
            ac_online,
            battery_status,
            recovery_attempted,
            recovery_reason,
            error: err.map(str::to_string),
            verification_state: state,
        };
        ctx.last_op_summary = format_fan_op_line(&record);
        ctx.last_logged_snapshot_state = Some((ctx.active_profile, state, ac_online));
        if let Some(ref store) = ctx.diagnostics {
            store.append_fan_op(&record);
            let recent = store.recent_fan_ops(5);
            ctx.fan_ops_history_summary = format_fan_ops_summary(&recent);
        }
    }

    /// Discards power evidence before a write that can change which limits are in force.
    fn power_limit_write_started(&self, action: &Action) {
        if action.affects_power_limits() {
            let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
            ctx.power_limit_pending = action.sets_cpu_power_limit();
            ctx.power_limit_epoch += 1;
        }
    }

    /// Records the values `asusd` accepted and restarts evidence collection after the write.
    fn power_limit_write_finished(&self, action: &Action, accepted: bool) {
        if action.affects_power_limits() {
            let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
            ctx.power_limit_pending = false;
            ctx.power_limit_epoch += 1;
            if accepted {
                match action {
                    Action::CpuTuning { enabled, .. } => ctx.ppt_enabled = *enabled,
                    Action::RepairCooling { .. } | Action::AutomaticWithoutLimits(_) => {
                        ctx.ppt_enabled = false;
                    }
                    Action::CpuLimit { watts, .. } => ctx.spl_watts = Some(*watts),
                    Action::SpptLimit { watts, .. } => ctx.sppt_watts = Some(*watts),
                    Action::FpptLimit { watts, .. } => ctx.fppt_watts = Some(*watts),
                    _ => {}
                }
            }
        }
    }

    pub(crate) fn reconcile_snapshot_thermal_context(&self, snapshot: &Snapshot) {
        let kernel_modes = kernel_fan_modes().ok();
        let ac_online = zervelith_core::battery::system_ac_online();
        let profile = snapshot.profile.map(|p| p as u32);
        let curves = snapshot.fan_curves.as_deref();

        let (prev_profile, should_log) = {
            let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
            let prev_profile = ctx.active_profile;
            ctx.active_profile = profile;
            ctx.spl_watts = snapshot.spl;
            ctx.sppt_watts = snapshot.sppt;
            ctx.fppt_watts = snapshot.fppt;
            ctx.ppt_enabled = snapshot.ppt_enabled == Some(true);
            ctx.kernel_modes = kernel_modes;
            ctx.observed_asusd_custom =
                curves.map(|cs| !cs.is_empty() && cs.iter().all(|c| c.enabled));
            ctx.asusd_layer_text = format_asusd_layer_status(curves);
            ctx.kernel_layer_text = format_kernel_layer_status(kernel_modes);

            let has_saved_custom = profile
                .and_then(|p| ctx.user_curve_backups.get(p))
                .is_some();
            let state = evaluate_fan_verification_state(
                ctx.applying_fans,
                ctx.recovery_required,
                ctx.last_verification_failed,
                curves,
                kernel_modes,
                has_saved_custom,
            );
            ctx.fan_state = state;
            ctx.requested_fan_mode = state.label().into();

            let next_key = (profile, state, ac_online);
            let changed = ctx
                .last_logged_snapshot_state
                .is_some_and(|prev| prev != next_key);
            if ctx.last_logged_snapshot_state.is_none() {
                ctx.last_logged_snapshot_state = Some(next_key);
                (prev_profile, false)
            } else {
                (prev_profile, changed)
            }
        };

        if should_log {
            self.log_fan_operation(
                "revalidation_state_change",
                prev_profile.or(profile),
                profile,
                curves,
                kernel_modes,
                None,
            );
        }
    }

    pub(crate) fn maybe_preserve_user_curve(&self, profile: u32, curves: &[FanCurveProfile]) {
        let mut ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
        if ctx
            .user_curve_backups
            .preserve_if_user_defined(profile, curves)
        {
            if let Some(ref store) = ctx.diagnostics {
                let _ = ctx.user_curve_backups.save(&store.user_curves_path());
            }
        }
    }

    pub(crate) fn take_preserved_user_curve(&self, profile: u32) -> Option<Vec<FanCurveProfile>> {
        let ctx = self.thermal_ctx.lock().unwrap_or_else(|e| e.into_inner());
        ctx.user_curve_backups.get(profile).map(|s| s.to_vec())
    }

    pub fn charge_available_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.charge_available)
    }

    pub fn profile_available_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.profile_available)
    }

    pub(crate) fn set_hardware_flags(&self, profile: bool, charge: bool) {
        self.profile_available.store(profile, Ordering::Relaxed);
        self.charge_available.store(charge, Ordering::Relaxed);
    }

    pub fn is_auto_refresh_enabled(&self) -> bool {
        self.auto_refresh.load(Ordering::Acquire)
    }

    fn auto_refresh_epoch(&self) -> u64 {
        self.auto_refresh_epoch.load(Ordering::Relaxed)
    }

    pub fn select_external_display(&self, app: &AppWindow, idx: usize) {
        self.disarm_display_confirmations(app);
        let settings = self.settings_snapshot();
        let mut cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        let Some(id) = cache.externals.get(idx).map(|ext| ext.id.clone()) else {
            return;
        };
        cache.selected_connector = Some(id);
        let failed = self.failed_draft_for_selected(&cache);
        apply_display_cache_to_ui(app, &cache, &settings, failed);
    }

    fn update_cached_target(
        &self,
        target: &DisplayTarget,
        update: impl FnOnce(&mut ExternalDisplaySnapshot),
    ) {
        let mut cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ext) = cache
            .externals
            .iter_mut()
            .find(|ext| ext.target() == *target)
        {
            update(ext);
        }
    }

    pub fn enqueue_action(&self, action: Action) -> Result<(), &'static str> {
        self.push_action(action, None, None).map(|_| ())
    }

    pub fn mark_draft_edited(&self, prop: PropKey) -> u64 {
        let mut state = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.next_sequence += 1;
        let seq = state.next_sequence;
        state.draft_prop_seq.insert(prop, seq);
        seq
    }

    pub fn current_sequence(&self) -> u64 {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_sequence
    }

    pub fn can_apply_prop_at(&self, prop: &PropKey, seq: u64) -> bool {
        let state = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        let newer_action = state
            .latest_prop_seq
            .get(prop)
            .is_some_and(|&latest| latest > seq);
        let newer_draft = state
            .draft_prop_seq
            .get(prop)
            .is_some_and(|&draft| draft > seq);
        !newer_action && !newer_draft
    }

    pub fn is_latest_for_ui(&self, action: &Action, seq: u64) -> bool {
        if let Action::DisplayRgbChannel { target, .. } = action {
            if !self.can_apply_prop_at(&PropKey::DisplayRgb(Some(target.connector.clone())), seq) {
                return false;
            }
        }
        let Some(prop) = action.prop_key() else {
            return true;
        };
        self.can_apply_prop_at(&prop, seq)
    }

    #[cfg(test)]
    fn push_tracked_action(
        &self,
        action: Action,
        deadline: Option<Instant>,
    ) -> Result<u64, &'static str> {
        let mut state = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.next_request_id += 1;
        let req_id = state.next_request_id;
        drop(state);
        self.push_action(action, Some(req_id), deadline)?;
        Ok(req_id)
    }

    #[cfg(test)]
    fn request_state_for_test(&self, req_id: u64) -> Option<RequestState> {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .requests
            .get(&req_id)
            .cloned()
    }

    pub fn execute_blocking(
        &self,
        action: Action,
        timeout: Duration,
    ) -> Result<ActionOutcome, String> {
        let deadline = Instant::now().checked_add(timeout);
        if matches!(action, Action::Refresh) {
            return if self.request_full_refresh() {
                Ok(ActionOutcome::Done)
            } else {
                Err("hardware worker is shutting down".into())
            };
        }

        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return Err("hardware worker is shutting down".into());
        }
        if state.actions.len() >= MAX_QUEUED_ACTIONS {
            return Err("hardware worker queue is full".into());
        }
        state.next_request_id += 1;
        let req_id = state.next_request_id;
        state.next_sequence += 1;
        let seq = state.next_sequence;
        if let Some(prop) = action.prop_key() {
            state.latest_prop_seq.insert(prop, seq);
        }
        state.requests.insert(req_id, RequestState::Queued);
        state.actions.push_back(QueuedAction {
            action,
            sequence: seq,
            request_id: Some(req_id),
            deadline,
        });
        cvar.notify_all();

        loop {
            match state.requests.get(&req_id) {
                Some(RequestState::Finished(_)) => {
                    let Some(RequestState::Finished(result)) = state.requests.remove(&req_id)
                    else {
                        unreachable!();
                    };
                    return result;
                }
                Some(RequestState::Expired) => {
                    state.requests.remove(&req_id);
                    return Err("Hardware request expired before execution".into());
                }
                Some(RequestState::Queued) => {
                    if state.shutdown {
                        state.remove_queued_request(req_id);
                        state.requests.remove(&req_id);
                        return Err("Hardware worker stopped".into());
                    }
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        state.remove_queued_request(req_id);
                        state.requests.remove(&req_id);
                        return Err("Hardware request expired before execution".into());
                    }
                }
                Some(RequestState::Started) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        state
                            .requests
                            .insert(req_id, RequestState::TimedOutAfterStart);
                        state.resync_before_next_action = true;
                        state.pending_refresh = Some(
                            state
                                .pending_refresh
                                .map_or(RefreshKind::Full, |k| k.merge(RefreshKind::Full)),
                        );
                        return Err("Hardware request started but its outcome is unknown".into());
                    }
                }
                Some(RequestState::TimedOutAfterStart) | None => {
                    return Err("Hardware worker stopped".into());
                }
            }

            state = match deadline {
                Some(d) => {
                    let remaining = d.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        continue;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    guard
                }
                None => cvar.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    fn push_action(
        &self,
        action: Action,
        request_id: Option<u64>,
        deadline: Option<Instant>,
    ) -> Result<(Option<u64>, u64), &'static str> {
        if matches!(action, Action::Refresh) {
            return if self.request_full_refresh() {
                Ok((None, 0))
            } else {
                Err("hardware worker is shutting down")
            };
        }

        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return Err("hardware worker is shutting down");
        }
        state.next_sequence += 1;
        let seq = state.next_sequence;
        if let Some(prop) = action.prop_key() {
            state.latest_prop_seq.insert(prop, seq);
        }
        if request_id.is_none() {
            if let Some(key) = action.coalesce_key() {
                if let Some(slot) = state.actions.back_mut().filter(|item| {
                    item.request_id.is_none() && item.action.coalesce_key().as_ref() == Some(&key)
                }) {
                    slot.action = action;
                    slot.sequence = seq;
                    cvar.notify_all();
                    return Ok((None, seq));
                }
            }
        }
        if state.actions.len() >= MAX_QUEUED_ACTIONS {
            return Err("hardware worker queue is full");
        }
        let assigned_id = if request_id.is_some() {
            request_id
        } else {
            None
        };
        if let Some(id) = assigned_id {
            state.requests.insert(id, RequestState::Queued);
        }
        state.actions.push_back(QueuedAction {
            action,
            sequence: seq,
            request_id: assigned_id,
            deadline,
        });
        cvar.notify_all();
        Ok((assigned_id, seq))
    }

    pub fn request_full_refresh(&self) -> bool {
        self.request_refresh(RefreshKind::Full)
    }

    pub fn request_reconcile(&self) {
        self.request_refresh(RefreshKind::Fast);
    }

    fn request_refresh(&self, kind: RefreshKind) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return false;
        }
        state.pending_refresh = Some(
            state
                .pending_refresh
                .map_or(kind, |existing| existing.merge(kind)),
        );
        cvar.notify_one();
        true
    }

    pub fn request_poll(&self) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown
            || state.refresh_in_flight.is_some()
            || state.action_in_flight
            || state.pending_refresh.is_some()
            || !state.actions.is_empty()
        {
            return;
        }
        state.pending_refresh = Some(RefreshKind::Fast);
        cvar.notify_one();
    }

    pub fn has_full_refresh_active_or_pending(&self) -> bool {
        let state = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.refresh_in_flight == Some(RefreshKind::Full)
            || state.pending_refresh == Some(RefreshKind::Full)
    }

    pub fn has_pending_actions(&self) -> bool {
        let state = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.action_in_flight || !state.actions.is_empty()
    }

    pub fn is_shutdown(&self) -> bool {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown
    }

    pub fn shutdown(&self) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        state.pending_refresh = None;
        let drained: Vec<_> = state.actions.drain(..).collect();
        for item in drained {
            if let Some(id) = item.request_id {
                state.requests.insert(
                    id,
                    RequestState::Finished(Err("Hardware worker stopped".into())),
                );
            }
        }
        cvar.notify_all();
    }

    pub(crate) fn close(&self) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        state.pending_refresh = None;
        state.refresh_in_flight = None;
        state.action_in_flight = false;
        let drained: Vec<_> = state.actions.drain(..).collect();
        for item in drained {
            if let Some(id) = item.request_id {
                state.requests.insert(
                    id,
                    RequestState::Finished(Err("Hardware worker stopped".into())),
                );
            }
        }
        let started_ids: Vec<u64> = state
            .requests
            .iter()
            .filter_map(|(&id, req)| matches!(req, RequestState::Started).then_some(id))
            .collect();
        for id in started_ids {
            state.requests.insert(
                id,
                RequestState::Finished(Err("Hardware worker stopped".into())),
            );
        }
        cvar.notify_all();
    }

    pub(crate) fn next_work(&self) -> WorkItem {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.shutdown {
                return WorkItem::Shutdown;
            }
            while let Some(front) = state.actions.front() {
                if front
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    let expired = state.actions.pop_front().unwrap();
                    if let Some(id) = expired.request_id {
                        state.requests.insert(id, RequestState::Expired);
                        cvar.notify_all();
                    }
                } else {
                    break;
                }
            }
            if state.resync_before_next_action && !state.actions.is_empty() {
                state.resync_before_next_action = false;
                let kind = state
                    .pending_refresh
                    .take()
                    .map_or(RefreshKind::Full, |k| k.merge(RefreshKind::Full));
                state.refresh_in_flight = Some(kind);
                return WorkItem::Refresh(kind);
            }
            if let Some(action) = state.actions.pop_front() {
                if let Some(id) = action.request_id {
                    state.requests.insert(id, RequestState::Started);
                    cvar.notify_all();
                }
                state.action_in_flight = true;
                return WorkItem::Action(action);
            }
            if let Some(kind) = state.pending_refresh.take() {
                state.resync_before_next_action = false;
                state.refresh_in_flight = Some(kind);
                return WorkItem::Refresh(kind);
            }
            state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(crate) fn finish_action(
        &self,
        request_id: Option<u64>,
        result: Result<ActionOutcome, String>,
    ) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.action_in_flight = false;
        if let Some(id) = request_id {
            match state.requests.get(&id) {
                Some(RequestState::TimedOutAfterStart) => {
                    state.requests.remove(&id);
                    state.pending_refresh = Some(
                        state
                            .pending_refresh
                            .map_or(RefreshKind::Full, |k| k.merge(RefreshKind::Full)),
                    );
                }
                Some(_) => {
                    state.requests.insert(id, RequestState::Finished(result));
                }
                None => {}
            }
        }
        cvar.notify_all();
    }

    pub(crate) fn finish_refresh(&self) {
        let state = &mut *self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.refresh_in_flight = None;
    }

    #[cfg(test)]
    fn queued_len_for_test(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .actions
            .len()
    }

    #[cfg(test)]
    pub(crate) fn drain_test_state(&self) -> (Vec<Action>, Option<RefreshKind>) {
        let mut state = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        let actions = state.actions.drain(..).map(|item| item.action).collect();
        let refresh = state.pending_refresh.take();
        (actions, refresh)
    }

    #[cfg(test)]
    fn set_refresh_in_flight_for_test(&self, kind: Option<RefreshKind>) {
        let mut state = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.refresh_in_flight = kind;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CoalesceKey {
    BuiltinBrightness,
    LinkedBrightness,
    DisplayBrightness(DisplayTarget),
    DisplayContrast(DisplayTarget),
    DisplayRgb(DisplayTarget, RgbChannel),
    DisplayVolume(DisplayTarget),
    SystemVolume,
}

#[derive(Clone)]
pub enum DisplayRefreshSelection {
    Rate(i32),
    Mode(String),
}

#[derive(Clone)]
pub enum Action {
    Refresh,
    CycleProfile,
    StepMonitorBrightness(i32),
    StepLaptopBrightness(i32),
    LinkedBrightness(i32),
    ChargeLimit(u8),
    OneShotCharge,
    AcAutomation(bool, u32),
    BatteryAutomation(bool, u32),
    DisableNvidiaOnBattery(bool),
    LinkedEpp(bool),
    Profile(u32),
    FanPreset(u32, bool),
    NamedFanPreset(u32, FanPresetKind),
    RestoreSavedUserCurves(u32),
    RepairCooling {
        profile: u32,
        restore_curve: bool,
    },
    /// Automatic cooling while custom power limits are on, which removes them.
    AutomaticWithoutLimits(u32),
    Cooling(CoolingRequest),
    ApplyFanCurves {
        profile: u32,
        baseline: Vec<FanCurveProfile>,
        edits: Vec<FanCurveEdit>,
        enable: bool,
    },
    ResetFanCurves(u32),
    GpuMode(i32),
    CancelGpu,
    CpuTuning {
        enabled: bool,
        context: TuningContext,
    },
    CpuLimit {
        watts: i32,
        context: TuningContext,
    },
    SpptLimit {
        watts: i32,
        context: TuningContext,
    },
    FpptLimit {
        watts: i32,
        context: TuningContext,
    },
    GpuTemperature(i32),
    NvBoost(i32),
    BuiltinBrightness(i32),
    BuiltinRefresh(DisplayRefreshSelection),
    DisplayBrightness {
        target: DisplayTarget,
        value: i32,
    },
    DisplayRefresh {
        target: DisplayTarget,
        value: DisplayRefreshSelection,
    },
    DisplayContrast {
        target: DisplayTarget,
        value: i32,
    },
    DisplayColorPreset {
        target: DisplayTarget,
        preset: i32,
    },
    DisplayColorPresetRaw {
        target: DisplayTarget,
        vcp: u16,
    },
    DisplayRgbChannel {
        target: DisplayTarget,
        channel: RgbChannel,
        value: i32,
    },
    DisplayRgbPreset {
        target: DisplayTarget,
        rgb: (i32, i32, i32),
    },
    DisplayInput {
        target: Option<DisplayTarget>,
        vcp: u16,
    },
    DisplayScaling {
        target: DisplayTarget,
        vcp: u16,
    },
    MonitorVolume {
        target: DisplayTarget,
        value: i32,
    },
    MonitorMute {
        target: DisplayTarget,
        muted: bool,
    },
    SystemVolume(i32),
    SystemMute(bool),
    DisplaySleep {
        target: Option<DisplayTarget>,
    },
    DisplayOrientation {
        target: DisplayTarget,
        value: i32,
    },
    PanelOverdrive(bool),
    Brightness(u32),
    AuraMode(u32),
    AuraColor((u8, u8, u8)),
}

impl Action {
    pub(crate) fn is_coalescable(&self) -> bool {
        self.coalesce_key().is_some()
    }

    fn coalesce_key(&self) -> Option<CoalesceKey> {
        match self {
            Self::BuiltinBrightness(_) => Some(CoalesceKey::BuiltinBrightness),
            Self::LinkedBrightness(_) => Some(CoalesceKey::LinkedBrightness),
            Self::DisplayBrightness { target, .. } => {
                Some(CoalesceKey::DisplayBrightness(target.clone()))
            }
            Self::DisplayContrast { target, .. } => {
                Some(CoalesceKey::DisplayContrast(target.clone()))
            }
            Self::DisplayRgbChannel {
                target, channel, ..
            } => Some(CoalesceKey::DisplayRgb(target.clone(), *channel)),
            Self::MonitorVolume { target, .. } => Some(CoalesceKey::DisplayVolume(target.clone())),
            Self::SystemVolume(_) => Some(CoalesceKey::SystemVolume),
            _ => None,
        }
    }

    fn apply(&self, client: &AsusDbusClient) -> zbus::Result<()> {
        match self {
            Self::Refresh => Ok(()),
            Self::ChargeLimit(limit) => client.set_charge_limit(*limit),
            Self::OneShotCharge => client.one_shot_full_charge(),
            Self::AcAutomation(enabled, profile) => {
                if *enabled {
                    client.set_profile_on_ac(*profile)?;
                    client.set_change_profile_on_ac(true)
                } else {
                    client.set_change_profile_on_ac(false)
                }
            }
            Self::BatteryAutomation(enabled, profile) => {
                if *enabled {
                    client.set_profile_on_battery(*profile)?;
                    client.set_change_profile_on_battery(true)
                } else {
                    client.set_change_profile_on_battery(false)
                }
            }
            Self::DisableNvidiaOnBattery(enabled) => {
                client.set_disable_nvidia_powerd_on_battery(*enabled)
            }
            Self::LinkedEpp(enabled) => client.set_platform_profile_linked_epp(*enabled),
            Self::Profile(profile) => client.set_profile(*profile),
            Self::FanPreset(_, _)
            | Self::NamedFanPreset(_, _)
            | Self::RestoreSavedUserCurves(_)
            | Self::RepairCooling { .. }
            | Self::AutomaticWithoutLimits(_)
            | Self::Cooling(_)
            | Self::ApplyFanCurves { .. }
            | Self::ResetFanCurves(_) => {
                unreachable!("handled directly by hardware worker")
            }
            Self::GpuMode(mode) => client.queue_gpu_mode(*mode),
            Self::CancelGpu => client.cancel_gpu_change(),
            Self::CpuTuning { enabled, context } => client
                .set_ppt_enabled_in_context(*enabled, *context)
                .map(|_| ()),
            Self::CpuLimit { watts, context } => client
                .set_spl_limit_in_context(*watts, *context)
                .map(|_| ()),
            Self::SpptLimit { watts, context } => client
                .set_sppt_limit_in_context(*watts, *context)
                .map(|_| ()),
            Self::FpptLimit { watts, context } => client
                .set_fppt_limit_in_context(*watts, *context)
                .map(|_| ()),
            Self::GpuTemperature(degrees) => client.set_nv_temp_target(*degrees),
            Self::NvBoost(watts) => client.set_nv_dynamic_boost(*watts),
            Self::BuiltinBrightness(_)
            | Self::BuiltinRefresh(_)
            | Self::DisplayBrightness { .. }
            | Self::DisplayRefresh { .. }
            | Self::DisplayContrast { .. }
            | Self::DisplayColorPreset { .. }
            | Self::DisplayColorPresetRaw { .. }
            | Self::DisplayRgbChannel { .. }
            | Self::DisplayRgbPreset { .. }
            | Self::DisplayInput { .. }
            | Self::DisplayScaling { .. }
            | Self::MonitorVolume { .. }
            | Self::MonitorMute { .. }
            | Self::SystemVolume(_)
            | Self::SystemMute(_)
            | Self::DisplaySleep { .. }
            | Self::DisplayOrientation { .. }
            | Self::CycleProfile
            | Self::StepMonitorBrightness(_)
            | Self::StepLaptopBrightness(_)
            | Self::LinkedBrightness(_) => {
                unreachable!("handled directly by hardware worker")
            }
            Self::PanelOverdrive(enabled) => client.set_panel_overdrive(*enabled),
            Self::Brightness(level) => client.set_kbd_brightness(*level),
            Self::AuraMode(mode) => client.set_aura_mode(*mode),
            Self::AuraColor(color) => client.set_aura_color(*color),
        }
    }

    fn sets_cpu_power_limit(&self) -> bool {
        matches!(
            self,
            Self::CpuTuning { .. }
                | Self::CpuLimit { .. }
                | Self::SpptLimit { .. }
                | Self::FpptLimit { .. }
        )
    }

    pub(crate) fn changes_fans(&self) -> bool {
        matches!(
            self,
            Self::FanPreset(_, _)
                | Self::NamedFanPreset(_, _)
                | Self::RestoreSavedUserCurves(_)
                | Self::RepairCooling { .. }
                | Self::AutomaticWithoutLimits(_)
                | Self::Cooling(_)
                | Self::ApplyFanCurves { .. }
                | Self::ResetFanCurves(_)
        )
    }

    /// Whether the firmware may follow other power limits once this action has run.
    fn affects_power_limits(&self) -> bool {
        self.sets_cpu_power_limit()
            || matches!(
                self,
                Self::Profile(_)
                    | Self::CycleProfile
                    | Self::RepairCooling { .. }
                    | Self::AutomaticWithoutLimits(_)
                    | Self::Cooling(_)
                    | Self::ApplyFanCurves { .. }
            )
    }

    fn target(&self) -> ActionTarget {
        match self {
            Self::Refresh | Self::CycleProfile | Self::Profile(_) | Self::Cooling(_) => {
                ActionTarget::Global
            }
            Self::FanPreset(p, _)
            | Self::NamedFanPreset(p, _)
            | Self::RestoreSavedUserCurves(p)
            | Self::RepairCooling { profile: p, .. }
            | Self::AutomaticWithoutLimits(p)
            | Self::ApplyFanCurves { profile: p, .. }
            | Self::ResetFanCurves(p) => ActionTarget::Profile(*p),
            Self::StepLaptopBrightness(_)
            | Self::BuiltinBrightness(_)
            | Self::BuiltinRefresh(_)
            | Self::PanelOverdrive(_) => ActionTarget::BuiltinDisplay,
            Self::LinkedBrightness(_) => ActionTarget::LinkedDisplays,
            Self::StepMonitorBrightness(_) => ActionTarget::ExternalMonitor("primary".into()),
            Self::DisplayBrightness { target, .. }
            | Self::DisplayRefresh { target, .. }
            | Self::DisplayContrast { target, .. }
            | Self::DisplayColorPreset { target, .. }
            | Self::DisplayColorPresetRaw { target, .. }
            | Self::DisplayRgbChannel { target, .. }
            | Self::DisplayRgbPreset { target, .. }
            | Self::DisplayScaling { target, .. }
            | Self::MonitorVolume { target, .. }
            | Self::MonitorMute { target, .. }
            | Self::DisplayOrientation { target, .. } => {
                ActionTarget::ExternalMonitor(target.connector.clone())
            }
            Self::DisplayInput { target, .. } | Self::DisplaySleep { target } => {
                ActionTarget::ExternalMonitor(
                    target
                        .as_ref()
                        .map_or_else(|| "primary".into(), |t| t.connector.clone()),
                )
            }
            Self::SystemVolume(_) | Self::SystemMute(_) => ActionTarget::Global,
            Self::ChargeLimit(_)
            | Self::OneShotCharge
            | Self::AcAutomation(_, _)
            | Self::BatteryAutomation(_, _)
            | Self::DisableNvidiaOnBattery(_) => ActionTarget::Battery,
            Self::Brightness(_) | Self::AuraMode(_) | Self::AuraColor(_) => ActionTarget::Keyboard,
            Self::LinkedEpp(_)
            | Self::GpuMode(_)
            | Self::CancelGpu
            | Self::CpuTuning { .. }
            | Self::CpuLimit { .. }
            | Self::SpptLimit { .. }
            | Self::FpptLimit { .. }
            | Self::GpuTemperature(_)
            | Self::NvBoost(_) => ActionTarget::Global,
        }
    }

    fn prop_key(&self) -> Option<PropKey> {
        match self {
            Self::BuiltinBrightness(_) | Self::StepLaptopBrightness(_) => {
                Some(PropKey::BuiltinBrightness)
            }
            Self::BuiltinRefresh(_) => Some(PropKey::BuiltinRefresh),
            Self::LinkedBrightness(_) => Some(PropKey::LinkedBrightness),
            Self::DisplayBrightness { target, .. } => {
                Some(PropKey::DisplayBrightness(Some(target.connector.clone())))
            }
            Self::StepMonitorBrightness(_) => Some(PropKey::DisplayBrightness(None)),
            Self::DisplayRefresh { target, .. } => {
                Some(PropKey::DisplayRefresh(Some(target.connector.clone())))
            }
            Self::DisplayContrast { target, .. } => {
                Some(PropKey::DisplayContrast(Some(target.connector.clone())))
            }
            Self::DisplayColorPreset { target, .. }
            | Self::DisplayColorPresetRaw { target, .. } => {
                Some(PropKey::DisplayColorPreset(Some(target.connector.clone())))
            }
            Self::DisplayRgbChannel {
                target, channel, ..
            } => Some(PropKey::DisplayRgbChannel(
                target.connector.clone(),
                *channel,
            )),
            Self::DisplayRgbPreset { target, .. } => {
                Some(PropKey::DisplayRgb(Some(target.connector.clone())))
            }
            Self::DisplayInput { target, .. } => Some(PropKey::DisplayInput(
                target.as_ref().map(|t| t.connector.clone()),
            )),
            Self::DisplayScaling { target, .. } => {
                Some(PropKey::DisplayScaling(Some(target.connector.clone())))
            }
            Self::DisplayOrientation { target, .. } => {
                Some(PropKey::DisplayOrientation(Some(target.connector.clone())))
            }
            Self::MonitorVolume { target, .. } => {
                Some(PropKey::MonitorVolume(Some(target.clone())))
            }
            Self::MonitorMute { target, .. } => Some(PropKey::MonitorMute(target.clone())),
            Self::SystemMute(_) => Some(PropKey::SystemMute),
            Self::SystemVolume(_) => Some(PropKey::SystemVolume),
            Self::Profile(_) | Self::CycleProfile => Some(PropKey::Profile),
            Self::ChargeLimit(_) => Some(PropKey::ChargeLimit),
            Self::ApplyFanCurves { profile, .. } => Some(PropKey::FanCurves(*profile)),
            _ => None,
        }
    }

    fn action_target_obj(&self) -> Option<&DisplayTarget> {
        match self {
            Self::DisplayBrightness { target, .. }
            | Self::DisplayRefresh { target, .. }
            | Self::DisplayContrast { target, .. }
            | Self::DisplayColorPreset { target, .. }
            | Self::DisplayColorPresetRaw { target, .. }
            | Self::DisplayRgbChannel { target, .. }
            | Self::DisplayRgbPreset { target, .. }
            | Self::DisplayScaling { target, .. }
            | Self::MonitorVolume { target, .. }
            | Self::MonitorMute { target, .. }
            | Self::DisplayOrientation { target, .. } => Some(target),
            Self::DisplayInput { target, .. } | Self::DisplaySleep { target } => target.as_ref(),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Snapshot {
    pub(crate) profile: Option<Profile>,
    pub(crate) choices: Vec<u32>,
    pub(crate) asus_present: bool,
    pub(crate) power_profiles_only: bool,
    pub(crate) automation: Option<PlatformAutomationState>,
    pub(crate) gpu_state: Option<GpuModeState>,
    pub(crate) ppt_enabled: Option<bool>,
    pub(crate) cpu_spec: Option<(i32, i32, i32)>,
    pub(crate) sppt_spec: Option<(i32, i32, i32)>,
    pub(crate) fppt_spec: Option<(i32, i32, i32)>,
    pub(crate) gpu_spec: Option<(i32, i32, i32)>,
    pub(crate) nv_boost_spec: Option<(i32, i32, i32)>,
    pub(crate) builtin_available: bool,
    pub(crate) builtin_name: Option<String>,
    pub(crate) builtin_brightness: Option<i32>,
    pub(crate) builtin_brightness_actual: Option<i32>,
    pub(crate) builtin_brightness_note: Option<String>,
    pub(crate) builtin_current_mode_id: Option<String>,
    pub(crate) builtin_available_modes: Vec<TopologyMode>,
    pub(crate) builtin_refresh: Option<(i32, i32, i32)>,
    pub(crate) custom_fans: Option<bool>,
    pub(crate) fan_curves: Option<Vec<FanCurveProfile>>,
    pub(crate) fan_support: Option<FanLayoutSupport>,
    pub(crate) asusd_version: Option<String>,
    pub(crate) spl: Option<i32>,
    pub(crate) sppt: Option<i32>,
    pub(crate) fppt: Option<i32>,
    pub(crate) nv_target: Option<i32>,
    pub(crate) nv_boost: Option<i32>,
    pub(crate) limit: Option<u8>,
    pub(crate) one_shot_charge_supported: bool,
    pub(crate) overdrive: Option<bool>,
    pub(crate) aura_status: Option<AuraStatus>,
}

impl Snapshot {
    pub(crate) fn read(client: &AsusDbusClient) -> Self {
        let active_result = client.get_active_profile();
        let profile = active_result.as_ref().ok().copied();
        let asus_present = match &active_result {
            Ok(_) => true,
            Err(err) => !AsusDbusClient::is_service_unavailable(err),
        };
        let fan_curves = profile.and_then(|p| client.get_fan_curves(p as u32).ok());
        let fan_support = profile.map(|p| client.fan_layout_support(p as u32));
        Self {
            profile,
            choices: client.choices().unwrap_or_default(),
            asus_present,
            power_profiles_only: false,
            automation: client.platform_automation_state().ok(),
            gpu_state: client.gpu_mode_state().ok(),
            ppt_enabled: client.ppt_enabled().ok(),
            cpu_spec: client.tuning_spec("ppt_pl1_spl").ok(),
            sppt_spec: client.tuning_spec("ppt_pl2_sppt").ok(),
            fppt_spec: client.tuning_spec("ppt_pl3_fppt").ok(),
            gpu_spec: client.tuning_spec("nv_temp_target").ok(),
            nv_boost_spec: client.tuning_spec("nv_dynamic_boost").ok(),
            builtin_available: false,
            builtin_name: None,
            builtin_brightness: None,
            builtin_brightness_actual: None,
            builtin_brightness_note: None,
            builtin_current_mode_id: None,
            builtin_available_modes: Vec::new(),
            builtin_refresh: None,
            custom_fans: client.active_custom_fans().ok(),
            fan_curves,
            fan_support,
            asusd_version: client.asusd_version(),
            spl: client.get_spl_limit().ok().filter(|value| *value >= 0),
            sppt: client.get_sppt_limit().ok().filter(|value| *value >= 0),
            fppt: client.get_fppt_limit().ok().filter(|value| *value >= 0),
            nv_target: client.get_nv_temp_target().ok().filter(|value| *value >= 0),
            nv_boost: client
                .get_nv_dynamic_boost()
                .ok()
                .filter(|value| *value >= 0),
            limit: client.get_charge_limit().ok(),
            one_shot_charge_supported: client.supports_one_shot_charge(),
            overdrive: client.get_panel_overdrive().ok(),
            aura_status: client.aura_status().ok(),
        }
    }

    fn read_with_fallback(
        asus: &mut Option<AsusDbusClient>,
        ppd: &mut Option<PowerProfilesClient>,
    ) -> Self {
        let mut snap = match connect(asus) {
            Ok(c) => Self::read(c),
            Err(_) => Self::default(),
        };
        if snap.profile.is_none() && !snap.asus_present {
            if let Ok(p) = power_profiles_client(ppd) {
                snap.profile = p.active_profile().ok();
                snap.choices = p
                    .available_profiles()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|pr| pr as u32)
                    .collect();
                snap.power_profiles_only = snap.profile.is_some();
            }
        }
        snap
    }

    pub(crate) fn display(
        self,
        app: &AppWindow,
        cache: &DisplaySelectionState,
        settings: &controls::AppSettings,
        failed_brightness_draft: Option<i32>,
        queue: &HardwareQueue,
    ) {
        app.set_profile(self.profile.map_or("Unavailable", |p| p.as_str()).into());
        app.set_profile_id(self.profile.map_or(-1, |p| p as i32));
        app.set_profile_choices(choice_mask(&self.choices, &[0, 1, 2, 3]));
        let (opt_ids, opt_labels) = ordered_profile_options(&self.choices);
        update_int_model_if_changed(app.get_profile_option_ids(), &opt_ids, |m| {
            app.set_profile_option_ids(m)
        });
        update_str_model_if_changed(app.get_profile_option_labels(), &opt_labels, |m| {
            app.set_profile_option_labels(m)
        });
        app.set_power_profiles_available(self.profile.is_some() || !self.choices.is_empty());
        app.set_fan_available(self.custom_fans.is_some());
        app.set_custom_fans(self.custom_fans == Some(true));
        app.set_auto_profile_available(self.automation.is_some());
        if let Some(auto) = self.automation {
            app.set_change_profile_on_ac(auto.change_on_ac);
            app.set_change_profile_on_battery(auto.change_on_battery);
            app.set_profile_on_ac(auto.profile_on_ac as i32);
            app.set_profile_on_battery(auto.profile_on_battery as i32);
            app.set_disable_nvidia_on_battery(auto.disable_nvidia_powerd_on_battery);
            app.set_linked_epp(auto.linked_epp);
        }

        apply_gpu_state_to_ui(app, self.gpu_state.as_ref());
        app.set_ppt_available(self.ppt_enabled.is_some());
        app.set_ppt_enabled(self.ppt_enabled == Some(true));
        app.set_cpu_range(format_spec_range(self.cpu_spec, " W"));
        app.set_sppt_available(self.sppt_spec.is_some());
        app.set_sppt_range(format_spec_range(self.sppt_spec, " W"));
        app.set_sppt_watts(value_with_unit(self.sppt, " W"));
        app.set_fppt_available(self.fppt_spec.is_some());
        app.set_fppt_range(format_spec_range(self.fppt_spec, " W"));
        app.set_fppt_watts(value_with_unit(self.fppt, " W"));
        app.set_gpu_range(format_spec_range(self.gpu_spec, "°C"));
        app.set_nv_boost_available(self.nv_boost_spec.is_some());
        app.set_nv_boost_range(format_spec_range(self.nv_boost_spec, " W"));
        app.set_nv_boost_watts(value_with_unit(self.nv_boost, " W"));

        let fan_support = self.fan_support.as_ref();
        let supported_2fan = matches!(fan_support, Some(FanLayoutSupport::Supported2Fan { .. }));
        let reset_supported = matches!(
            fan_support,
            Some(FanLayoutSupport::Supported2Fan {
                reset_supported: true,
                ..
            })
        );
        let read_only_reason = match fan_support {
            Some(FanLayoutSupport::ReadOnly { reason, .. }) => reason.as_str(),
            _ => "",
        };
        let repairable = matches!(
            fan_support,
            Some(FanLayoutSupport::ReadOnly {
                repairable: true,
                ..
            })
        );
        app.set_fan_repair_available(repairable);

        let curves_present =
            crate::fan_editor::select_cpu_gpu_curves(self.fan_curves.as_deref()).is_some();
        if supported_2fan && curves_present {
            app.set_fan_curves_available(true);
            app.set_fan_reset_available(reset_supported);
            app.set_fan_read_only_reason("".into());
        } else {
            app.set_fan_curves_available(false);
            app.set_fan_reset_available(false);
            app.set_fan_read_only_reason(
                if self.custom_fans.is_some() {
                    read_only_reason
                } else {
                    ""
                }
                .into(),
            );
        }

        app.set_builtin_available(self.builtin_available);
        app.set_builtin_name(
            self.builtin_name
                .unwrap_or_else(|| "Laptop Display".into())
                .into(),
        );
        app.set_builtin_brightness(self.builtin_brightness.unwrap_or(-1));
        let brightness_note = self.builtin_brightness_note.clone().or_else(|| {
            let requested = self.builtin_brightness?;
            let actual = self.builtin_brightness_actual?;
            (requested != actual)
                .then(|| format!("Backlight readback: {actual}% of hardware scale"))
        });
        app.set_builtin_brightness_note(brightness_note.unwrap_or_default().into());
        let (ids, labels, index) = mode_options(
            &self.builtin_available_modes,
            self.builtin_current_mode_id.as_deref(),
        );
        update_str_model_if_changed(app.get_builtin_mode_ids(), &ids, |model| {
            app.set_builtin_mode_ids(model)
        });
        update_str_model_if_changed(app.get_builtin_mode_labels(), &labels, |model| {
            app.set_builtin_mode_labels(model)
        });
        app.set_builtin_mode_index(index);
        let (b_cur, b_low, b_high) = self.builtin_refresh.unwrap_or((-1, -1, -1));
        app.set_builtin_refresh_current(b_cur);
        app.set_builtin_refresh_low(b_low);
        app.set_builtin_refresh_high(b_high);
        app.set_linked_brightness(settings.linked_brightness);

        apply_display_cache_to_ui(app, cache, settings, failed_brightness_draft);

        {
            let now = Instant::now();
            let mut editor = queue.fan_editor.lock().unwrap_or_else(|e| e.into_inner());
            editor.set_asusd_version(self.asusd_version);
            editor.set_limit_edit(settings.edit_fans_with_power_limits);
            editor.sync_hardware(
                self.profile.map(|p| p as u32),
                // While the layers disagree, asusd alone does not say which mode is active.
                self.custom_fans.filter(|_| !repairable),
                self.fan_curves.as_deref(),
                supported_2fan && curves_present,
                reset_supported,
                self.ppt_enabled == Some(true),
                now,
            );
            editor.push_to_ui(app, now);
        }
        app.set_spl(value_with_unit(self.spl, " W"));
        app.set_nv_target(value_with_unit(self.nv_target, "°C"));
        app.set_charge_available(self.limit.is_some());
        app.set_one_shot_charge_available(self.one_shot_charge_supported);
        app.set_charge_limit(self.limit.map_or(-1, i32::from));
        app.set_overdrive_available(self.overdrive.is_some());
        app.set_overdrive(self.overdrive.unwrap_or_default());

        let (ambiguous_aura, aura_reason, (brightness, levels, mode, mut options, color)) =
            match self.aura_status {
                Some(AuraStatus::AmbiguousMultiple { count }) => (
                    true,
                    format!("{count} Aura devices found; writes disabled until the built-in device can be identified."),
                    (-1, 0, None, Vec::new(), None),
                ),
                Some(AuraStatus::Available(keyboard)) => (
                    false,
                    String::new(),
                    (
                        i32::try_from(keyboard.brightness).unwrap_or(-1),
                        choice_mask(&keyboard.brightness_levels, &[0, 1, 2, 3]),
                        Some(keyboard.mode),
                        keyboard.modes,
                        keyboard.static_color,
                    ),
                ),
                None => (false, String::new(), (-1, 0, None, Vec::new(), None)),
            };
        options.sort_unstable();
        options.dedup();
        let ids: Vec<i32> = options
            .iter()
            .filter_map(|&id| i32::try_from(id).ok())
            .collect();
        app.set_aura_ambiguous(ambiguous_aura);
        app.set_aura_unavailable_reason(aura_reason.into());
        app.set_aura_available(!ambiguous_aura && (levels != 0 || !options.is_empty()));
        app.set_brightness(brightness);
        app.set_brightness_choices(levels);
        app.set_aura_mode_id(mode.and_then(|id| i32::try_from(id).ok()).unwrap_or(-1));
        app.set_current_effect(if ambiguous_aura {
            "Multiple devices (locked)".into()
        } else {
            mode.map_or_else(|| "Unavailable".into(), |id| controls::aura_name(id).into())
        });
        app.set_static_color_available(!ambiguous_aura && options.contains(&0));
        app.set_active_color(color.map_or_else(
            || "".into(),
            |(r, g, b)| format!("#{r:02X}{g:02X}{b:02X}").into(),
        ));
        if !app.get_aura_ids().iter().eq(ids.iter().copied()) {
            let names: Vec<SharedString> = ids
                .iter()
                .map(|id| controls::aura_name(*id as u32).into())
                .collect();
            app.set_aura_names(ModelRc::new(VecModel::from(names)));
            app.set_aura_ids(ModelRc::new(VecModel::from(ids)));
        }
        app.set_hardware_available(
            self.profile.is_some()
                || self.limit.is_some()
                || self.one_shot_charge_supported
                || self.overdrive.is_some()
                || levels != 0
                || !options.is_empty(),
        );
    }
}

fn friendly_backend_name(raw: &str) -> &str {
    match raw {
        "GNOME Mutter" | "mutter" => "Mutter",
        "KDE Plasma (KScreen)" | "kscreen" => "KScreen",
        "X11 (xrandr)" | "x11" => "X11",
        "Linux DRM sysfs" | "drm" => "DRM",
        "" => "Auto",
        other => other,
    }
}

fn format_ddc_permission_hint(cache: &DisplaySelectionState) -> String {
    if cache.stale {
        return "Display discovery failed. Values are from the last successful refresh.".into();
    }
    let Some(ext) = cache.selected_external() else {
        return String::new();
    };
    if ext.ddc_available {
        return String::new();
    }
    match ext.ddc_status.as_ref() {
        Some(status) => status
            .remediation_hint()
            .unwrap_or(
                "The monitor did not respond to DDC/CI. Check its on-screen settings and refresh.",
            )
            .into(),
        None => "Checking DDC/CI for this monitor…".into(),
    }
}

fn format_status_summary(cache: &DisplaySelectionState) -> String {
    let backend = friendly_backend_name(cache.topology_backend);
    if cache.stale {
        return format!("{backend} · Display state stale");
    }
    if cache.externals.is_empty() {
        return format!("{backend} · Built-in panel");
    }
    let total = cache.externals.len();
    if !cache.ddc_polled {
        return format!("{backend} · {total} external");
    }
    let ddc_ok = cache.externals.iter().filter(|e| e.ddc_available).count();
    if ddc_ok > 0 {
        format!("{backend} · {ddc_ok}/{total} DDC")
    } else {
        format!("{backend} · DDC unavailable")
    }
}

fn apply_display_cache_to_ui(
    app: &AppWindow,
    cache: &DisplaySelectionState,
    settings: &controls::AppSettings,
    failed_brightness_draft: Option<i32>,
) {
    app.set_topology_backend_label(friendly_backend_name(cache.topology_backend).into());
    app.set_refresh_switch_supported(cache.supports_refresh_switch && !cache.stale);
    app.set_rotation_supported(cache.supports_rotation && !cache.stale);
    app.set_ddc_permission_hint(format_ddc_permission_hint(cache).into());
    app.set_status_summary_label(format_status_summary(cache).into());
    app.set_display_mirrored(cache.mirrored);
    app.set_external_display_count(cache.externals.len() as i32);
    let names = formatted_external_names(&cache.externals);
    update_str_model_if_changed(app.get_external_display_names(), &names, |m| {
        app.set_external_display_names(m)
    });

    app.set_system_audio_available(cache.system_audio.is_some());
    let (sys_vol, sys_muted) = cache.system_audio.unwrap_or((-1, false));
    app.set_system_volume(sys_vol);
    app.set_system_muted(sys_muted);

    if cache.externals.is_empty() {
        app.set_display_is_external(false);
        app.set_display_name("External Monitor".into());
        app.set_selected_external_index(0);
        app.set_selected_external_connector("".into());
        app.set_ddc_min_floor(0);
        app.set_display_failed_brightness_draft(-1);
        app.set_refresh_current(-1);
        app.set_refresh_low(-1);
        app.set_refresh_mid(-1);
        app.set_refresh_high(-1);
        app.set_display_orientation_current(-1);
        app.set_display_mirror_count(0);
        app.set_display_mode_index(-1);
        app.set_display_mode_ids(ModelRc::default());
        app.set_display_mode_labels(ModelRc::default());
        if cache.ddc_polled {
            app.set_display_ddc_available(false);
            app.set_display_ddc_audio(false);
            app.set_display_ddc_audio_known(false);
            app.set_display_brightness(-1);
            app.set_display_contrast(-1);
            app.set_display_contrast_supported(false);
            app.set_display_color_preset(-1);
            app.set_display_color_preset_raw(-1);
            app.set_display_rgb_supported(false);
            app.set_display_rgb_r_supported(false);
            app.set_display_rgb_g_supported(false);
            app.set_display_rgb_b_supported(false);
            app.set_display_rgb_r(-1);
            app.set_display_rgb_g(-1);
            app.set_display_rgb_b(-1);
            app.set_display_input_current(-1);
            app.set_display_scaling_current(-1);
            app.set_display_volume(-1);
            app.set_display_muted(false);
        }
        apply_capabilities_to_ui(app, None);
        return;
    }

    let idx = cache.selected_index();
    let ext = &cache.externals[idx];
    let floor = controls::floor_for_target(settings, &ext.target());
    app.set_ddc_min_floor(floor);
    app.set_display_is_external(true);
    app.set_display_name(ext.name.clone().into());
    app.set_selected_external_index(idx as i32);
    app.set_selected_external_connector(ext.id.clone().into());
    app.set_display_failed_brightness_draft(failed_brightness_draft.unwrap_or(-1));
    let (current, low, high) = ext.refresh.unwrap_or((-1, -1, -1));
    app.set_refresh_current(current);
    app.set_refresh_low(low);
    app.set_refresh_mid(ext.refresh_mid.unwrap_or(-1));
    app.set_refresh_high(high);
    app.set_display_orientation_current(ext.orientation.map_or(-1, |value| value as i32));
    app.set_display_mirror_count(ext.mirror_group.len() as i32);
    let (mode_ids, mode_labels, mode_index) =
        mode_options(&ext.available_modes, ext.current_mode_id.as_deref());
    update_str_model_if_changed(app.get_display_mode_ids(), &mode_ids, |model| {
        app.set_display_mode_ids(model)
    });
    update_str_model_if_changed(app.get_display_mode_labels(), &mode_labels, |model| {
        app.set_display_mode_labels(model)
    });
    app.set_display_mode_index(mode_index);
    apply_capabilities_to_ui(app, ext.capabilities.as_ref());

    let supports_feature = |opcode: u8, has_readback: bool| -> bool {
        match ext.capabilities.as_ref() {
            Some(c) if !c.partial_or_missing_caps => c.supports_vcp(opcode),
            Some(c) => c.supports_vcp(opcode) || has_readback,
            None => has_readback,
        }
    };
    let contrast_ok = supports_feature(VCP_CONTRAST, ext.contrast.is_some());
    let (r, g, b) = ext.rgb_gain_channels;
    let rgb_r_ok = supports_feature(VCP_GAIN_R, r.is_some());
    let rgb_g_ok = supports_feature(VCP_GAIN_G, g.is_some());
    let rgb_b_ok = supports_feature(VCP_GAIN_B, b.is_some());
    app.set_display_contrast_supported(contrast_ok);
    app.set_display_rgb_r_supported(rgb_r_ok);
    app.set_display_rgb_g_supported(rgb_g_ok);
    app.set_display_rgb_b_supported(rgb_b_ok);
    app.set_display_rgb_supported(rgb_r_ok || rgb_g_ok || rgb_b_ok);

    {
        app.set_display_ddc_available(ext.ddc_available && !cache.stale);
        app.set_display_ddc_audio_known(ext.ddc_audio_supported.is_some());
        app.set_display_ddc_audio(ext.ddc_audio_supported == Some(true));
        app.set_display_brightness(
            ext.brightness
                .map_or(-1, |raw| controls::ddc_to_ui_brightness(raw, floor)),
        );
        app.set_display_contrast(ext.contrast.unwrap_or(-1));
        app.set_display_color_preset_raw(ext.color_preset.map_or(-1, i32::from));
        app.set_display_color_preset(ext.color_preset.map_or(-1, vcp_preset_to_ui));
        app.set_display_rgb_r(r.unwrap_or(-1));
        app.set_display_rgb_g(g.unwrap_or(-1));
        app.set_display_rgb_b(b.unwrap_or(-1));
        app.set_display_input_current(ext.input_source.map_or(-1, i32::from));
        app.set_display_scaling_current(ext.scaling_mode.map_or(-1, i32::from));
        let (vol, muted) = ext.ddc_volume.unwrap_or((-1, false));
        app.set_display_volume(vol);
        app.set_display_muted(muted);
    }
}

fn formatted_external_names(externals: &[ExternalDisplaySnapshot]) -> Vec<String> {
    externals
        .iter()
        .map(|ext| {
            let duplicate = externals
                .iter()
                .filter(|other| other.name == ext.name)
                .count()
                > 1;
            if duplicate {
                format!("{} ({})", ext.name, ext.id)
            } else {
                ext.name.clone()
            }
        })
        .collect()
}

fn caps_fingerprint(caps: Option<&MonitorCapabilities>) -> String {
    let Some(c) = caps else {
        return "none".into();
    };
    let vcp: Vec<String> = c.supported_vcp.iter().map(|v| format!("{v:02x}")).collect();
    let inputs: Vec<String> = c
        .input_sources
        .iter()
        .map(|(code, lbl)| format!("{code:02x}:{lbl}"))
        .collect();
    let power: Vec<String> = c.power_modes.iter().map(|v| format!("{v:02x}")).collect();
    format!(
        "p={};v={};i={};d={};raw={}",
        c.partial_or_missing_caps,
        vcp.join(","),
        inputs.join(","),
        power.join(","),
        c.raw.len()
    )
}

fn apply_capabilities_to_ui(app: &AppWindow, caps: Option<&MonitorCapabilities>) {
    let input_supported = caps.is_some_and(|c| {
        !c.partial_or_missing_caps
            && c.supports_vcp(VCP_INPUT_SOURCE)
            && !c.input_sources.is_empty()
    });
    let standby_supported = caps.is_some_and(|c| c.supports_discrete_value(VCP_POWER_MODE, 4));
    app.set_display_input_supported(input_supported);
    app.set_display_standby_supported(standby_supported);

    let (preset_codes, preset_labels): (Vec<i32>, Vec<String>) = caps
        .map(|c| {
            c.color_presets
                .iter()
                .map(|(code, label)| (i32::from(*code), label.clone()))
                .unzip()
        })
        .unwrap_or_default();
    let (input_codes, input_labels): (Vec<i32>, Vec<String>) = caps
        .map(|c| {
            c.input_sources
                .iter()
                .map(|(code, label)| (i32::from(*code), label.clone()))
                .unzip()
        })
        .unwrap_or_default();
    let (scaling_codes, scaling_labels): (Vec<i32>, Vec<String>) = caps
        .map(|c| {
            c.scaling_modes
                .iter()
                .map(|(code, label)| (i32::from(*code), label.clone()))
                .unzip()
        })
        .unwrap_or_default();

    update_int_model_if_changed(app.get_display_preset_codes(), &preset_codes, |m| {
        app.set_display_preset_codes(m)
    });
    update_str_model_if_changed(app.get_display_preset_labels(), &preset_labels, |m| {
        app.set_display_preset_labels(m)
    });
    update_int_model_if_changed(app.get_display_input_codes(), &input_codes, |m| {
        app.set_display_input_codes(m)
    });
    update_str_model_if_changed(app.get_display_input_labels(), &input_labels, |m| {
        app.set_display_input_labels(m)
    });
    update_int_model_if_changed(app.get_display_scaling_codes(), &scaling_codes, |m| {
        app.set_display_scaling_codes(m)
    });
    update_str_model_if_changed(app.get_display_scaling_labels(), &scaling_labels, |m| {
        app.set_display_scaling_labels(m)
    });
}

fn update_int_model_if_changed(
    current: ModelRc<i32>,
    values: &[i32],
    apply: impl FnOnce(ModelRc<i32>),
) {
    if !current.iter().eq(values.iter().copied()) {
        apply(ModelRc::new(VecModel::from(values.to_vec())));
    }
}

fn update_str_model_if_changed(
    current: ModelRc<SharedString>,
    values: &[String],
    apply: impl FnOnce(ModelRc<SharedString>),
) {
    if current.row_count() != values.len()
        || current
            .iter()
            .zip(values.iter())
            .any(|(existing, next)| existing.as_str() != next.as_str())
    {
        let items: Vec<SharedString> = values.iter().map(|v| v.as_str().into()).collect();
        apply(ModelRc::new(VecModel::from(items)));
    }
}

fn mode_options(
    available: &[TopologyMode],
    current: Option<&str>,
) -> (Vec<String>, Vec<String>, i32) {
    let ids = available.iter().map(|mode| mode.id.clone()).collect();
    let labels = available
        .iter()
        .map(|mode| {
            format!(
                "{} × {} · {:.3} Hz",
                mode.width, mode.height, mode.refresh_hz
            )
        })
        .collect();
    let selected = available
        .iter()
        .position(|mode| Some(mode.id.as_str()) == current)
        .map_or(-1, |index| index as i32);
    (ids, labels, selected)
}

fn format_spec_range(spec: Option<(i32, i32, i32)>, unit: &str) -> SharedString {
    match spec {
        Some((min, max, step)) if min >= 0 && step > 1 => {
            format!("{min}–{max}{unit} (step {step})").into()
        }
        Some((min, max, _)) if min >= 0 => format!("{min}–{max}{unit}").into(),
        _ => "".into(),
    }
}

fn ordered_profile_options(choices: &[u32]) -> (Vec<i32>, Vec<String>) {
    let mut ids = Vec::with_capacity(4);
    for id in [3u32, 2, 0, 1] {
        if choices.contains(&id) && !ids.contains(&(id as i32)) {
            ids.push(id as i32);
        }
    }
    let labels = ids
        .iter()
        .filter_map(|&id| Profile::from_u32(id as u32).map(|p| p.as_str().to_string()))
        .collect();
    (ids, labels)
}

fn gpu_mode_short_label(mode: i32) -> &'static str {
    match mode {
        0 => "Eco",
        1 => "Hybrid",
        2 => "Ultimate",
        _ => "Unknown",
    }
}

pub(crate) fn apply_gpu_state_to_ui(app: &AppWindow, state: Option<&GpuModeState>) {
    let Some(state) = state else {
        app.set_gpu_mode(-1);
        app.set_gpu_queued(false);
        app.set_gpu_queued_mode(-1);
        app.set_gpu_supported_modes(0);
        app.set_gpu_pending_label("".into());
        app.set_graphics("Unavailable".into());
        return;
    };
    app.set_gpu_mode(state.active_mode);
    app.set_gpu_queued(state.restart_required);
    app.set_gpu_queued_mode(state.queued_mode.unwrap_or(-1));
    let mask = state.supported_modes.iter().fold(0, |acc, &mode| {
        if matches!(mode, 0..=2) {
            acc | (1 << mode)
        } else {
            acc
        }
    });
    app.set_gpu_supported_modes(mask);
    let pending = if state.restart_required {
        match state.queued_mode {
            Some(target) => format!(
                "Active: {} · Queued for restart: {}",
                gpu_mode_short_label(state.active_mode),
                gpu_mode_short_label(target)
            ),
            None => format!(
                "Active: {} · Change queued for restart",
                gpu_mode_short_label(state.active_mode)
            ),
        }
    } else {
        String::new()
    };
    app.set_gpu_pending_label(pending.into());
    app.set_graphics(
        match state.active_mode {
            0 => "Integrated GPU only",
            1 => "Hybrid",
            _ => "Dedicated GPU",
        }
        .into(),
    );
}

fn vcp_preset_to_ui(vcp: u16) -> i32 {
    match vcp {
        0x05 => 1,
        0x01 => 2,
        0x08 => 3,
        0x0b => 4,
        _ => 0,
    }
}

pub(crate) fn ui_preset_to_vcp(preset: i32) -> u16 {
    match preset {
        1 => 0x05,
        2 => 0x01,
        3 => 0x08,
        4 => 0x0b,
        _ => 0x06,
    }
}

fn value_with_unit(value: Option<i32>, unit: &str) -> SharedString {
    value.map_or_else(|| "Unavailable".into(), |v| format!("{v}{unit}").into())
}

fn choice_mask(choices: &[u32], displayed: &[u32]) -> i32 {
    displayed.iter().fold(0, |mask, choice| {
        if choices.contains(choice) {
            mask | (1 << choice)
        } else {
            mask
        }
    })
}

impl Action {
    pub fn label(&self) -> Option<&'static str> {
        match self {
            Self::CycleProfile => Some("Operating mode"),
            Self::StepMonitorBrightness(_) => Some("Monitor brightness"),
            Self::StepLaptopBrightness(_) => Some("Laptop brightness"),
            Self::LinkedBrightness(_) => Some("Linked brightness"),
            Self::ChargeLimit(_) => Some("Battery charge limit"),
            Self::OneShotCharge => Some("One-shot full charge"),
            Self::AcAutomation(_, _) => Some("AC profile automation"),
            Self::BatteryAutomation(_, _) => Some("Battery profile automation"),
            Self::DisableNvidiaOnBattery(_) => Some("Battery NVIDIA powerd rule"),
            Self::LinkedEpp(_) => Some("Linked CPU EPP"),
            Self::Profile(_) => Some("Operating mode"),
            Self::FanPreset(_, _) => Some("Fan mode"),
            Self::NamedFanPreset(_, preset) => Some(preset.label()),
            Self::RestoreSavedUserCurves(_) => Some("Restored user fan curves"),
            Self::RepairCooling { .. } => Some("Cooling repair"),
            Self::AutomaticWithoutLimits(_) => Some("Automatic cooling"),
            Self::Cooling(request) => Some(request.label()),
            Self::ApplyFanCurves { .. } => Some("Custom fan curves"),
            Self::ResetFanCurves(_) => Some("Default fan curves"),
            Self::GpuMode(_) => Some("GPU mode"),
            Self::CancelGpu => Some("GPU change cancellation"),
            Self::CpuTuning { .. } => Some("CPU tuning"),
            Self::CpuLimit { .. } => Some("CPU sustained limit"),
            Self::SpptLimit { .. } => Some("CPU SPPT boost limit"),
            Self::FpptLimit { .. } => Some("CPU FPPT boost limit"),
            Self::GpuTemperature(_) => Some("NVIDIA thermal target"),
            Self::NvBoost(_) => Some("NVIDIA dynamic boost"),
            Self::BuiltinBrightness(_) => Some("Laptop brightness"),
            Self::BuiltinRefresh(_) => Some("Laptop refresh rate"),
            Self::DisplayBrightness { .. } => Some("Monitor brightness"),
            Self::DisplayRefresh { .. } => Some("Monitor refresh rate"),
            Self::DisplayContrast { .. } => Some("Display contrast"),
            Self::DisplayColorPreset { .. } | Self::DisplayColorPresetRaw { .. } => {
                Some("Display color preset")
            }
            Self::DisplayRgbChannel { .. } | Self::DisplayRgbPreset { .. } => {
                Some("Display RGB balance")
            }
            Self::DisplayInput { .. } => Some("Display input source"),
            Self::DisplayScaling { .. } => Some("Display scaling mode"),
            Self::MonitorVolume { .. } => Some("Monitor volume"),
            Self::MonitorMute { .. } => Some("Monitor audio mute"),
            Self::SystemVolume(_) => Some("System audio volume"),
            Self::SystemMute(_) => Some("System audio mute"),
            Self::DisplaySleep { .. } => Some("Display sleep"),
            Self::DisplayOrientation { .. } => Some("Display orientation"),
            Self::PanelOverdrive(_) => Some("Panel overdrive"),
            Self::Brightness(_) => Some("Keyboard brightness"),
            Self::AuraMode(_) => Some("Keyboard effect"),
            Self::AuraColor(_) => Some("Keyboard color"),
            Self::Refresh => None,
        }
    }
}

pub(crate) type LinkedBrightnessExecution = (Option<i32>, Vec<(DisplayTarget, i32)>, Vec<String>);

pub(crate) struct ActionExecution {
    pub(crate) outcome: ActionOutcome,
    pub(crate) linked_result: Option<LinkedBrightnessExecution>,
    pub(crate) automation_readback: Option<PlatformAutomationState>,
    pub(crate) fan_readback: Option<Vec<FanCurveProfile>>,
    pub(crate) gpu_refresh: Option<GpuModeState>,
    pub(crate) resolved_target: Option<DisplayTarget>,
    pub(crate) step_ext_update: Option<(DisplayTarget, i32)>,
    pub(crate) rgb_switched_user: bool,
    pub(crate) rgb_preset_applied: Option<Vec<(&'static str, i32)>>,
    pub(crate) result: zbus::Result<()>,
}

pub(crate) fn complete_action_work(
    queue: &HardwareQueue,
    ui: &Weak<AppWindow>,
    pending_topology: &mut Option<PendingTopologyChange>,
    action: Action,
    sequence: u64,
    request_id: Option<u64>,
    exec: ActionExecution,
) -> Result<(), ()> {
    let ActionExecution {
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
    } = exec;
    let label = action.label().unwrap_or("Hardware change");
    if result.is_ok() {
        if let Some((_, ref updated_externals, _)) = linked_result {
            for (target, hw_val) in updated_externals {
                queue.update_cached_target(target, |ext| {
                    ext.brightness = Some(*hw_val);
                });
            }
        } else if let Some((ref target, hw_val)) = step_ext_update {
            queue.update_cached_target(target, |ext| {
                ext.brightness = Some(hw_val);
            });
        } else {
            update_display_cache_after_action(
                queue,
                &action,
                &outcome,
                resolved_target.as_ref(),
                rgb_switched_user,
                rgb_preset_applied.as_deref(),
            );
        }
    }
    let report = build_action_report(sequence, &action, &outcome, result.as_ref().err());
    if report.state == OutcomeState::PendingConfirmation {
        *pending_topology = Some(PendingTopologyChange {
            action: action.clone(),
            report: report.clone(),
            deadline: Instant::now() + TOPOLOGY_CONFIRM_TIMEOUT,
        });
    }
    let reply_payload = match &result {
        Ok(()) => Ok(outcome.clone()),
        Err(error) => Err(format!("{label} could not be confirmed. {error}")),
    };
    queue.finish_action(request_id, reply_payload);
    if result.is_ok()
        && !matches!(action, Action::Cooling(_))
        && (action.changes_fans() || action.affects_power_limits())
    {
        queue.cooling_changed_by_user();
    }
    if action.changes_fans() {
        queue.fan_change_finished();
    }
    let queue_for_ui = queue.clone();
    ui.upgrade_in_event_loop(move |app| {
        if report.state == OutcomeState::PendingConfirmation {
            let queue = queue_for_ui.clone();
            slint::Timer::single_shot(TOPOLOGY_CONFIRM_TIMEOUT, move || queue.request_reconcile());
        }
        let succeeded = result.is_ok();
        apply_action_result_to_ui(
            &app,
            &queue_for_ui,
            &action,
            sequence,
            &outcome,
            rgb_switched_user,
            linked_result.as_ref().and_then(|(b, _, _)| *b),
            &report,
        );
        if let Some(auto) = automation_readback {
            app.set_change_profile_on_ac(auto.change_on_ac);
            app.set_profile_on_ac(auto.profile_on_ac as i32);
            app.set_change_profile_on_battery(auto.change_on_battery);
            app.set_profile_on_battery(auto.profile_on_battery as i32);
        }
        if let Some(ref curves) = fan_readback {
            let now = Instant::now();
            let active_custom = curves.iter().all(|c| c.enabled);
            app.set_custom_fans(active_custom);
            let mut editor = queue_for_ui
                .fan_editor
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match &action {
                Action::ApplyFanCurves { profile, .. } if succeeded => {
                    editor.on_apply_succeeded(*profile, Some(curves));
                }
                Action::ResetFanCurves(profile) if succeeded => {
                    editor.on_reset_succeeded(*profile, Some(curves));
                }
                Action::ApplyFanCurves { .. } | Action::ResetFanCurves(_) => {
                    editor.on_action_failed();
                    editor.sync_hardware(
                        u32::try_from(app.get_profile_id()).ok(),
                        Some(active_custom),
                        Some(curves),
                        app.get_fan_curves_available(),
                        app.get_fan_reset_available(),
                        app.get_ppt_enabled(),
                        now,
                    );
                }
                Action::FanPreset(profile, _)
                | Action::NamedFanPreset(profile, _)
                | Action::RestoreSavedUserCurves(profile)
                | Action::RepairCooling { profile, .. }
                | Action::AutomaticWithoutLimits(profile) => {
                    editor.sync_hardware(
                        Some(*profile),
                        Some(active_custom),
                        Some(curves),
                        app.get_fan_curves_available(),
                        app.get_fan_reset_available(),
                        app.get_ppt_enabled(),
                        now,
                    );
                }
                _ => {}
            }
            editor.push_to_ui(&app, now);
        } else if action.changes_fans() && !succeeded {
            let now = Instant::now();
            let mut editor = queue_for_ui
                .fan_editor
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            editor.on_action_failed();
            editor.push_to_ui(&app, now);
        }
        queue_for_ui.push_fan_verification_to_ui(&app);
        if let Some(ref gpu_state) = gpu_refresh {
            apply_gpu_state_to_ui(&app, Some(gpu_state));
        }
        if !queue_for_ui.has_pending_actions() {
            app.set_busy(false);
        }
        if !succeeded {
            // These can fail after changing the fans or the power limits.
            if matches!(
                action,
                Action::RepairCooling { .. }
                    | Action::AutomaticWithoutLimits(_)
                    | Action::Cooling(_)
            ) {
                queue_for_ui.request_poll();
            }
            if !app.window().is_visible() && app.show().is_ok() {
                app.invoke_refresh_requested();
            }
        } else {
            match &action {
                Action::Profile(_)
                | Action::CycleProfile
                | Action::OneShotCharge
                | Action::AcAutomation(_, _)
                | Action::BatteryAutomation(_, _)
                | Action::DisableNvidiaOnBattery(_)
                | Action::LinkedEpp(_)
                | Action::FanPreset(_, _)
                | Action::NamedFanPreset(_, _)
                | Action::RestoreSavedUserCurves(_)
                | Action::RepairCooling { .. }
                | Action::AutomaticWithoutLimits(_)
                | Action::Cooling(_)
                | Action::ApplyFanCurves { .. }
                | Action::ResetFanCurves(_)
                | Action::GpuMode(_)
                | Action::CancelGpu
                | Action::CpuTuning { .. }
                | Action::CpuLimit { .. }
                | Action::SpptLimit { .. }
                | Action::FpptLimit { .. }
                | Action::GpuTemperature(_)
                | Action::NvBoost(_) => {
                    queue_for_ui.request_poll();
                }
                Action::DisplayRefresh { .. }
                | Action::BuiltinRefresh(_)
                | Action::DisplayOrientation { .. }
                    if app.window().is_visible() =>
                {
                    app.invoke_refresh_requested();
                }
                _ => {}
            }
        }
    })
    .map_err(|_| ())
}

pub(crate) fn complete_refresh_work(
    queue: &HardwareQueue,
    ui: &Weak<AppWindow>,
    force_ddc: bool,
    refresh_seq: u64,
    snapshot: Snapshot,
    auto_refresh_notice: Option<(OutcomeState, String)>,
    topology_result: Option<ActionResultReport>,
) -> Result<(), ()> {
    queue.set_hardware_flags(
        snapshot.profile.is_some() || !snapshot.choices.is_empty(),
        snapshot.limit.is_some(),
    );
    queue.finish_refresh();
    queue.set_cooling_reading(&snapshot);
    let queue_for_ui = queue.clone();
    ui.upgrade_in_event_loop(move |app| {
        {
            let settings = queue_for_ui.settings_snapshot();
            let cache = queue_for_ui
                .display_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let selected = cache.selected_connector.clone();
            let preserve_builtin_bri =
                !queue_for_ui.can_apply_prop_at(&PropKey::BuiltinBrightness, refresh_seq);
            let preserve_ext_bri =
                !queue_for_ui.can_apply_prop_at(&PropKey::DisplayBrightness(selected), refresh_seq);
            let prev_builtin_bri = app.get_builtin_brightness();
            let prev_ext_bri = app.get_display_brightness();
            let failed_draft = queue_for_ui.failed_draft_for_selected(&cache);
            snapshot.display(&app, &cache, &settings, failed_draft, &queue_for_ui);
            queue_for_ui.push_fan_verification_to_ui(&app);
            queue_for_ui.sync_confirmations_after_snapshot(&app, &cache);
            if preserve_builtin_bri && prev_builtin_bri >= 0 {
                app.set_builtin_brightness(prev_builtin_bri);
            }
            if preserve_ext_bri && prev_ext_bri >= 0 {
                app.set_display_brightness(prev_ext_bri);
            }
        }
        if let Some((state, message)) = auto_refresh_notice {
            app.set_status_error(matches!(state, OutcomeState::OutcomeUnknown));
            app.set_action_outcome_state(state.as_str().into());
            app.set_action_outcome_target("builtin".into());
            app.set_status(message.into());
        }
        if let Some(report) = topology_result.filter(|report| {
            let target = report.target.as_label();
            app.get_action_outcome_target().as_str() == target
                && app.get_action_outcome_state().as_str() == "pending"
        }) {
            app.set_status_error(report.state != OutcomeState::Confirmed);
            app.set_action_outcome_state(report.state.as_str().into());
            app.set_status(report.message.into());
        }
        if force_ddc && !queue_for_ui.has_full_refresh_active_or_pending() {
            app.set_refreshing(false);
        }
    })
    .map_err(|_| ())
}

pub fn run(queue: HardwareQueue, ui: Weak<AppWindow>) {
    let mut client = None;
    let mut ppd: Option<PowerProfilesClient> = None;
    let mut display: Option<DisplayClient> = None;
    let mut auto_refresh = AutoRefresh::default();
    let mut pending_topology: Option<PendingTopologyChange> = None;
    loop {
        let result = match queue.next_work() {
            WorkItem::Shutdown => break,
            WorkItem::Action(QueuedAction {
                action,
                sequence,
                request_id,
                ..
            }) => {
                let mut outcome = ActionOutcome::Done;
                let mut linked_result = None;
                let mut automation_readback: Option<PlatformAutomationState> = None;
                let mut fan_readback: Option<Vec<FanCurveProfile>> = None;
                let mut gpu_refresh: Option<GpuModeState> = None;
                let mut resolved_target: Option<DisplayTarget> = None;
                let mut step_ext_update: Option<(DisplayTarget, i32)> = None;
                let mut rgb_switched_user = false;
                let mut rgb_preset_applied: Option<Vec<(&'static str, i32)>> = None;
                let stale_target = matches!(action.target(), ActionTarget::ExternalMonitor(_))
                    && queue
                        .display_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .stale;
                queue.power_limit_write_started(&action);
                let result = match &action {
                    _ if stale_target => Err(zbus::Error::Failure("Display target is unavailable until discovery succeeds".into())),
                    Action::BuiltinRefresh(_) | Action::DisplayRefresh { .. } | Action::DisplayOrientation { .. }
                        if pending_topology.is_some() || auto_refresh.awaiting_confirmation.is_some_and(|deadline| Instant::now() < deadline) =>
                    {
                        Err(zbus::Error::Failure("Confirm or revert the pending display change before requesting another".into()))
                    }
                    Action::CycleProfile => match connect(&mut client) {
                        Ok(c) => match c.cycle_profile() {
                            Ok(profile) => {
                                outcome = ActionOutcome::Profile(profile);
                                Ok(())
                            }
                            Err(asus_err) if AsusDbusClient::is_service_unavailable(&asus_err) => {
                                match cycle_power_profile(&mut ppd) {
                                    Ok(profile) => {
                                        outcome = ActionOutcome::Profile(profile);
                                        Ok(())
                                    }
                                    Err(_) => Err(asus_err),
                                }
                            }
                            Err(asus_err) => Err(asus_err),
                        },
                        Err(asus_err) => match cycle_power_profile(&mut ppd) {
                            Ok(profile) => {
                                outcome = ActionOutcome::Profile(profile);
                                Ok(())
                            }
                            Err(_) => Err(asus_err),
                        },
                    },
                    Action::Profile(profile) => match connect(&mut client) {
                        Ok(c) => match c.set_profile(*profile) {
                            Ok(()) => Ok(()),
                            Err(asus_err) if AsusDbusClient::is_service_unavailable(&asus_err) => {
                                match Profile::from_u32(*profile) {
                                    Some(prof) => power_profiles_client(&mut ppd)
                                        .and_then(|p| p.set_profile(prof))
                                        .or(Err(asus_err)),
                                    None => Err(asus_err),
                                }
                            }
                            Err(asus_err) => Err(asus_err),
                        },
                        Err(asus_err) => match Profile::from_u32(*profile) {
                            Some(prof) => power_profiles_client(&mut ppd)
                                .and_then(|p| p.set_profile(prof))
                                .or(Err(asus_err)),
                            None => Err(asus_err),
                        },
                    },
                    Action::AcAutomation(enabled, target)
                    | Action::BatteryAutomation(enabled, target) => {
                        let is_ac = matches!(action, Action::AcAutomation(_, _));
                        match connect(&mut client) {
                            Ok(c) => {
                                let res = if is_ac {
                                    c.apply_ac_automation(*enabled, *target)
                                } else {
                                    c.apply_battery_automation(*enabled, *target)
                                };
                                match res {
                                    Ok(AutomationApplyReport {
                                        state,
                                        partial_detail,
                                    }) => {
                                        automation_readback = Some(state);
                                        if let Some(detail) = partial_detail {
                                            outcome = ActionOutcome::PartiallyApplied { detail };
                                        }
                                        Ok(())
                                    }
                                    Err(err) => {
                                        automation_readback = c.platform_automation_state().ok();
                                        Err(err)
                                    }
                                }
                            }
                            Err(err) => Err(err),
                        }
                    }
                    Action::FanPreset(profile, enabled) => connect(&mut client).and_then(|c| {
                        let profile_before = c.get_active_profile().ok().map(|p| p as u32);
                        if *enabled {
                            if let Ok(existing) = c.get_fan_curves(*profile) {
                                queue.maybe_preserve_user_curve(*profile, &existing);
                            }
                        }
                        let res = c.set_responsive_fans(*profile, *enabled);
                        let after_curves = c.get_fan_curves(*profile).ok();
                        if let Some(ref curves) = after_curves {
                            queue.set_fan_baseline(Some((*profile, curves.clone())));
                            fan_readback = Some(curves.clone());
                        }
                        let profile_after = c.get_active_profile().ok().map(|p| p as u32);
                        let err_msg = res.as_ref().err().map(|e| e.to_string());
                        queue.log_fan_operation(
                            if *enabled {
                                "fan_preset_responsive_enable"
                            } else {
                                "fan_preset_disable_automatic"
                            },
                            profile_before,
                            profile_after,
                            after_curves.as_deref(),
                            kernel_fan_modes().ok(),
                            err_msg.as_deref(),
                        );
                        res
                    }),
                    Action::NamedFanPreset(profile, preset) => connect(&mut client).and_then(|c| {
                        let profile_before = c.get_active_profile().ok().map(|p| p as u32);
                        if let Ok(existing) = c.get_fan_curves(*profile) {
                            queue.maybe_preserve_user_curve(*profile, &existing);
                        }
                        let res = c.apply_named_fan_preset(*profile, *preset);
                        let after_curves = match &res {
                            Ok(curves) => Some(curves.clone()),
                            Err(_) => c.get_fan_curves(*profile).ok(),
                        };
                        if let Some(ref curves) = after_curves {
                            queue.set_fan_baseline(Some((*profile, curves.clone())));
                            fan_readback = Some(curves.clone());
                        }
                        let profile_after = c.get_active_profile().ok().map(|p| p as u32);
                        let err_msg = res.as_ref().err().map(|e| e.to_string());
                        queue.log_fan_operation(
                            &format!("apply_named_preset:{}", preset.as_id()),
                            profile_before,
                            profile_after,
                            after_curves.as_deref(),
                            kernel_fan_modes().ok(),
                            err_msg.as_deref(),
                        );
                        res.map(|_| ())
                    }),
                    Action::RestoreSavedUserCurves(profile) => connect(&mut client).and_then(|c| {
                        let profile_before = c.get_active_profile().ok().map(|p| p as u32);
                        let Some(saved_curves) = queue.take_preserved_user_curve(*profile) else {
                            return Err(zbus::Error::Failure(
                                "No preserved user curve found for this profile".into(),
                            ));
                        };
                        let res = c.set_custom_fan_curves(*profile, &saved_curves);
                        let after_curves = c.get_fan_curves(*profile).ok();
                        if let Some(ref curves) = after_curves {
                            queue.set_fan_baseline(Some((*profile, curves.clone())));
                            fan_readback = Some(curves.clone());
                        }
                        let profile_after = c.get_active_profile().ok().map(|p| p as u32);
                        let err_msg = res.as_ref().err().map(|e| e.to_string());
                        queue.log_fan_operation(
                            "restore_preserved_user_curve",
                            profile_before,
                            profile_after,
                            after_curves.as_deref(),
                            kernel_fan_modes().ok(),
                            err_msg.as_deref(),
                        );
                        res
                    }),
                    Action::RepairCooling {
                        profile,
                        restore_curve,
                    } => connect(&mut client).and_then(|c| {
                        let profile_before = c.get_active_profile().ok().map(|p| p as u32);
                        let res = if *restore_curve {
                            queue
                                .take_preserved_user_curve(*profile)
                                .ok_or_else(|| {
                                    zbus::Error::Failure(
                                        "There is no saved curve for this profile; nothing was changed"
                                            .into(),
                                    )
                                })
                                .and_then(|saved| c.repair_cooling(*profile, Some(&saved)))
                        } else {
                            c.repair_cooling(*profile, None)
                        };
                        let after_curves = c.get_fan_curves(*profile).ok();
                        if let Some(ref curves) = after_curves {
                            queue.set_fan_baseline(Some((*profile, curves.clone())));
                            fan_readback = Some(curves.clone());
                        }
                        let profile_after = c.get_active_profile().ok().map(|p| p as u32);
                        let err_msg = res.as_ref().err().map(|e| e.to_string());
                        queue.log_fan_operation(
                            if *restore_curve {
                                "repair_cooling_restore_curve"
                            } else {
                                "repair_cooling_automatic"
                            },
                            profile_before,
                            profile_after,
                            after_curves.as_deref(),
                            kernel_fan_modes().ok(),
                            err_msg.as_deref(),
                        );
                        let message = cooling_restored_message(*restore_curve, res?);
                        outcome = ActionOutcome::Completed(message);
                        Ok(())
                    }),
                    Action::AutomaticWithoutLimits(profile) => {
                        connect(&mut client).and_then(|c| {
                            let profile_before = c.get_active_profile().ok().map(|p| p as u32);
                            let res = c.return_to_automatic_without_limits(*profile);
                            let after_curves = c.get_fan_curves(*profile).ok();
                            if let Some(ref curves) = after_curves {
                                queue.set_fan_baseline(Some((*profile, curves.clone())));
                                fan_readback = Some(curves.clone());
                            }
                            let profile_after = c.get_active_profile().ok().map(|p| p as u32);
                            let err_msg = res.as_ref().err().map(|e| e.to_string());
                            queue.log_fan_operation(
                                "automatic_without_power_limits",
                                profile_before,
                                profile_after,
                                after_curves.as_deref(),
                                kernel_fan_modes().ok(),
                                err_msg.as_deref(),
                            );
                            outcome =
                                ActionOutcome::Completed(cooling_restored_message(false, res?));
                            Ok(())
                        })
                    }
                    Action::Cooling(request) => connect(&mut client).and_then(|c| {
                        outcome =
                            ActionOutcome::Completed(cooling::run_request(&queue, c, *request)?);
                        Ok(())
                    }),
                    Action::ResetFanCurves(profile) => connect(&mut client).and_then(|c| {
                        let profile_before = c.get_active_profile().ok().map(|p| p as u32);
                        let res = c.reset_fan_curves_to_defaults(*profile);
                        let after_curves = c.get_fan_curves(*profile).ok();
                        if let Some(ref curves) = after_curves {
                            queue.set_fan_baseline(Some((*profile, curves.clone())));
                            fan_readback = Some(curves.clone());
                        }
                        let profile_after = c.get_active_profile().ok().map(|p| p as u32);
                        let err_msg = res.as_ref().err().map(|e| e.to_string());
                        queue.log_fan_operation(
                            "reset_fan_curves_to_defaults",
                            profile_before,
                            profile_after,
                            after_curves.as_deref(),
                            kernel_fan_modes().ok(),
                            err_msg.as_deref(),
                        );
                        res
                    }),
                    Action::ApplyFanCurves {
                        profile,
                        baseline,
                        edits,
                        enable,
                    } => connect(&mut client).and_then(|c| {
                        let profile_before = c.get_active_profile().ok().map(|p| p as u32);
                        let keep_limits = *enable
                            && queue.settings_snapshot().edit_fans_with_power_limits
                            && c.ppt_enabled().unwrap_or(false);
                        let res = if keep_limits {
                            c.edit_fan_curves_keeping_limits(*profile, baseline, edits)
                        } else {
                            c.apply_fan_curve_edits(*profile, baseline, edits, *enable)
                        };
                        if keep_limits && res.is_ok() {
                            outcome = ActionOutcome::Completed(CURVES_WITH_LIMITS_MESSAGE.into());
                        }
                        let after_curves = match &res {
                            Ok(applied) => {
                                queue.maybe_preserve_user_curve(*profile, &applied.curves);
                                Some(applied.curves.clone())
                            }
                            Err(_) => c.get_fan_curves(*profile).ok(),
                        };
                        if let Some(ref curves) = after_curves {
                            queue.set_fan_baseline(Some((*profile, curves.clone())));
                            fan_readback = Some(curves.clone());
                        }
                        let profile_after = c.get_active_profile().ok().map(|p| p as u32);
                        let err_msg = res.as_ref().err().map(|e| e.to_string());
                        queue.log_fan_operation(
                            "apply_custom_fan_curves",
                            profile_before,
                            profile_after,
                            after_curves.as_deref(),
                            kernel_fan_modes().ok(),
                            err_msg.as_deref(),
                        );
                        res.map(|_| ())
                    }),
                    Action::CpuTuning { enabled, context } => connect(&mut client).and_then(|c| {
                        if let Some(detail) = c.set_ppt_enabled_in_context(*enabled, *context)? {
                            outcome = ActionOutcome::PartiallyApplied { detail };
                        }
                        Ok(())
                    }),
                    Action::CpuLimit { watts, context } => connect(&mut client).and_then(|c| {
                        let res = c.set_spl_limit_in_context(*watts, *context)?;
                        if let Some(detail) = res.partial_detail {
                            outcome = ActionOutcome::PartiallyApplied { detail };
                        }
                        Ok(())
                    }),
                    Action::SpptLimit { watts, context } => connect(&mut client).and_then(|c| {
                        let res = c.set_sppt_limit_in_context(*watts, *context)?;
                        if let Some(detail) = res.partial_detail {
                            outcome = ActionOutcome::PartiallyApplied { detail };
                        }
                        Ok(())
                    }),
                    Action::FpptLimit { watts, context } => connect(&mut client).and_then(|c| {
                        let res = c.set_fppt_limit_in_context(*watts, *context)?;
                        if let Some(detail) = res.partial_detail {
                            outcome = ActionOutcome::PartiallyApplied { detail };
                        }
                        Ok(())
                    }),
                    Action::GpuMode(_) | Action::CancelGpu => {
                        let res = connect(&mut client).and_then(|c| action.apply(c));
                        gpu_refresh = connect(&mut client)
                            .and_then(|c| c.gpu_mode_state())
                            .ok();
                        res
                    }
                    Action::StepMonitorBrightness(delta) => {
                        display_client(&mut display).and_then(|d| {
                            let target = d.resolve_display_target(None)?;
                            let floor = queue.floor_for_target(&target);
                            let (resolved, new_ui, new_hw) =
                                d.step_external_brightness_with_floor(&target, *delta, floor)?;
                            resolved_target = Some(resolved.clone());
                            step_ext_update = Some((resolved, new_hw));
                            outcome = ActionOutcome::Brightness(new_ui);
                            Ok(())
                        })
                    }
                    Action::StepLaptopBrightness(delta) => {
                        display_client(&mut display).and_then(|d| {
                            match d.step_builtin_brightness(*delta) {
                                Ok(pct) => {
                                    outcome = ActionOutcome::BuiltinBrightness(pct);
                                    Ok(())
                                }
                                Err(e) => Err(e),
                            }
                        })
                    }
                    Action::LinkedBrightness(value) => {
                        match apply_linked_brightness(&queue, &mut display, *value) {
                            Ok((builtin_pct, externals, succeeded_labels, failures)) => {
                                if !failures.is_empty() {
                                    outcome = ActionOutcome::PartiallyApplied {
                                        detail: format!(
                                            "Linked brightness updated [{}]; failed [{}]",
                                            succeeded_labels.join(", "),
                                            failures.join("; ")
                                        ),
                                    };
                                }
                                linked_result = Some((builtin_pct, externals, failures));
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Action::BuiltinBrightness(value) => display_client(&mut display)
                        .and_then(|display| display.set_builtin_brightness(*value)),
                    Action::BuiltinRefresh(value) => display_client(&mut display)
                        .and_then(|display| match value {
                            DisplayRefreshSelection::Rate(hz) => display.set_refresh_rate_target(true, *hz),
                            DisplayRefreshSelection::Mode(id) => display.set_builtin_mode_by_id(id),
                        })
                        .map(|status| outcome = ActionOutcome::Topology(status)),
                    Action::DisplayBrightness { target, value } => {
                        let floor = queue.floor_for_target(target);
                        let hw_val = controls::ui_brightness_to_ddc(*value, floor);
                        display_client(&mut display).and_then(|display| {
                            display.set_external_brightness_targeted(target, hw_val)
                        })
                    }
                    Action::DisplayRefresh { target, value } => display_client(&mut display)
                        .and_then(|display| match value {
                            DisplayRefreshSelection::Rate(hz) => display.set_external_refresh_rate_targeted(target, *hz),
                            DisplayRefreshSelection::Mode(id) => display.set_external_mode_targeted(target, id),
                        })
                        .map(|status| outcome = ActionOutcome::Topology(status)),
                    Action::DisplayContrast { target, value } => {
                        display_client(&mut display)
                            .and_then(|display| display.set_contrast_targeted(target, *value))
                    }
                    Action::DisplayColorPreset { target, preset } => {
                        display_client(&mut display).and_then(|display| {
                            display.set_color_preset_raw_targeted(target, ui_preset_to_vcp(*preset))
                        })
                    }
                    Action::DisplayColorPresetRaw { target, vcp } => {
                        display_client(&mut display).and_then(|display| {
                            display.set_color_preset_raw_targeted(target, *vcp)
                        })
                    }
                    Action::DisplayRgbChannel {
                        target,
                        channel,
                        value,
                    } => display_client(&mut display).and_then(|display| {
                        let switched = display.set_rgb_channel_targeted(target, *channel, *value)?;
                        rgb_switched_user = switched;
                        Ok(())
                    }),
                    Action::DisplayRgbPreset {
                        target,
                        rgb: (r, g, b),
                    } => display_client(&mut display).and_then(|display| {
                        let batch = display.set_rgb_gains_targeted(
                            target,
                            Some(*r),
                            Some(*g),
                            Some(*b),
                        )?;
                        rgb_switched_user = batch.switched_to_user_preset;
                        if batch.applied.is_empty() && !batch.failed.is_empty() {
                            let errs: Vec<String> = batch
                                .failed
                                .iter()
                                .map(|(ch, e)| format!("{ch}: {e}"))
                                .collect();
                            return Err(zbus::Error::Failure(format!(
                                "RGB preset failed ({})",
                                errs.join("; ")
                            )));
                        }
                        if !batch.failed.is_empty() {
                            let ok: Vec<String> = batch
                                .applied
                                .iter()
                                .map(|(ch, v)| format!("{ch} {v}%"))
                                .collect();
                            let bad: Vec<String> = batch
                                .failed
                                .iter()
                                .map(|(ch, e)| format!("{ch}: {e}"))
                                .collect();
                            outcome = ActionOutcome::PartiallyApplied {
                                detail: format!(
                                    "RGB preset partially applied (updated: {}; failed: {})",
                                    ok.join(", "),
                                    bad.join("; ")
                                ),
                            };
                        }
                        rgb_preset_applied = Some(batch.applied);
                        Ok(())
                    }),
                    Action::DisplayInput { target, vcp } => display_client(&mut display)
                        .and_then(|display| {
                            let resolved = match target.as_ref() {
                                Some(t) => t.clone(),
                                None => display.resolve_display_target(None)?,
                            };
                            let status = display.set_input_source_targeted(&resolved, *vcp)?;
                            resolved_target = Some(resolved);
                            if let VcpWriteStatus::AcceptedUnverified { detail } = status {
                                outcome = ActionOutcome::AcceptedUnverified { detail };
                            }
                            Ok(())
                        }),
                    Action::DisplayScaling { target, vcp } => display_client(&mut display)
                        .and_then(|display| display.set_scaling_mode_targeted(target, *vcp)),
                    Action::MonitorVolume { target, value } => display_client(&mut display)
                        .and_then(|display| display.set_monitor_volume_targeted(target, *value)),
                    Action::MonitorMute { target, muted } => display_client(&mut display)
                        .and_then(|display| display.set_monitor_mute_targeted(target, *muted)),
                    Action::SystemVolume(value) => display_client(&mut display)
                        .and_then(|display| display.set_system_volume(*value)),
                    Action::SystemMute(muted) => display_client(&mut display)
                        .and_then(|display| display.set_system_mute(*muted)),
                    Action::DisplaySleep { target } => display_client(&mut display)
                        .and_then(|display| {
                            let resolved = match target.as_ref() {
                                Some(t) => t.clone(),
                                None => display.resolve_display_target(None)?,
                            };
                            let status = display.sleep_display_targeted(&resolved)?;
                            resolved_target = Some(resolved);
                            if let VcpWriteStatus::AcceptedUnverified { detail } = status {
                                outcome = ActionOutcome::AcceptedUnverified { detail };
                            }
                            Ok(())
                        }),
                    Action::DisplayOrientation { target, value } => {
                        display_client(&mut display).and_then(|display| {
                            display.set_orientation_targeted(target, *value)
                        }).map(|status| outcome = ActionOutcome::Topology(status))
                    }
                    _ => connect(&mut client).and_then(|client| action.apply(client)),
                };
                queue.power_limit_write_finished(&action, result.is_ok());
                complete_action_work(
                    &queue,
                    &ui,
                    &mut pending_topology,
                    action,
                    sequence,
                    request_id,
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
                    },
                )
            }
            WorkItem::Refresh(kind) => {
                let refresh_seq = queue.current_sequence();
                let force_ddc = matches!(kind, RefreshKind::Full);
                let disp_result = display_client(&mut display).and_then(|d| d.snapshot(force_ddc));
                let mut snapshot = Snapshot::read_with_fallback(&mut client, &mut ppd);
                queue.reconcile_snapshot_thermal_context(&snapshot);
                if cooling::keep_cooling(&queue, &mut client, &mut snapshot) {
                    let _ = ui.upgrade_in_event_loop(|app| {
                        app.set_status_error(true);
                        app.set_action_outcome_state("unknown".into());
                        app.set_status(
                            "Your cooling settings could not be put back. Check the Cooling page."
                                .into(),
                        );
                        if !app.window().is_visible() {
                            let _ = app.show();
                        }
                    });
                }
                if let (Some(profile), Some(curves)) =
                    (snapshot.profile, snapshot.fan_curves.as_ref())
                {
                    queue.set_fan_baseline(Some((profile as u32, curves.clone())));
                } else if snapshot.profile.is_some() {
                    queue.set_fan_baseline(None);
                }
                let mut auto_refresh_notice = None;
                let topology_result = if pending_topology
                    .as_ref()
                    .is_some_and(|change| Instant::now() >= change.deadline)
                {
                    pending_topology
                        .take()
                        .map(|change| change.readback(disp_result.as_ref().ok()))
                } else {
                    None
                };
                if let Ok(mut disp) = disp_result {
                    if let Err(error) = queue.update_settings(|s| {
                        controls::migrate_legacy_ddc_floors(s, &disp.external_displays);
                    }) {
                        let _ = ui.upgrade_in_event_loop(move |app| {
                            app.set_desktop_settings_status(
                                format!("Could not save monitor calibration: {error}").into(),
                            );
                        });
                    }
                    snapshot.builtin_available = disp.builtin_available;
                    snapshot.builtin_name = disp.builtin_name.take();
                    snapshot.builtin_brightness = disp.builtin_brightness;
                    snapshot.builtin_brightness_actual = disp.builtin_brightness_actual;
                    snapshot.builtin_brightness_note = disp.builtin_brightness_note.take();
                    snapshot.builtin_refresh = disp.builtin_refresh;
                    snapshot.builtin_current_mode_id = disp.builtin_current_mode_id.clone();
                    snapshot.builtin_available_modes =
                        std::mem::take(&mut disp.builtin_available_modes);

                    if !queue.is_auto_refresh_enabled() {
                        if auto_refresh
                            .awaiting_confirmation
                            .is_none_or(|deadline| Instant::now() >= deadline)
                        {
                            auto_refresh = AutoRefresh::default();
                        }
                    } else if let Some(ac) = (pending_topology.is_none()
                        && topology_result.is_none())
                    .then(zervelith_core::battery::system_ac_online)
                    .flatten()
                    {
                        if let (Some((current, _, _)), Some(target)) = (
                            disp.builtin_refresh,
                            auto_refresh_target(
                                true,
                                disp.builtin_available,
                                disp.mirrored,
                                disp.builtin_refresh,
                                Some(ac),
                            ),
                        ) {
                            auto_refresh_notice = auto_refresh.poll(
                                (queue.auto_refresh_epoch(), ac, target),
                                current,
                                Instant::now(),
                                || {
                                    display_client(&mut display)
                                        .and_then(|d| d.set_refresh_rate_target(true, target))
                                },
                            );
                        }
                    }

                    let mut cache = queue
                        .display_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let probe_needed = merge_display_snapshot(&mut cache, disp, force_ddc);
                    drop(cache);
                    if probe_needed {
                        queue.request_full_refresh();
                    }
                } else {
                    queue
                        .display_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .stale = true;
                }
                if snapshot.profile.is_none() {
                    ppd = None;
                }
                if !snapshot.power_profiles_only
                    && snapshot.profile.is_none()
                    && snapshot.limit.is_none()
                    && !snapshot.one_shot_charge_supported
                    && snapshot.overdrive.is_none()
                    && snapshot.aura_status.is_none()
                {
                    client = None;
                }
                complete_refresh_work(
                    &queue,
                    &ui,
                    force_ddc,
                    refresh_seq,
                    snapshot,
                    auto_refresh_notice,
                    topology_result,
                )
            }
        };
        if result.is_err() {
            break;
        }
    }
    queue.close();
}

fn cycle_power_profile(ppd: &mut Option<PowerProfilesClient>) -> zbus::Result<Profile> {
    let client = power_profiles_client(ppd)?;
    let avail = client.available_profiles().unwrap_or_default();
    let current = client.active_profile()?;
    let order: Vec<Profile> = if avail.is_empty() {
        vec![Profile::Balanced, Profile::Performance, Profile::Quiet]
    } else {
        avail
    };
    let idx = order.iter().position(|&p| p == current).unwrap_or(0);
    let next = order[(idx + 1) % order.len()];
    client.set_profile(next)?;
    Ok(next)
}

fn apply_linked_brightness(
    queue: &HardwareQueue,
    display: &mut Option<DisplayClient>,
    value: i32,
) -> zbus::Result<LinkedBrightnessResult> {
    let settings = queue.settings_snapshot();
    let (externals, topology_stale): (Vec<(DisplayTarget, bool)>, bool) = {
        let cache = queue
            .display_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let externals = cache
            .externals
            .iter()
            .map(|ext| (ext.target(), ext.ddc_available))
            .collect();
        (externals, cache.stale)
    };
    let client = display_client(display)?;
    let builtin_pct = value.clamp(5, 100);
    let mut builtin_ok = None;
    let mut last_err = None;
    let mut succeeded_labels = Vec::new();
    let mut failures = Vec::new();
    match client.set_builtin_brightness(builtin_pct) {
        Ok(()) => {
            builtin_ok = Some(builtin_pct);
            succeeded_labels.push(format!("Laptop {builtin_pct}%"));
        }
        Err(err) => {
            failures.push(format!("Laptop: {err}"));
            last_err = Some(err);
        }
    }

    let mut updated_externals = Vec::new();
    for (target, ddc_available) in externals {
        if !ddc_available || topology_stale {
            failures.push(format!(
                "{}: {}",
                target.display_label(),
                if topology_stale {
                    "display discovery is stale"
                } else {
                    "DDC/CI unavailable"
                }
            ));
            continue;
        }
        let floor = controls::floor_for_target(&settings, &target);
        let hw_val = controls::ui_brightness_to_ddc(value, floor);
        let label = target.display_label();
        match client.set_external_brightness_targeted(&target, hw_val) {
            Ok(()) => {
                succeeded_labels.push(format!("{label} {value}%"));
                updated_externals.push((target, hw_val));
            }
            Err(err) => {
                failures.push(format!("{label}: {err}"));
                last_err = Some(err);
            }
        }
    }

    if builtin_ok.is_none() && updated_externals.is_empty() {
        return Err(last_err.unwrap_or_else(|| {
            zbus::Error::Failure("No controllable display available for linked brightness".into())
        }));
    }
    Ok((builtin_ok, updated_externals, succeeded_labels, failures))
}

/// asusd sends the limits again after a curve write, which does not show the firmware follows them.
const CURVES_WITH_LIMITS_MESSAGE: &str = "Custom fan curves confirmed. Stored power limits are unchanged and accepted by asusd. Not yet confirmed by measurement.";

fn cooling_restored_message(curve_restored: bool, limit_removed: bool) -> String {
    let cooling = if curve_restored {
        "Your saved fan curve is active again."
    } else {
        "Cooling is back to automatic."
    };
    if limit_removed {
        format!("{cooling} The custom power limits were removed and stay off until you enable CPU Power Tuning again.")
    } else {
        cooling.into()
    }
}

fn classify_error_outcome(error: &zbus::Error) -> OutcomeState {
    if matches!(
        error,
        zbus::Error::FDO(fdo)
            if matches!(fdo.as_ref(), zbus::fdo::Error::InvalidArgs(_))
    ) {
        return OutcomeState::RejectedBeforeWrite;
    }
    let msg = error.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("nothing was changed") {
        return OutcomeState::RejectedBeforeWrite;
    }
    if msg.contains(CURVES_RESTORED) || msg.contains(SETTINGS_RESTORED) {
        return OutcomeState::Restored;
    }
    if lower.contains("unknown")
        || lower.contains("could not be verified")
        || lower.contains("could not be confirmed")
        || lower.contains("timed out")
        || lower.contains("no reply")
    {
        return OutcomeState::OutcomeUnknown;
    }
    if lower.contains("unavailable")
        || lower.contains("unverified")
        || lower.contains("inconsistent")
        || lower.contains("restore default cpu limits")
        || lower.contains("must include")
        || lower.contains("must be")
        || lower.contains("expired before execution")
        || lower.contains("does not match")
        || lower.contains("switched before write")
        || lower.contains("unsupported")
        || lower.contains("does not advertise")
        || lower.contains("not advertised")
        || lower.contains("not supported")
        || lower.contains("no matching")
        || lower.contains("ambiguous")
        || lower.contains("cancel or apply")
        || lower.contains("confirm or revert")
        || lower.contains("cooling duty must")
        || lower.contains("switch to automatic")
        || lower.contains("not monotonic")
        || lower.contains("changed externally")
        || lower.contains("step by")
        || lower.contains("outside the firmware range")
        || lower.contains("cannot exceed")
        || lower.contains("cannot be below")
        || lower.contains("profile changed")
        || lower.contains("power source changed")
        || lower.contains("invalid")
    {
        return OutcomeState::RejectedBeforeWrite;
    }
    OutcomeState::OutcomeUnknown
}

fn build_action_report(
    sequence: u64,
    action: &Action,
    outcome: &ActionOutcome,
    error: Option<&zbus::Error>,
) -> ActionResultReport {
    let label = action.label().unwrap_or("Hardware change");
    let target = action.target();
    if let Some(err) = error {
        let state = classify_error_outcome(err);
        let prefix = match state {
            OutcomeState::RejectedBeforeWrite => "rejected before write",
            OutcomeState::Restored => "not changed",
            OutcomeState::OutcomeUnknown => "outcome unknown",
            OutcomeState::PartiallyApplied => "partially applied",
            OutcomeState::Confirmed => "confirmed",
            OutcomeState::Accepted => "accepted",
            OutcomeState::PendingConfirmation => "pending confirmation",
        };
        return ActionResultReport {
            sequence,
            target,
            state,
            label,
            message: format!("{label} {prefix}: {err}"),
        };
    }

    if let ActionOutcome::PartiallyApplied { detail } = outcome {
        return ActionResultReport {
            sequence,
            target,
            state: OutcomeState::PartiallyApplied,
            label,
            message: detail.clone(),
        };
    }

    if let ActionOutcome::AcceptedUnverified { detail } = outcome {
        return ActionResultReport {
            sequence,
            target,
            state: OutcomeState::OutcomeUnknown,
            label,
            message: detail.clone(),
        };
    }

    if let ActionOutcome::Topology(TopologyApplyStatus::PendingConfirmation { detail }) = outcome {
        return ActionResultReport {
            sequence,
            target,
            state: OutcomeState::PendingConfirmation,
            label,
            message: detail.clone(),
        };
    }

    // asusd reads these back from its own config, so a match only means it stored them.
    let accepted = match action {
        Action::CpuTuning { enabled: false, .. } => Some(format!("{label} turned off in asusd")),
        _ if action.sets_cpu_power_limit() => Some(format!(
            "{label} accepted by asusd. Not yet confirmed by measurement."
        )),
        Action::GpuTemperature(_) | Action::NvBoost(_) => {
            Some(format!("{label} accepted by asusd"))
        }
        _ => None,
    };
    if let Some(message) = accepted {
        return ActionResultReport {
            sequence,
            target,
            state: OutcomeState::Accepted,
            label,
            message,
        };
    }

    let message = if matches!(action, Action::GpuMode(_)) {
        "GPU change queued. Restart required.".into()
    } else if matches!(
        outcome,
        ActionOutcome::Topology(TopologyApplyStatus::Applied)
    ) {
        format!("{label} applied")
    } else if let ActionOutcome::Completed(message) = outcome {
        message.clone()
    } else if let ActionOutcome::Profile(profile) = outcome {
        format!("Operating mode: {}", profile.as_str())
    } else if let ActionOutcome::Brightness(pct) = outcome {
        format!("Monitor brightness {pct}%")
    } else if let ActionOutcome::BuiltinBrightness(pct) = outcome {
        format!("Laptop brightness {pct}%")
    } else {
        format!("{label} confirmed")
    };

    ActionResultReport {
        sequence,
        target,
        state: OutcomeState::Confirmed,
        label,
        message,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_action_result_to_ui(
    app: &AppWindow,
    queue: &HardwareQueue,
    action: &Action,
    sequence: u64,
    outcome: &ActionOutcome,
    rgb_switched_user: bool,
    linked_builtin: Option<i32>,
    report: &ActionResultReport,
) {
    let allow_ui_value_update = queue.is_latest_for_ui(action, sequence);
    if let Action::DisplayBrightness { target, value } = action {
        match report.state {
            OutcomeState::Confirmed | OutcomeState::Accepted | OutcomeState::PartiallyApplied => {
                queue.clear_failed_brightness_if_target(target);
                if queue.matches_selected_target(app, target) {
                    app.set_display_failed_brightness_draft(-1);
                }
            }
            OutcomeState::RejectedBeforeWrite
            | OutcomeState::Restored
            | OutcomeState::OutcomeUnknown => {
                if allow_ui_value_update && queue.matches_selected_target(app, target) {
                    queue.set_failed_brightness_draft(Some((target.clone(), *value)));
                    app.set_display_failed_brightness_draft(*value);
                }
            }
            OutcomeState::PendingConfirmation => {}
        }
    }
    match report.state {
        OutcomeState::Confirmed | OutcomeState::Accepted | OutcomeState::PartiallyApplied => {
            if action.sets_cpu_power_limit()
                || (matches!(action, Action::ApplyFanCurves { .. }) && app.get_ppt_enabled())
            {
                // Do not leave the verdict on the old limit beside the new value.
                crate::telemetry::show_power_limit_state(
                    app,
                    Some(PowerLimitState::AcceptedByAsusd),
                );
            }
            if allow_ui_value_update {
                if !matches!(
                    (action, outcome),
                    (
                        Action::DisplayRgbPreset { .. },
                        ActionOutcome::PartiallyApplied { .. }
                    )
                ) {
                    action.show_confirmed_value(app, queue, rgb_switched_user);
                }
                if matches!(outcome, ActionOutcome::PartiallyApplied { .. })
                    || linked_builtin.is_some()
                {
                    if let Some(b) = linked_builtin {
                        app.set_builtin_brightness(b);
                    }
                    let settings = queue.settings_snapshot();
                    let cache = queue
                        .display_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let failed = queue.failed_draft_for_selected(&cache);
                    apply_display_cache_to_ui(app, &cache, &settings, failed);
                }
                match outcome {
                    ActionOutcome::Profile(profile) => {
                        app.set_profile(profile.as_str().into());
                        app.set_profile_id(*profile as i32);
                    }
                    ActionOutcome::Brightness(ui_pct) => {
                        if app.get_selected_external_index() <= 0 {
                            app.set_display_brightness(*ui_pct);
                        }
                    }
                    ActionOutcome::BuiltinBrightness(pct) => {
                        app.set_builtin_brightness(*pct);
                    }
                    ActionOutcome::Done
                    | ActionOutcome::Completed(_)
                    | ActionOutcome::PartiallyApplied { .. }
                    | ActionOutcome::Topology(_)
                    | ActionOutcome::AcceptedUnverified { .. } => {}
                }
            }
            app.set_status_error(matches!(report.state, OutcomeState::PartiallyApplied));
        }
        OutcomeState::RejectedBeforeWrite
        | OutcomeState::Restored
        | OutcomeState::OutcomeUnknown => {
            app.set_status_error(true);
        }
        OutcomeState::PendingConfirmation => app.set_status_error(false),
    }
    app.set_action_outcome_state(report.state.as_str().into());
    app.set_action_outcome_target(report.target.as_label().into());
    app.set_status(report.message.clone().into());
}

fn auto_refresh_target(
    enabled: bool,
    builtin_available: bool,
    mirrored: bool,
    builtin_refresh: Option<(i32, i32, i32)>,
    ac_online: Option<bool>,
) -> Option<i32> {
    if !enabled || !builtin_available || mirrored {
        return None;
    }
    let (_, low, high) = builtin_refresh?;
    if low <= 0 || high <= low {
        return None;
    }
    Some(if ac_online? { high } else { low })
}

pub(crate) struct PendingTopologyChange {
    action: Action,
    report: ActionResultReport,
    deadline: Instant,
}

impl PendingTopologyChange {
    fn readback(mut self, snapshot: Option<&DisplaySnapshot>) -> ActionResultReport {
        let applied = snapshot.is_some_and(|snapshot| {
            let external = |target: &DisplayTarget| {
                snapshot
                    .external_displays
                    .iter()
                    .find(|ext| ext.target() == *target)
            };
            match self.action {
                Action::BuiltinRefresh(ref value) => match value {
                    DisplayRefreshSelection::Rate(hz) => {
                        snapshot.builtin_refresh.is_some_and(|rate| rate.0 == *hz)
                    }
                    DisplayRefreshSelection::Mode(id) => {
                        snapshot.builtin_current_mode_id.as_ref() == Some(id)
                    }
                },
                Action::DisplayRefresh {
                    ref target,
                    ref value,
                } => external(target).is_some_and(|ext| match value {
                    DisplayRefreshSelection::Rate(hz) => {
                        ext.refresh.is_some_and(|rate| rate.0 == *hz)
                    }
                    DisplayRefreshSelection::Mode(id) => ext.current_mode_id.as_ref() == Some(id),
                }),
                Action::DisplayOrientation { ref target, value } => {
                    external(target).is_some_and(|ext| {
                        ext.orientation
                            .is_some_and(|orientation| orientation as i32 == value)
                    })
                }
                _ => false,
            }
        });
        self.report.state = if applied {
            OutcomeState::Confirmed
        } else {
            OutcomeState::OutcomeUnknown
        };
        self.report.message = if applied {
            format!("{} verified", self.report.label)
        } else {
            format!(
                "{} could not be verified after confirmation. Check the current display settings.",
                self.report.label
            )
        };
        self.report
    }
}

#[derive(Default)]
struct AutoRefresh {
    request: Option<(u64, bool, i32)>,
    attempts: u8,
    next_attempt: Option<Instant>,
    awaiting_confirmation: Option<Instant>,
    complete: bool,
}

impl AutoRefresh {
    fn poll(
        &mut self,
        request: (u64, bool, i32),
        current: i32,
        now: Instant,
        apply: impl FnOnce() -> zbus::Result<TopologyApplyStatus>,
    ) -> Option<(OutcomeState, String)> {
        let pending = self.awaiting_confirmation;
        if pending.is_some_and(|deadline| now < deadline) {
            return None;
        }
        if self.request != Some(request) {
            *self = Self {
                request: Some(request),
                ..Self::default()
            };
        }
        if self.complete {
            return None;
        }
        let (_, ac, target) = request;
        if current == target {
            self.complete = true;
            self.awaiting_confirmation = None;
            return (self.attempts > 0).then(|| {
                (
                    OutcomeState::Confirmed,
                    format!(
                        "Auto refresh verified at {target} Hz ({})",
                        if ac { "AC" } else { "Battery" }
                    ),
                )
            });
        }
        if self.awaiting_confirmation.take().is_some() {
            self.complete = true;
            return Some((
                OutcomeState::OutcomeUnknown,
                format!("Display stayed at {current} Hz after auto refresh requested {target} Hz"),
            ));
        }
        if self.next_attempt.is_some_and(|time| now < time) {
            return None;
        }
        if self.attempts == 3 {
            self.complete = true;
            return Some((
                OutcomeState::OutcomeUnknown,
                format!("Could not verify auto refresh at {target} Hz after three attempts"),
            ));
        }
        self.attempts += 1;
        match apply() {
            Ok(TopologyApplyStatus::Applied) => {
                self.next_attempt = Some(now + Duration::from_secs(5));
                None
            }
            Ok(TopologyApplyStatus::PendingConfirmation { detail }) => {
                self.awaiting_confirmation = Some(now + TOPOLOGY_CONFIRM_TIMEOUT);
                Some((OutcomeState::PendingConfirmation, detail))
            }
            Err(err) => {
                if zervelith_core::display::change_result_is_unknown(&err) {
                    // The change may still have happened. Read the rate back later, never repeat it.
                    self.awaiting_confirmation = Some(now + TOPOLOGY_CONFIRM_TIMEOUT);
                } else {
                    self.next_attempt = Some(now + Duration::from_secs(25));
                }
                Some((
                    OutcomeState::OutcomeUnknown,
                    format!("Auto refresh to {target} Hz could not be verified: {err}"),
                ))
            }
        }
    }
}

fn snapshot_same_monitor(prev: &ExternalDisplaySnapshot, next: &ExternalDisplaySnapshot) -> bool {
    prev.id == next.id
        && prev.drm_device == next.drm_device
        && prev.attachment_revision == next.attachment_revision
        && prev.edid_vendor == next.edid_vendor
        && prev.edid_model == next.edid_model
        && prev.edid_serial == next.edid_serial
        && prev.edid_product_code == next.edid_product_code
        && prev.edid_serial_binary == next.edid_serial_binary
}

pub(crate) fn merge_display_snapshot(
    cache: &mut DisplaySelectionState,
    disp: zervelith_core::dbus::display::DisplaySnapshot,
    force_ddc: bool,
) -> bool {
    let probe_needed = !force_ddc
        && (cache.stale
            || disp.external_displays.iter().any(|ext| {
                !cache
                    .externals
                    .iter()
                    .any(|prev| snapshot_same_monitor(prev, ext))
            }))
        && !disp.external_displays.is_empty();
    cache.stale = false;
    cache.topology_backend = disp.topology_backend;
    cache.supports_refresh_switch = disp.supports_refresh_switch;
    cache.supports_rotation = disp.supports_rotation;
    cache.mirrored = disp.mirrored;
    cache.system_audio = disp.system_audio;
    if force_ddc {
        cache.ddc_polled = true;
        cache.externals = disp.external_displays;
    } else {
        let mut next = disp.external_displays;
        for ext in &mut next {
            if let Some(prev) = cache
                .externals
                .iter()
                .find(|p| snapshot_same_monitor(p, ext))
            {
                ext.bus = prev.bus;
                ext.ddc_available = prev.ddc_available;
                ext.ddc_status = prev.ddc_status.clone();
                ext.ddc_audio_supported = prev.ddc_audio_supported;
                ext.ddc_volume = prev.ddc_volume;
                ext.brightness = prev.brightness;
                ext.contrast = prev.contrast;
                ext.color_preset = prev.color_preset;
                ext.rgb_gain = prev.rgb_gain;
                ext.rgb_gain_channels = prev.rgb_gain_channels;
                ext.input_source = prev.input_source;
                ext.scaling_mode = prev.scaling_mode;
                if ext.capabilities.is_none() {
                    ext.capabilities = prev.capabilities.clone();
                }
            }
        }
        cache.externals = next;
    }
    if !cache
        .externals
        .iter()
        .any(|ext| Some(&ext.id) == cache.selected_connector.as_ref())
    {
        cache.selected_connector = cache.externals.first().map(|ext| ext.id.clone());
    }
    probe_needed
}

fn update_display_cache_after_action(
    queue: &HardwareQueue,
    action: &Action,
    outcome: &ActionOutcome,
    resolved_target: Option<&DisplayTarget>,
    rgb_switched_user: bool,
    rgb_preset_applied: Option<&[(&'static str, i32)]>,
) {
    match action {
        Action::DisplayBrightness { target, value } => {
            let hw_val = controls::ui_brightness_to_ddc(*value, queue.floor_for_target(target));
            queue.update_cached_target(target, |ext| ext.brightness = Some(hw_val));
        }
        Action::DisplayContrast { target, value } => {
            queue.update_cached_target(target, |ext| ext.contrast = Some(*value));
        }
        Action::DisplayColorPreset { target, preset } => {
            queue.update_cached_target(target, |ext| {
                ext.color_preset = Some(ui_preset_to_vcp(*preset))
            });
        }
        Action::DisplayColorPresetRaw { target, vcp } => {
            queue.update_cached_target(target, |ext| ext.color_preset = Some(*vcp));
        }
        Action::DisplayRgbChannel {
            target,
            channel,
            value,
        } => {
            queue.update_cached_target(target, |ext| {
                if rgb_switched_user {
                    ext.color_preset = Some(0x0b);
                }
                match channel {
                    RgbChannel::Red => ext.rgb_gain_channels.0 = Some(*value),
                    RgbChannel::Green => ext.rgb_gain_channels.1 = Some(*value),
                    RgbChannel::Blue => ext.rgb_gain_channels.2 = Some(*value),
                }
                ext.rgb_gain = match ext.rgb_gain_channels {
                    (Some(r), Some(g), Some(b)) => Some((r, g, b)),
                    _ => None,
                };
            });
        }
        Action::DisplayRgbPreset { target, .. } => {
            queue.update_cached_target(target, |ext| {
                if rgb_switched_user {
                    ext.color_preset = Some(0x0b);
                }
                if let Some(applied) = rgb_preset_applied {
                    for &(ch, val) in applied {
                        match ch {
                            "Red" => ext.rgb_gain_channels.0 = Some(val),
                            "Green" => ext.rgb_gain_channels.1 = Some(val),
                            "Blue" => ext.rgb_gain_channels.2 = Some(val),
                            _ => {}
                        }
                    }
                    ext.rgb_gain = match ext.rgb_gain_channels {
                        (Some(r), Some(g), Some(b)) => Some((r, g, b)),
                        _ => None,
                    };
                }
            });
        }
        Action::DisplayInput { target, vcp } => {
            if !matches!(outcome, ActionOutcome::AcceptedUnverified { .. }) {
                if let Some(t) = target.as_ref().or(resolved_target) {
                    queue.update_cached_target(t, |ext| ext.input_source = Some(*vcp));
                }
            }
        }
        Action::DisplayScaling { target, vcp } => {
            queue.update_cached_target(target, |ext| ext.scaling_mode = Some(*vcp));
        }
        Action::MonitorVolume { target, value } => {
            queue.update_cached_target(target, |ext| {
                let muted = ext.ddc_volume.is_some_and(|(_, m)| m);
                ext.ddc_volume = Some((*value, muted));
            });
        }
        Action::MonitorMute { target, muted } => {
            queue.update_cached_target(target, |ext| {
                if let Some((vol, _)) = ext.ddc_volume {
                    ext.ddc_volume = Some((vol, *muted));
                }
            });
        }
        Action::SystemVolume(value) => {
            let mut cache = queue
                .display_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let muted = cache.system_audio.is_some_and(|(_, m)| m);
            cache.system_audio = Some((*value, muted));
        }
        Action::SystemMute(muted) => {
            let mut cache = queue
                .display_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((vol, _)) = cache.system_audio {
                cache.system_audio = Some((vol, *muted));
            }
        }
        _ => {}
    }
}

fn display_client(display: &mut Option<DisplayClient>) -> zbus::Result<&DisplayClient> {
    match display {
        Some(existing) => Ok(existing),
        None => Ok(display.insert(DisplayClient::new()?)),
    }
}

pub(crate) fn connect(client: &mut Option<AsusDbusClient>) -> zbus::Result<&AsusDbusClient> {
    match client {
        Some(existing) => Ok(existing),
        None => Ok(client.insert(AsusDbusClient::new()?)),
    }
}

fn power_profiles_client(
    ppd: &mut Option<PowerProfilesClient>,
) -> zbus::Result<&PowerProfilesClient> {
    match ppd {
        Some(existing) => Ok(existing),
        None => Ok(ppd.insert(PowerProfilesClient::new()?)),
    }
}

impl Action {
    /// Apply the result only to the display whose controls are currently visible.
    fn show_confirmed_value(
        &self,
        app: &AppWindow,
        queue: &HardwareQueue,
        rgb_switched_user: bool,
    ) {
        if let Some(target) = self.action_target_obj() {
            if !queue.matches_selected_target(app, target) {
                return;
            }
        }
        match self {
            Self::ChargeLimit(limit) => app.set_charge_limit(i32::from(*limit)),
            Self::AcAutomation(enabled, profile) => {
                app.set_change_profile_on_ac(*enabled);
                if *enabled {
                    app.set_profile_on_ac(*profile as i32);
                }
            }
            Self::BatteryAutomation(enabled, profile) => {
                app.set_change_profile_on_battery(*enabled);
                if *enabled {
                    app.set_profile_on_battery(*profile as i32);
                }
            }
            Self::DisableNvidiaOnBattery(enabled) => app.set_disable_nvidia_on_battery(*enabled),
            Self::LinkedEpp(enabled) => app.set_linked_epp(*enabled),
            Self::ApplyFanCurves { enable, .. } => {
                app.set_custom_fans(*enable);
            }
            Self::ResetFanCurves(_) => app.set_custom_fans(false),
            Self::RepairCooling { .. } | Self::AutomaticWithoutLimits(_) => {
                app.set_ppt_enabled(false);
            }
            // A mode can change several values, so the reading that follows shows them.
            Self::Cooling(_) => {}
            Self::CpuLimit { watts, .. } => app.set_spl(value_with_unit(Some(*watts), " W")),
            Self::SpptLimit { watts, .. } => {
                app.set_sppt_watts(value_with_unit(Some(*watts), " W"))
            }
            Self::FpptLimit { watts, .. } => {
                app.set_fppt_watts(value_with_unit(Some(*watts), " W"))
            }
            Self::NvBoost(watts) => app.set_nv_boost_watts(value_with_unit(Some(*watts), " W")),
            Self::PanelOverdrive(enabled) => app.set_overdrive(*enabled),
            Self::Brightness(level) => app.set_brightness(i32::try_from(*level).unwrap_or(-1)),
            Self::AuraMode(mode) => {
                app.set_aura_mode_id(i32::try_from(*mode).unwrap_or(-1));
                app.set_current_effect(controls::aura_name(*mode).into());
                app.set_active_color("".into());
            }
            Self::AuraColor((r, g, b)) => {
                app.set_aura_mode_id(0);
                app.set_current_effect(controls::aura_name(0).into());
                app.set_active_color(format!("#{r:02X}{g:02X}{b:02X}").into());
            }
            Self::GpuMode(_) => app.set_gpu_queued(true),
            Self::CancelGpu => app.set_gpu_queued(false),
            Self::CpuTuning { enabled, .. } => app.set_ppt_enabled(*enabled),
            Self::BuiltinBrightness(value) => app.set_builtin_brightness(*value),
            Self::DisplayBrightness { value, .. } => app.set_display_brightness(*value),
            Self::DisplayContrast { value, .. } => app.set_display_contrast(*value),
            Self::DisplayColorPreset { preset, .. } => {
                app.set_display_color_preset(*preset);
                app.set_display_color_preset_raw(i32::from(ui_preset_to_vcp(*preset)));
            }
            Self::DisplayColorPresetRaw { vcp, .. } => {
                app.set_display_color_preset_raw(i32::from(*vcp));
                app.set_display_color_preset(vcp_preset_to_ui(*vcp));
            }
            Self::DisplayRgbChannel { channel, value, .. } => {
                if rgb_switched_user {
                    app.set_display_color_preset(4);
                    app.set_display_color_preset_raw(0x0b);
                }
                match channel {
                    RgbChannel::Red => app.set_display_rgb_r(*value),
                    RgbChannel::Green => app.set_display_rgb_g(*value),
                    RgbChannel::Blue => app.set_display_rgb_b(*value),
                }
            }
            Self::DisplayRgbPreset { rgb: (r, g, b), .. } => {
                app.set_display_color_preset(4);
                app.set_display_color_preset_raw(0x0b);
                app.set_display_rgb_r(*r);
                app.set_display_rgb_g(*g);
                app.set_display_rgb_b(*b);
            }
            Self::DisplayInput { vcp, .. } => app.set_display_input_current(i32::from(*vcp)),
            Self::DisplayScaling { vcp, .. } => app.set_display_scaling_current(i32::from(*vcp)),
            Self::MonitorVolume { value, .. } => app.set_display_volume(*value),
            Self::MonitorMute { muted, .. } => app.set_display_muted(*muted),
            Self::SystemVolume(value) => app.set_system_volume(*value),
            Self::SystemMute(muted) => app.set_system_muted(*muted),
            Self::Refresh
            | Self::CycleProfile
            | Self::StepMonitorBrightness(_)
            | Self::StepLaptopBrightness(_)
            | Self::LinkedBrightness(_)
            | Self::OneShotCharge
            | Self::Profile(_)
            | Self::FanPreset(_, _)
            | Self::NamedFanPreset(_, _)
            | Self::RestoreSavedUserCurves(_)
            | Self::GpuTemperature(_)
            | Self::BuiltinRefresh(_)
            | Self::DisplayRefresh { .. }
            | Self::DisplaySleep { .. }
            | Self::DisplayOrientation { .. } => {}
        }
    }
}

fn format_fan_op_line(op: &FanOperationRecord) -> String {
    let profile_text = match (op.profile_before, op.profile_after) {
        (Some(a), Some(b)) if a != b => format!(
            "{} -> {}",
            Profile::from_u32(a).map_or("?", |p| p.as_str()),
            Profile::from_u32(b).map_or("?", |p| p.as_str())
        ),
        (_, Some(b)) => Profile::from_u32(b).map_or("?".into(), |p| p.as_str().into()),
        _ => "Unknown".into(),
    };
    let kernel = op
        .kernel_fan_modes
        .map_or_else(|| "?".into(), |m| format!("[{}, {}]", m[0], m[1]));
    let err_suffix = op
        .error
        .as_deref()
        .map_or_else(String::new, |e| format!(" · err: {e}"));
    format!(
        "{} · {} ({profile_text}) · {} · kernel {kernel}{err_suffix}",
        op.op_id,
        op.initiating_action,
        op.verification_state.label()
    )
}

fn format_fan_ops_summary(ops: &[FanOperationRecord]) -> String {
    if ops.is_empty() {
        return "No fan control operations logged yet".into();
    }
    ops.iter()
        .rev()
        .take(4)
        .map(format_fan_op_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_incidents_summary(incidents: &[ThermalIncident]) -> String {
    if incidents.is_empty() {
        return "No >90°C thermal incidents recorded".into();
    }
    incidents
        .iter()
        .rev()
        .take(4)
        .map(|inc| {
            let procs = if inc.top_processes.is_empty() {
                "unknown".into()
            } else {
                inc.top_processes
                    .iter()
                    .take(3)
                    .map(|p| format!("{} ({:.0}%)", p.name, p.cpu_percent))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let rec = inc
                .recovery_seconds_to_below_75c
                .map_or_else(|| "ongoing".into(), |s| format!("{s:.0}s to <75°C"));
            format!(
                "{} · peak {:.1}°C · {} · fans {:?}/{:?} RPM · procs: {procs}",
                inc.incident_id, inc.peak_temp_c, rec, inc.cpu_fan_rpm, inc.gpu_fan_rpm
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use zervelith_core::ddcci_linux::EdidSummary;

    fn target(connector: &str) -> DisplayTarget {
        DisplayTarget {
            connector: connector.into(),
            ..Default::default()
        }
    }

    fn rich_target(
        connector: &str,
        drm_device: &str,
        revision: u64,
        serial_binary: u32,
    ) -> DisplayTarget {
        DisplayTarget {
            connector: connector.into(),
            drm_device: Some(drm_device.into()),
            revision,
            edid: Some(EdidSummary {
                vendor: "DEL".into(),
                product_code: 0x4210,
                serial_binary,
                model: "U2723QE".into(),
                serial: String::new(),
            }),
        }
    }

    #[test]
    fn refresh_queue_coalesces_full_and_never_stacks_poll_behind_refresh() {
        let queue = HardwareQueue::new();

        // While a Full refresh is in flight, Poll must NOT stack behind it.
        queue.set_refresh_in_flight_for_test(Some(RefreshKind::Full));
        queue.request_poll();
        let (actions, pending) = queue.drain_test_state();
        assert!(actions.is_empty());
        assert_eq!(pending, None);

        // MonitorsChanged (Full refresh) while refreshing is in flight MUST NOT be dropped.
        assert!(queue.request_full_refresh());
        // A follow-up Poll cannot downgrade Full to Fast.
        queue.request_poll();
        let (_, pending) = queue.drain_test_state();
        assert_eq!(pending, Some(RefreshKind::Full));
    }

    #[test]
    fn actions_remain_bounded_and_blocking_calls_unblock_on_shutdown() {
        let queue = HardwareQueue::new();
        for _ in 0..MAX_QUEUED_ACTIONS {
            assert!(queue.enqueue_action(Action::CancelGpu).is_ok());
        }
        assert!(queue.enqueue_action(Action::CancelGpu).is_err());
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), MAX_QUEUED_ACTIONS);

        let q2 = queue.clone();
        let waiter = std::thread::spawn(move || {
            q2.execute_blocking(Action::CycleProfile, Duration::from_secs(2))
        });
        std::thread::sleep(Duration::from_millis(20));
        queue.shutdown();
        let _ = queue.drain_test_state();
        let err = waiter.join().unwrap().unwrap_err();
        assert!(err.contains("stopped") || err.contains("shutting down"));
    }

    #[test]
    fn timed_out_queued_command_never_reaches_worker() {
        let queue = HardwareQueue::new();
        let result = queue.execute_blocking(Action::CycleProfile, Duration::from_millis(1));
        assert!(result.unwrap_err().contains("expired"));
        let (actions, _) = queue.drain_test_state();
        assert!(actions.is_empty(), "expired command must not run later");
    }

    #[test]
    fn expired_at_dequeue_is_rejected_without_starting() {
        let queue = HardwareQueue::new();
        let req_id = queue
            .push_tracked_action(Action::CycleProfile, Some(Instant::now()))
            .unwrap();
        queue.shutdown();
        // Shutdown cancels pending work even if the deadline has already elapsed.
        assert_eq!(
            queue.request_state_for_test(req_id),
            Some(RequestState::Finished(
                Err("Hardware worker stopped".into())
            ))
        );
        assert!(matches!(queue.next_work(), WorkItem::Shutdown));

        let queue = HardwareQueue::new();
        let req_id = queue
            .push_tracked_action(Action::CycleProfile, Some(Instant::now()))
            .unwrap();
        queue.request_full_refresh();
        assert!(matches!(
            queue.next_work(),
            WorkItem::Refresh(RefreshKind::Full)
        ));
        assert_eq!(
            queue.request_state_for_test(req_id),
            Some(RequestState::Expired)
        );
    }

    #[test]
    fn started_timeout_reports_unknown_and_worker_can_finish() {
        use std::sync::mpsc::sync_channel;
        let queue = HardwareQueue::new();
        let worker_queue = queue.clone();
        let (started_tx, started_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel(1);
        let worker = std::thread::spawn(move || {
            let WorkItem::Action(QueuedAction { request_id, .. }) = worker_queue.next_work() else {
                panic!("expected action")
            };
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            worker_queue.finish_action(request_id, Ok(ActionOutcome::Done));
        });
        let caller_queue = queue.clone();
        let caller = std::thread::spawn(move || {
            caller_queue.execute_blocking(Action::CycleProfile, Duration::from_millis(80))
        });
        started_rx.recv().unwrap();
        assert!(queue.has_pending_actions());
        let error = caller.join().unwrap().unwrap_err();
        assert!(error.contains("outcome is unknown"));
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(!queue.has_pending_actions());

        // Subsequent non-idempotent action must see a Full refresh barrier before starting.
        queue.enqueue_action(Action::CycleProfile).unwrap();
        assert!(matches!(
            queue.next_work(),
            WorkItem::Refresh(RefreshKind::Full)
        ));
        assert!(matches!(queue.next_work(), WorkItem::Action(_)));
    }

    #[test]
    fn finished_response_racing_deadline_returns_known_result() {
        use std::sync::mpsc::sync_channel;
        let queue = HardwareQueue::new();
        let worker_queue = queue.clone();
        let (started_tx, started_rx) = sync_channel(1);
        let worker = std::thread::spawn(move || {
            let WorkItem::Action(QueuedAction { request_id, .. }) = worker_queue.next_work() else {
                panic!("expected action")
            };
            started_tx.send(request_id).unwrap();
        });
        let caller_queue = queue.clone();
        let caller = std::thread::spawn(move || {
            caller_queue.execute_blocking(Action::CycleProfile, Duration::from_millis(25))
        });
        let req_id = started_rx.recv().unwrap();
        worker.join().unwrap();
        // Finish under queue lock right before or at deadline; caller must receive known outcome.
        queue.finish_action(req_id, Ok(ActionOutcome::Profile(Profile::Performance)));
        assert_eq!(
            caller.join().unwrap(),
            Ok(ActionOutcome::Profile(Profile::Performance))
        );
    }

    #[test]
    fn shutdown_cancels_queued_wakes_waiters_and_drains_active_call() {
        use std::sync::mpsc::sync_channel;
        let queue = HardwareQueue::new();
        let worker_queue = queue.clone();
        let (started_tx, started_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel(1);
        let worker = std::thread::spawn(move || {
            let WorkItem::Action(QueuedAction { request_id, .. }) = worker_queue.next_work() else {
                panic!("expected active action")
            };
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            worker_queue.finish_action(request_id, Ok(ActionOutcome::Done));
            assert!(matches!(worker_queue.next_work(), WorkItem::Shutdown));
        });
        let q1 = queue.clone();
        let active_caller = std::thread::spawn(move || {
            q1.execute_blocking(Action::CycleProfile, Duration::from_secs(2))
        });
        started_rx.recv().unwrap();

        let q2 = queue.clone();
        let queued_caller = std::thread::spawn(move || {
            q2.execute_blocking(Action::CancelGpu, Duration::from_secs(2))
        });
        while queue.queued_len_for_test() == 0 {
            std::thread::yield_now();
        }

        queue.shutdown();
        let queued_err = queued_caller.join().unwrap().unwrap_err();
        assert!(queued_err.contains("stopped"));

        // Active call still finishes cleanly and drains before worker observes Shutdown.
        release_tx.send(()).unwrap();
        assert_eq!(active_caller.join().unwrap(), Ok(ActionOutcome::Done));
        worker.join().unwrap();
    }

    #[test]
    fn auto_refresh_respects_opt_in_mirror_and_ac_state() {
        assert_eq!(
            auto_refresh_target(false, true, false, Some((60, 60, 144)), Some(true)),
            None
        );
        assert_eq!(
            auto_refresh_target(true, true, true, Some((60, 60, 144)), Some(true)),
            None
        );
        assert_eq!(
            auto_refresh_target(true, false, false, Some((60, 60, 144)), Some(true)),
            None
        );
        assert_eq!(
            auto_refresh_target(true, true, false, Some((60, 60, 144)), Some(true)),
            Some(144)
        );
        assert_eq!(
            auto_refresh_target(true, true, false, Some((144, 60, 144)), Some(false)),
            Some(60)
        );
        assert_eq!(
            auto_refresh_target(true, true, false, Some((60, 60, 144)), None),
            None
        );
    }

    #[test]
    fn auto_refresh_retries_after_a_delay_and_verifies_by_readback() {
        let mut automation = AutoRefresh::default();
        let now = Instant::now();
        let request = (0, true, 144);
        let failure = automation.poll(request, 60, now, || {
            Err(zbus::Error::Failure("No reply".into()))
        });
        assert_eq!(failure.unwrap().0, OutcomeState::OutcomeUnknown);
        assert!(automation
            .poll(request, 60, now + Duration::from_secs(4), || panic!(
                "retried early"
            ))
            .is_none());
        assert!(automation
            .poll(request, 60, now + Duration::from_secs(26), || Ok(
                TopologyApplyStatus::Applied
            ))
            .is_none());
        let report = automation.poll(request, 144, now + Duration::from_secs(30), || {
            panic!("already applied")
        });
        assert_eq!(report.unwrap().0, OutcomeState::Confirmed);
    }

    #[test]
    fn applying_ends_with_the_fan_change_even_without_a_logged_result() {
        let state = |queue: &HardwareQueue| queue.thermal_ctx.lock().unwrap().fan_state;
        let queue = HardwareQueue::new();
        let before = state(&queue);
        queue.fan_change_started();
        queue.fan_change_started();
        assert_eq!(state(&queue), FanVerificationState::Applying);
        queue.fan_change_finished();
        assert_eq!(state(&queue), before);

        // A logged result is newer than the state from before the change.
        queue.fan_change_started();
        queue.log_fan_operation("test", None, None, None, None, Some("result unknown"));
        let logged = state(&queue);
        assert_ne!(logged, FanVerificationState::Applying);
        assert_ne!(logged, before);
        queue.fan_change_finished();
        assert_eq!(state(&queue), logged);
    }

    #[test]
    fn auto_refresh_reads_back_after_a_tool_timeout_and_never_repeats_it() {
        let now = Instant::now();
        let request = (0, true, 144);
        for (rate_later, expected) in [
            (144, OutcomeState::Confirmed),
            (60, OutcomeState::OutcomeUnknown),
        ] {
            let mut automation = AutoRefresh::default();
            let stopped = automation.poll(request, 60, now, || {
                Err(zbus::Error::Failure(
                    "xrandr did not respond within 10s and was stopped; \
                     the result of this change is unknown"
                        .into(),
                ))
            });
            assert_eq!(stopped.unwrap().0, OutcomeState::OutcomeUnknown);
            let later = now + TOPOLOGY_CONFIRM_TIMEOUT;
            let report = automation.poll(request, rate_later, later, || panic!("repeated"));
            assert_eq!(report.unwrap().0, expected);
            assert!(automation
                .poll(request, 60, later + Duration::from_secs(60), || panic!(
                    "repeated"
                ))
                .is_none());
        }
    }

    #[test]
    fn provisional_refresh_is_not_confirmed_and_cancel_does_not_reprompt() {
        let mut automation = AutoRefresh::default();
        let now = Instant::now();
        let request = (0, true, 144);
        let pending = automation.poll(request, 60, now, || {
            Ok(TopologyApplyStatus::PendingConfirmation {
                detail: "Confirm in GNOME".into(),
            })
        });
        assert_eq!(pending.unwrap().0, OutcomeState::PendingConfirmation);
        assert!(automation
            .poll(request, 144, now + Duration::from_secs(5), || panic!(
                "dialog is open"
            ))
            .is_none());
        let cancelled = automation.poll(request, 60, now + TOPOLOGY_CONFIRM_TIMEOUT, || {
            panic!("must not reopen")
        });
        assert_eq!(cancelled.unwrap().0, OutcomeState::OutcomeUnknown);
        assert!(automation
            .poll(request, 60, now + Duration::from_secs(60), || panic!(
                "same power event"
            ))
            .is_none());
    }

    #[test]
    fn mode_confirmation_checks_the_exact_mode_and_attachment() {
        let mut ext = ExternalDisplaySnapshot {
            id: "DP-1".into(),
            attachment_revision: 1,
            current_mode_id: Some("mode-a".into()),
            refresh: Some((60, 60, 144)),
            ..Default::default()
        };
        let action = Action::DisplayRefresh {
            target: ext.target(),
            value: DisplayRefreshSelection::Mode("mode-b".into()),
        };
        let outcome = ActionOutcome::Topology(TopologyApplyStatus::PendingConfirmation {
            detail: "Confirm in GNOME".into(),
        });
        let report = build_action_report(1, &action, &outcome, None);
        assert_eq!(report.state, OutcomeState::PendingConfirmation);
        let resolve = |ext: ExternalDisplaySnapshot| {
            PendingTopologyChange {
                action: action.clone(),
                report: report.clone(),
                deadline: Instant::now(),
            }
            .readback(Some(&DisplaySnapshot {
                external_displays: vec![ext],
                ..Default::default()
            }))
            .state
        };
        assert_eq!(resolve(ext.clone()), OutcomeState::OutcomeUnknown);
        ext.current_mode_id = Some("mode-b".into());
        assert_eq!(resolve(ext.clone()), OutcomeState::Confirmed);
        ext.attachment_revision = 2;
        assert_eq!(resolve(ext), OutcomeState::OutcomeUnknown);
    }

    #[test]
    fn poll_preserves_ddc_cache_only_for_matching_edid() {
        let mut cache = DisplaySelectionState::default();
        let ext = ExternalDisplaySnapshot {
            id: "HDMI-A-1".into(),
            name: "External MCCS Monitor".into(),
            edid_vendor: "LEN".into(),
            edid_model: "MCCS-Monitor".into(),
            edid_serial: "SER1".into(),
            ddc_available: true,
            brightness: Some(80),
            input_source: Some(0x11),
            ..Default::default()
        };
        let mut full = zervelith_core::dbus::display::DisplaySnapshot::default();
        full.external_displays.push(ext.clone());
        merge_display_snapshot(&mut cache, full, true);
        assert_eq!(cache.externals[0].brightness, Some(80));
        assert_eq!(cache.externals[0].input_source, Some(0x11));

        // Fast Poll with same monitor EDID preserves DDC fields.
        let mut poll = zervelith_core::dbus::display::DisplaySnapshot::default();
        poll.external_displays.push(ExternalDisplaySnapshot {
            id: "HDMI-A-1".into(),
            name: "External MCCS Monitor".into(),
            edid_vendor: "LEN".into(),
            edid_model: "MCCS-Monitor".into(),
            edid_serial: "SER1".into(),
            ..Default::default()
        });
        merge_display_snapshot(&mut cache, poll, false);
        assert_eq!(cache.externals[0].brightness, Some(80));
        assert_eq!(cache.externals[0].input_source, Some(0x11));

        // Fast Poll with swapped monitor EDID on same port does NOT leak stale DDC state.
        let mut swapped = zervelith_core::dbus::display::DisplaySnapshot::default();
        swapped.external_displays.push(ExternalDisplaySnapshot {
            id: "HDMI-A-1".into(),
            name: "Dell U2723QE".into(),
            edid_vendor: "DEL".into(),
            edid_model: "U2723QE".into(),
            edid_serial: "SER2".into(),
            ..Default::default()
        });
        merge_display_snapshot(&mut cache, swapped, false);
        assert_eq!(cache.externals[0].brightness, None);
        assert_eq!(cache.externals[0].input_source, None);
    }

    #[test]
    fn step_monitor_brightness_updates_primary_only_without_corrupting_secondary() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        let mon1 = ExternalDisplaySnapshot {
            id: "HDMI-A-1".into(),
            name: "Primary".into(),
            brightness: Some(40),
            ..Default::default()
        };
        let mon2 = ExternalDisplaySnapshot {
            id: "DP-2".into(),
            name: "Secondary".into(),
            brightness: Some(75),
            ..Default::default()
        };
        let t1 = mon1.target();
        {
            let mut cache = queue.display_cache.lock().unwrap();
            cache.externals = vec![mon1, mon2];
            cache.selected_connector = Some("DP-2".into());
        }

        // Emulate worker updating verified resolved target with hardware pct 70 and calibrated UI 50%.
        queue.update_cached_target(&t1, |ext| ext.brightness = Some(70));
        let action = Action::StepMonitorBrightness(10);
        let outcome = ActionOutcome::Brightness(50);
        let report = build_action_report(1, &action, &outcome, None);
        app.set_selected_external_index(0);
        apply_action_result_to_ui(&app, &queue, &action, 1, &outcome, false, None, &report);

        assert_eq!(app.get_display_brightness(), 50);
        let cache = queue.display_cache.lock().unwrap();
        assert_eq!(cache.externals[0].brightness, Some(70));
        assert_eq!(cache.externals[1].brightness, Some(75));
    }

    #[test]
    fn monitor_result_does_not_overwrite_another_selected_monitor() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        app.set_selected_external_connector("DP-2".into());
        app.set_display_brightness(75);
        Action::DisplayBrightness {
            target: target("DP-1"),
            value: 20,
        }
        .show_confirmed_value(&app, &queue, false);
        assert_eq!(app.get_display_brightness(), 75);
        Action::DisplayBrightness {
            target: target("DP-2"),
            value: 60,
        }
        .show_confirmed_value(&app, &queue, false);
        assert_eq!(app.get_display_brightness(), 60);
    }

    #[test]
    fn fan_editor_does_not_label_unknown_layouts_as_cpu_and_gpu() {
        let curve = |name: &str| FanCurveProfile {
            fan_name: name.into(),
            pwm: [0; 8],
            temp: [0; 8],
            enabled: false,
        };
        let valid = [curve("GPU"), curve("CPU")];
        let (cpu, gpu) = crate::fan_editor::select_cpu_gpu_curves(Some(&valid)).unwrap();
        assert_eq!(cpu.fan_name, "CPU");
        assert_eq!(gpu.fan_name, "GPU");
        let unknown = [curve("CPU"), curve("AUX")];
        assert!(crate::fan_editor::select_cpu_gpu_curves(Some(&unknown)).is_none());
        let third = [curve("CPU"), curve("GPU"), curve("MID")];
        assert!(crate::fan_editor::select_cpu_gpu_curves(Some(&third)).is_none());
    }

    #[test]
    fn late_result_for_disconnected_monitor_does_not_update_selection() {
        let queue = HardwareQueue::new();
        {
            let mut cache = queue.display_cache.lock().unwrap();
            cache.externals = vec![ExternalDisplaySnapshot {
                id: "DP-2".into(),
                brightness: Some(75),
                ..Default::default()
            }];
            cache.selected_connector = Some("DP-2".into());
        }
        queue.update_cached_target(&target("DP-1"), |ext| ext.brightness = Some(20));
        let cache = queue.display_cache.lock().unwrap();
        assert_eq!(cache.externals[0].brightness, Some(75));
    }

    #[test]
    fn slider_coalescing_does_not_cross_barriers() {
        let queue = HardwareQueue::new();
        let brightness = |value| Action::DisplayBrightness {
            target: target("DP-1"),
            value,
        };
        queue.enqueue_action(brightness(20)).unwrap();
        queue
            .enqueue_action(Action::DisplayInput {
                target: Some(target("DP-1")),
                vcp: 0x11,
            })
            .unwrap();
        queue.enqueue_action(brightness(80)).unwrap();
        queue
            .enqueue_action(Action::DisplaySleep {
                target: Some(target("DP-1")),
            })
            .unwrap();
        queue.enqueue_action(brightness(60)).unwrap();
        queue
            .enqueue_action(Action::DisplayRefresh {
                target: target("DP-1"),
                value: DisplayRefreshSelection::Rate(144),
            })
            .unwrap();
        queue.enqueue_action(brightness(40)).unwrap();
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 7);
        assert!(matches!(
            actions[0],
            Action::DisplayBrightness { value: 20, .. }
        ));
        assert!(matches!(actions[1], Action::DisplayInput { .. }));
        assert!(matches!(
            actions[2],
            Action::DisplayBrightness { value: 80, .. }
        ));
        assert!(matches!(actions[3], Action::DisplaySleep { .. }));
        assert!(matches!(
            actions[4],
            Action::DisplayBrightness { value: 60, .. }
        ));
        assert!(matches!(actions[5], Action::DisplayRefresh { .. }));
        assert!(matches!(
            actions[6],
            Action::DisplayBrightness { value: 40, .. }
        ));
    }

    #[test]
    fn older_operation_leaves_newer_draft_and_discovery_status_untouched() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        app.set_selected_external_connector("DP-1".into());
        app.set_status_summary_label("Mutter · 1/1 DDC".into());

        // Enqueue older brightness 30, then user edits draft to 85 while older op is running.
        let (_, seq) = queue
            .push_action(
                Action::DisplayBrightness {
                    target: target("DP-1"),
                    value: 30,
                },
                None,
                None,
            )
            .unwrap();
        app.set_display_brightness(85);
        queue.mark_draft_edited(PropKey::DisplayBrightness(Some("DP-1".into())));

        let action = Action::DisplayBrightness {
            target: target("DP-1"),
            value: 30,
        };
        let outcome = ActionOutcome::Done;
        let report = build_action_report(seq, &action, &outcome, None);
        apply_action_result_to_ui(&app, &queue, &action, seq, &outcome, false, None, &report);

        assert_eq!(app.get_display_brightness(), 85);
        assert_eq!(app.get_action_outcome_state().as_str(), "confirmed");
        assert_eq!(app.get_action_outcome_target().as_str(), "monitor:DP-1");
        assert_eq!(app.get_status_summary_label().as_str(), "Mutter · 1/1 DDC");
    }

    #[test]
    fn stored_power_limits_are_reported_as_accepted_not_confirmed() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        let context = TuningContext::default();
        let writes = [
            Action::CpuTuning {
                enabled: true,
                context,
            },
            Action::CpuLimit { watts: 25, context },
            Action::SpptLimit { watts: 35, context },
            Action::FpptLimit { watts: 35, context },
        ];
        for action in writes {
            crate::telemetry::show_power_limit_state(
                &app,
                Some(PowerLimitState::ConfirmedByMeasurement),
            );
            let outcome = ActionOutcome::Done;
            let report = build_action_report(1, &action, &outcome, None);
            apply_action_result_to_ui(&app, &queue, &action, 1, &outcome, false, None, &report);
            assert_eq!(app.get_action_outcome_state().as_str(), "accepted");
            assert!(app
                .get_status()
                .ends_with("accepted by asusd. Not yet confirmed by measurement."));
            assert!(!app.get_status_error());
            assert_eq!(
                app.get_cpu_limit_state().as_str(),
                PowerLimitState::AcceptedByAsusd.label()
            );
        }
        assert_eq!(app.get_spl().as_str(), "25 W");
        for action in [Action::GpuTemperature(80), Action::NvBoost(10)] {
            let report = build_action_report(1, &action, &ActionOutcome::Done, None);
            assert_eq!(report.state, OutcomeState::Accepted);
            assert!(!report.message.contains("confirmed"));
        }
    }

    #[test]
    fn power_limit_context_tracks_writes_profiles_and_disabled_tuning() {
        let queue = HardwareQueue::new();
        let read = || {
            let ctx = queue.thermal_ctx.lock().unwrap();
            ctx.power_limit_context(Some(true))
        };
        let context = TuningContext::default();
        let set_limit = Action::CpuLimit { watts: 25, context };
        assert_eq!(read().limits, None);

        queue.reconcile_snapshot_thermal_context(&Snapshot {
            ppt_enabled: Some(true),
            spl: Some(45),
            sppt: Some(65),
            fppt: Some(80),
            ..Snapshot::default()
        });
        let before = read();
        assert_eq!(before.limits.unwrap().spl, 45);

        queue.power_limit_write_started(&set_limit);
        assert!(read().request_pending);
        queue.power_limit_write_finished(&set_limit, false);
        let rejected = read();
        assert!(!rejected.request_pending);
        assert_eq!(rejected.limits, before.limits);

        queue.power_limit_write_started(&set_limit);
        queue.power_limit_write_finished(&set_limit, true);
        assert_eq!(read().limits.unwrap().spl, 25);

        // Rewriting the same limit or profile still discards earlier evidence.
        for action in [set_limit, Action::Profile(0), Action::CycleProfile] {
            let before = read();
            queue.power_limit_write_started(&action);
            assert_eq!(read().request_pending, action.sets_cpu_power_limit());
            queue.power_limit_write_finished(&action, true);
            assert_eq!(read().limits, before.limits);
            assert_ne!(read(), before);
        }

        let unrelated = read();
        queue.power_limit_write_started(&Action::ChargeLimit(80));
        queue.power_limit_write_finished(&Action::ChargeLimit(80), true);
        assert_eq!(read(), unrelated);

        let disable = Action::CpuTuning {
            enabled: false,
            context,
        };
        queue.power_limit_write_finished(&disable, true);
        assert_eq!(read().limits, None);
    }

    #[test]
    fn error_reports_distinguish_rejected_before_write_partial_and_unknown() {
        let rej = build_action_report(
            1,
            &Action::ResetFanCurves(1),
            &ActionOutcome::Done,
            Some(&zbus::Error::Failure(
                "Custom fan control is unavailable for this unverified fan layout".into(),
            )),
        );
        assert_eq!(rej.state, OutcomeState::RejectedBeforeWrite);

        let unk = build_action_report(
            2,
            &Action::ResetFanCurves(0),
            &ActionOutcome::Done,
            Some(&zbus::Error::Failure(
                "Fan update failed and automatic cooling could not be verified; cooling state is unknown".into(),
            )),
        );
        assert_eq!(unk.state, OutcomeState::OutcomeUnknown);

        let partial = build_action_report(
            3,
            &Action::LinkedBrightness(60),
            &ActionOutcome::PartiallyApplied {
                detail: "Linked brightness partially applied (DP-1: error)".into(),
            },
            None,
        );
        assert_eq!(partial.state, OutcomeState::PartiallyApplied);
    }

    #[test]
    fn a_cooling_mismatch_offers_repair_and_reports_the_removed_limit() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        let show = |repairable| {
            Snapshot {
                profile: Some(Profile::Balanced),
                custom_fans: Some(false),
                ppt_enabled: Some(true),
                fan_support: Some(FanLayoutSupport::ReadOnly {
                    reason: "kernel fan mode disagrees with asusd".into(),
                    repairable,
                }),
                ..Snapshot::default()
            }
            .display(
                &app,
                &DisplaySelectionState::default(),
                &controls::AppSettings::default(),
                None,
                &queue,
            );
        };
        show(true);
        assert!(app.get_fan_repair_available());
        // asusd alone says automatic here, and the kernel says otherwise.
        assert_eq!(app.get_fan_mode_label().as_str(), "Unknown");
        show(false);
        assert!(!app.get_fan_repair_available());
        assert_ne!(app.get_fan_read_only_reason().as_str(), "");

        let repair = Action::RepairCooling {
            profile: 0,
            restore_curve: false,
        };
        let outcome = ActionOutcome::Completed(cooling_restored_message(false, true));
        let report = build_action_report(1, &repair, &outcome, None);
        apply_action_result_to_ui(&app, &queue, &repair, 1, &outcome, false, None, &report);
        assert!(app.get_status().contains("power limits were removed"));
        assert!(!app.get_ppt_enabled());
        assert!(!cooling_restored_message(true, false).contains("limit"));
        for part in ["accepted by asusd", "Not yet confirmed by measurement."] {
            assert!(CURVES_WITH_LIMITS_MESSAGE.contains(part));
        }

        for (error, state) in [
            (
                "Custom fan control is read-only; nothing was changed",
                OutcomeState::RejectedBeforeWrite,
            ),
            (
                "fan write rejected. The previous curves were restored and read back, and the stored power limits are unchanged",
                OutcomeState::Restored,
            ),
            (
                "Automatic cooling could not be confirmed (fan write unavailable). Last readings: kernel fan modes [1, 1] (custom).",
                OutcomeState::OutcomeUnknown,
            ),
        ] {
            let error = zbus::Error::Failure(error.into());
            let report = build_action_report(1, &repair, &ActionOutcome::Done, Some(&error));
            assert_eq!(report.state, state);
        }
    }

    #[test]
    fn slider_actions_coalesce_to_latest_value_per_target() {
        let queue = HardwareQueue::new();
        queue
            .enqueue_action(Action::DisplayBrightness {
                target: target("HDMI-A-1"),
                value: 20,
            })
            .unwrap();
        queue
            .enqueue_action(Action::DisplayBrightness {
                target: target("DP-1"),
                value: 45,
            })
            .unwrap();
        queue
            .enqueue_action(Action::DisplayBrightness {
                target: target("HDMI-A-1"),
                value: 80,
            })
            .unwrap();
        queue.enqueue_action(Action::BuiltinBrightness(30)).unwrap();
        queue.enqueue_action(Action::BuiltinBrightness(65)).unwrap();

        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 4);
        match &actions[0] {
            Action::DisplayBrightness { target, value } => {
                assert_eq!(target.connector, "HDMI-A-1");
                assert_eq!(*value, 20);
            }
            _ => panic!("expected HDMI-A-1 display brightness"),
        }
        match &actions[1] {
            Action::DisplayBrightness { target, value } => {
                assert_eq!(target.connector, "DP-1");
                assert_eq!(*value, 45);
            }
            _ => panic!("expected DP-1 display brightness"),
        }
        assert!(matches!(
            &actions[2],
            Action::DisplayBrightness { value: 80, .. }
        ));
        assert!(matches!(actions[3], Action::BuiltinBrightness(65)));
    }

    #[test]
    fn ddc_permission_hint_and_status_summary_reflect_access_state() {
        let mut cache = DisplaySelectionState {
            topology_backend: "kscreen",
            ddc_polled: true,
            externals: vec![ExternalDisplaySnapshot {
                id: "DP-1".into(),
                name: "Dell U2723QE".into(),
                ddc_available: false,
                ddc_status: Some(DdcAccessStatus::PermissionDenied {
                    dev_path: "/dev/i2c-5".into(),
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(format_status_summary(&cache), "KScreen · DDC unavailable");
        let hint = format_ddc_permission_hint(&cache);
        assert!(hint.contains("60-ddcci-linux-i2c.rules"));

        cache.externals[0].ddc_available = true;
        cache.externals[0].ddc_status = Some(DdcAccessStatus::Available { bus: 5, edid: None });
        assert_eq!(format_status_summary(&cache), "KScreen · 1/1 DDC");
        cache.topology_backend = "GNOME Mutter";
        assert_eq!(format_status_summary(&cache), "Mutter · 1/1 DDC");
        assert!(format_ddc_permission_hint(&cache).is_empty());
    }

    #[test]
    fn ordered_profile_options_keep_quiet_and_low_power_distinct() {
        assert_eq!(
            ordered_profile_options(&[0, 1, 3]),
            (
                vec![3, 0, 1],
                vec!["Low power".into(), "Balanced".into(), "Performance".into(),]
            )
        );
        assert_eq!(
            ordered_profile_options(&[0, 1, 2, 3]),
            (
                vec![3, 2, 0, 1],
                vec![
                    "Low power".into(),
                    "Quiet".into(),
                    "Balanced".into(),
                    "Performance".into(),
                ]
            )
        );
    }

    #[test]
    fn build_fan_curve_edits_preserves_untouched_raw_pwm_22() {
        let queue = HardwareQueue::new();
        let baseline = vec![
            FanCurveProfile {
                fan_name: "GPU".into(),
                pwm: [10, 22, 42, 65, 95, 135, 185, 240],
                temp: [44, 51, 58, 65, 72, 80, 87, 94],
                enabled: false,
            },
            FanCurveProfile {
                fan_name: "CPU".into(),
                pwm: [8, 22, 40, 62, 90, 130, 180, 235],
                temp: [42, 49, 56, 63, 71, 79, 86, 93],
                enabled: false,
            },
        ];
        queue.set_fan_baseline_for_test(0, baseline.clone());
        let cpu_t: Vec<i32> = baseline[1].temp.iter().map(|&t| i32::from(t)).collect();
        let mut cpu_p: Vec<i32> = baseline[1]
            .pwm
            .iter()
            .map(|&p| controls::pwm_to_percent(p))
            .collect();
        let gpu_t: Vec<i32> = baseline[0].temp.iter().map(|&t| i32::from(t)).collect();
        let gpu_p: Vec<i32> = baseline[0]
            .pwm
            .iter()
            .map(|&p| controls::pwm_to_percent(p))
            .collect();

        // Change ONLY CPU index 4 duty percentage, leaving index 1 (raw PWM 22) untouched.
        cpu_p[4] = 45;
        let (captured, edits) = queue
            .build_fan_curve_edits(0, &cpu_t, &cpu_p, &gpu_t, &gpu_p)
            .unwrap();
        assert_eq!(captured, baseline);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].fan_name, "CPU");
        assert_eq!(edits[0].points[1], (None, None));
        assert_eq!(
            edits[0].points[4],
            (None, Some(controls::percent_to_pwm(45)))
        );

        // Mismatched profile rejects before queuing.
        assert!(queue
            .build_fan_curve_edits(1, &cpu_t, &cpu_p, &gpu_t, &gpu_p)
            .is_err());
    }

    #[test]
    fn apply_gpu_state_to_ui_sets_queued_target_and_supported_mask() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let state = GpuModeState {
            active_mode: 1,
            queued_mode: Some(0),
            queued_dgpu_disable: Some(1),
            queued_gpu_mux_mode: None,
            supported_modes: vec![0, 1],
            restart_required: true,
        };
        apply_gpu_state_to_ui(&app, Some(&state));
        assert_eq!(app.get_gpu_mode(), 1);
        assert!(app.get_gpu_queued());
        assert_eq!(app.get_gpu_queued_mode(), 0);
        assert_eq!(app.get_gpu_supported_modes(), 0b011);
        assert!(app
            .get_gpu_pending_label()
            .contains("Queued for restart: Eco"));
    }

    #[test]
    fn two_monitors_with_identical_model_and_distinct_binary_serials_stay_isolated() {
        let queue = HardwareQueue::new();
        let t_a = rich_target("DP-1", "card1", 1, 0x1111_1111);
        let t_b = rich_target("DP-2", "card1", 1, 0x2222_2222);
        let key_a = controls::monitor_target_settings_key(&t_a);
        let key_b = controls::monitor_target_settings_key(&t_b);
        assert_ne!(key_a, key_b);

        queue
            .update_settings_with(
                |s| {
                    s.ddc_min_floor.insert(key_a.clone(), 30);
                    s.ddc_min_floor.insert(key_b.clone(), 55);
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(queue.floor_for_target(&t_a), 30);
        assert_eq!(queue.floor_for_target(&t_b), 55);

        queue
            .enqueue_action(Action::DisplayBrightness {
                target: t_a.clone(),
                value: 20,
            })
            .unwrap();
        queue
            .enqueue_action(Action::DisplayBrightness {
                target: t_b.clone(),
                value: 45,
            })
            .unwrap();
        queue
            .enqueue_action(Action::DisplayBrightness {
                target: t_a.clone(),
                value: 80,
            })
            .unwrap();
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 3);
        assert!(
            matches!(&actions[1], Action::DisplayBrightness { target, value: 45 } if target == &t_b)
        );
        assert!(
            matches!(&actions[2], Action::DisplayBrightness { target, value: 80 } if target == &t_a)
        );
    }

    #[test]
    fn confirmation_invalidates_on_switch_hotplug_revision_caps_and_tab_change() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        let caps = MonitorCapabilities {
            supported_vcp: vec![VCP_INPUT_SOURCE, VCP_POWER_MODE],
            input_sources: vec![(0x11, "HDMI-1".into()), (0x0f, "DisplayPort-1".into())],
            power_modes: vec![1, 4],
            ..Default::default()
        };
        let mon_a = ExternalDisplaySnapshot {
            id: "DP-1".into(),
            drm_device: Some("card1".into()),
            attachment_revision: 1,
            name: "Dell U2723QE".into(),
            ddc_available: true,
            capabilities: Some(caps.clone()),
            ..Default::default()
        };
        let mon_b = ExternalDisplaySnapshot {
            id: "DP-2".into(),
            drm_device: Some("card1".into()),
            attachment_revision: 1,
            name: "LG UltraGear".into(),
            ddc_available: true,
            capabilities: Some(caps.clone()),
            ..Default::default()
        };
        {
            let mut cache = queue.display_cache.lock().unwrap();
            cache.externals = vec![mon_a.clone(), mon_b.clone()];
            cache.selected_connector = Some("DP-1".into());
            app.set_selected_external_connector("DP-1".into());
        }

        // First click arms input switch.
        assert!(queue.trigger_input_confirmation(&app, 0x0f).is_none());
        assert!(app.get_display_input_armed());
        assert_eq!(
            app.get_display_pending_input_label().as_str(),
            "DisplayPort-1"
        );

        // Switching selected monitor disarms confirmation.
        queue.select_external_display(&app, 1);
        assert!(!app.get_display_input_armed());

        // Arm standby on monitor B, then simulate tab change -> disarmed.
        assert!(queue.trigger_standby_confirmation(&app).is_none());
        assert!(app.get_display_sleep_armed());
        queue.disarm_display_confirmations(&app);
        assert!(!app.get_display_sleep_armed());

        // Re-arm standby on B, then simulate hotplug bumping attachment_revision -> disarmed!
        assert!(queue.trigger_standby_confirmation(&app).is_none());
        assert!(app.get_display_sleep_armed());
        {
            let mut cache = queue.display_cache.lock().unwrap();
            cache.externals[1].attachment_revision = 2;
            queue.sync_confirmations_after_snapshot(&app, &cache);
        }
        assert!(!app.get_display_sleep_armed());

        // Second click within deadline fires typed Action with verified DisplayTarget.
        assert!(queue.trigger_input_confirmation(&app, 0x11).is_none());
        let act = queue.trigger_input_confirmation(&app, 0x11);
        assert!(matches!(
            act,
            Some(Action::DisplayInput { target: Some(ref t), vcp: 0x11 }) if t.connector == "DP-2" && t.revision == 2
        ));
    }

    #[test]
    fn failed_brightness_draft_retained_only_for_same_target_with_retry_and_reset() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        let mon_a = ExternalDisplaySnapshot {
            id: "DP-1".into(),
            attachment_revision: 1,
            name: "Mon A".into(),
            brightness: Some(80),
            ddc_available: true,
            ..Default::default()
        };
        let mon_b = ExternalDisplaySnapshot {
            id: "DP-2".into(),
            attachment_revision: 1,
            name: "Mon B".into(),
            brightness: Some(60),
            ddc_available: true,
            ..Default::default()
        };
        let target_a = mon_a.target();
        {
            let mut cache = queue.display_cache.lock().unwrap();
            cache.externals = vec![mon_a, mon_b];
            cache.selected_connector = Some("DP-1".into());
            app.set_selected_external_connector("DP-1".into());
        }

        let action = Action::DisplayBrightness {
            target: target_a.clone(),
            value: 35,
        };
        let err = zbus::Error::Failure("I2C read/write verification failed".into());
        let report = build_action_report(10, &action, &ActionOutcome::Done, Some(&err));
        apply_action_result_to_ui(
            &app,
            &queue,
            &action,
            10,
            &ActionOutcome::Done,
            false,
            None,
            &report,
        );
        assert_eq!(app.get_display_failed_brightness_draft(), 35);
        assert!(matches!(
            queue.retry_failed_brightness_action(&app),
            Some(Action::DisplayBrightness { ref target, value: 35 }) if target == &target_a
        ));

        // Switching to Monitor B hides the draft and disables retry for A.
        queue.select_external_display(&app, 1);
        assert_eq!(app.get_display_failed_brightness_draft(), -1);
        assert!(queue.retry_failed_brightness_action(&app).is_none());

        // Switching back to A restores failed draft until Reset or success clears it.
        queue.select_external_display(&app, 0);
        assert_eq!(app.get_display_failed_brightness_draft(), 35);
        queue.discard_failed_brightness_draft(&app);
        assert_eq!(app.get_display_failed_brightness_draft(), -1);
    }

    #[test]
    fn late_result_for_hotplugged_revision_is_ignored_and_merge_clears_state() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        let t_old = rich_target("DP-1", "card1", 1, 0x1111);
        let mon_new = ExternalDisplaySnapshot {
            id: "DP-1".into(),
            drm_device: Some("card1".into()),
            attachment_revision: 2,
            edid_vendor: "DEL".into(),
            edid_model: "U2723QE".into(),
            edid_product_code: 0x4210,
            edid_serial_binary: 0x2222,
            contrast: Some(72),
            ddc_available: true,
            ..Default::default()
        };
        {
            let mut cache = queue.display_cache.lock().unwrap();
            cache.externals = vec![mon_new.clone()];
            cache.selected_connector = Some("DP-1".into());
        }
        app.set_selected_external_connector("DP-1".into());
        app.set_display_contrast(72);

        Action::DisplayContrast {
            target: t_old,
            value: 15,
        }
        .show_confirmed_value(&app, &queue, false);
        assert_eq!(app.get_display_contrast(), 72);

        // merge_display_snapshot on fast poll must clear state when revision bumps.
        let mut cache = DisplaySelectionState {
            ddc_polled: true,
            externals: vec![mon_new],
            selected_connector: Some("DP-1".into()),
            ..Default::default()
        };
        let mut next = zervelith_core::dbus::display::DisplaySnapshot::default();
        next.external_displays.push(ExternalDisplaySnapshot {
            id: "DP-1".into(),
            drm_device: Some("card1".into()),
            attachment_revision: 3,
            edid_vendor: "DEL".into(),
            edid_model: "U2723QE".into(),
            edid_product_code: 0x4210,
            edid_serial_binary: 0x2222,
            ..Default::default()
        });
        merge_display_snapshot(&mut cache, next, false);
        assert_eq!(cache.externals[0].contrast, None);
    }

    #[test]
    fn partial_rgb_preset_single_channel_and_audio_caps_behave_honestly() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        let mon = ExternalDisplaySnapshot {
            id: "DP-1".into(),
            name: "NoCaps Monitor".into(),
            ddc_available: true,
            ddc_audio_supported: Some(false),
            rgb_gain_channels: (Some(90), Some(95), Some(100)),
            capabilities: Some(MonitorCapabilities {
                supported_vcp: vec![VCP_GAIN_R, VCP_GAIN_G, VCP_GAIN_B],
                partial_or_missing_caps: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let target_dp1 = mon.target();
        let cache = DisplaySelectionState {
            ddc_polled: true,
            externals: vec![mon],
            selected_connector: Some("DP-1".into()),
            system_audio: Some((64, false)),
            ..Default::default()
        };
        apply_display_cache_to_ui(&app, &cache, &controls::AppSettings::default(), None);

        // Unsupported features must not show fake 75 contrast or fake Standard preset.
        assert!(!app.get_display_contrast_supported());
        assert_eq!(app.get_display_contrast(), -1);
        assert_eq!(app.get_display_color_preset(), -1);
        assert!(!app.get_display_input_supported());
        assert!(!app.get_display_standby_supported());
        assert!(!app.get_display_ddc_audio());
        assert!(app.get_display_ddc_audio_known());
        assert_eq!(app.get_display_volume(), -1);
        assert!(app.get_system_audio_available());
        assert_eq!(app.get_system_volume(), 64);

        // Single-channel RGB write updates only Red while leaving Green/Blue untouched.
        Action::DisplayRgbChannel {
            target: target_dp1.clone(),
            channel: RgbChannel::Red,
            value: 82,
        }
        .show_confirmed_value(&app, &queue, true);
        assert_eq!(app.get_display_rgb_r(), 82);
        assert_eq!(app.get_display_rgb_g(), 95);
        assert_eq!(app.get_display_rgb_b(), 100);
        assert_eq!(app.get_display_color_preset_raw(), 0x0b);

        // Partial RGB preset updates only applied channels in cache and reports partial outcome.
        {
            let mut g = queue.display_cache.lock().unwrap();
            *g = cache;
        }
        let preset_action = Action::DisplayRgbPreset {
            target: target_dp1,
            rgb: (100, 90, 80),
        };
        let partial_outcome = ActionOutcome::PartiallyApplied {
            detail: "RGB preset partially applied (updated: Red 100%; failed: Green: I2C error)"
                .into(),
        };
        update_display_cache_after_action(
            &queue,
            &preset_action,
            &partial_outcome,
            None,
            true,
            Some(&[("Red", 100)]),
        );
        let report = build_action_report(42, &preset_action, &partial_outcome, None);
        assert_eq!(report.state, OutcomeState::PartiallyApplied);
        let g = queue.display_cache.lock().unwrap();
        assert_eq!(
            g.externals[0].rgb_gain_channels,
            (Some(100), Some(95), Some(100))
        );
    }
}
