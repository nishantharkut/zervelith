use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
#[cfg(test)]
use tuf_core::dbus::display::DdcAccessStatus;
use tuf_core::{
    dbus::asus_client::{
        AutomationApplyReport, FanCurveEdit, FanCurveProfile, FanLayoutSupport, GpuModeState,
        PlatformAutomationState, TuningContext,
    },
    dbus::display::{DisplayClient, ExternalDisplaySnapshot, MonitorCapabilities},
    platform::PowerProfilesClient,
    AsusDbusClient, KeyboardState, Profile,
};

use crate::{controls, AppWindow};

const MAX_QUEUED_ACTIONS: usize = 16;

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
    Profile(Profile),
    Brightness(i32),
    BuiltinBrightness(i32),
    PartiallyApplied {
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeState {
    Confirmed,
    PartiallyApplied,
    RejectedBeforeWrite,
    OutcomeUnknown,
}

impl OutcomeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::PartiallyApplied => "partial",
            Self::RejectedBeforeWrite => "rejected",
            Self::OutcomeUnknown => "unknown",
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
    DisplayInput(Option<String>),
    DisplayScaling(Option<String>),
    DisplayOrientation(Option<String>),
    DisplayVolume,
    DisplayMute,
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

struct QueuedAction {
    action: Action,
    sequence: u64,
    request_id: Option<u64>,
    deadline: Option<Instant>,
}

enum WorkItem {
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
struct DisplaySelectionState {
    topology_backend: &'static str,
    supports_refresh_switch: bool,
    supports_rotation: bool,
    externals: Vec<ExternalDisplaySnapshot>,
    selected_connector: Option<String>,
    ddc_polled: bool,
    mirrored: bool,
    ddc_audio: bool,
    volume: Option<(i32, bool)>,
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
}

#[derive(Clone, Default)]
pub struct HardwareQueue {
    inner: Arc<(Mutex<QueueState>, Condvar)>,
    auto_refresh: Arc<AtomicBool>,
    auto_refresh_epoch: Arc<AtomicU64>,
    display_cache: Arc<Mutex<DisplaySelectionState>>,
    settings: Arc<Mutex<controls::AppSettings>>,
    charge_available: Arc<AtomicBool>,
    profile_available: Arc<AtomicBool>,
    fan_baseline: Arc<Mutex<Option<(u32, Vec<FanCurveProfile>)>>>,
}

impl HardwareQueue {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_settings(settings: controls::AppSettings) -> Self {
        let auto_refresh = settings.auto_refresh;
        Self {
            auto_refresh: Arc::new(AtomicBool::new(auto_refresh)),
            settings: Arc::new(Mutex::new(settings)),
            ..Self::default()
        }
    }

    pub fn set_auto_refresh_enabled(&self, enabled: bool) {
        self.auto_refresh.store(enabled, Ordering::Relaxed);
        if let Ok(mut s) = self.settings.lock() {
            s.auto_refresh = enabled;
        }
        if enabled {
            self.auto_refresh_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn update_settings(&self, f: impl FnOnce(&mut controls::AppSettings)) {
        let auto = {
            let mut s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut s);
            s.auto_refresh
        };
        self.auto_refresh.store(auto, Ordering::Relaxed);
    }

    pub fn settings_snapshot(&self) -> controls::AppSettings {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn monitor_floor_for(&self, connector: Option<&str>) -> i32 {
        let key = {
            let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
            let idx = connector
                .and_then(|conn| cache.externals.iter().position(|d| d.id == conn))
                .unwrap_or_else(|| cache.selected_index());
            cache.externals.get(idx).map(external_settings_key)
        };
        let Some(k) = key else {
            return 0;
        };
        self.settings_snapshot()
            .ddc_min_floor
            .get(&k)
            .copied()
            .unwrap_or(0)
            .clamp(0, 80)
    }

    pub fn selected_monitor_settings_key(&self) -> Option<String> {
        let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        let ext = cache.externals.get(cache.selected_index())?;
        Some(external_settings_key(ext))
    }

    pub fn refresh_selected_floor_ui(&self, app: &AppWindow) {
        let settings = self.settings_snapshot();
        let cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        apply_display_cache_to_ui(app, &cache, &settings);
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
    pub(crate) fn set_fan_baseline_for_test(&self, profile: u32, curves: Vec<FanCurveProfile>) {
        self.set_fan_baseline(Some((profile, curves)));
    }

    fn set_fan_baseline(&self, next: Option<(u32, Vec<FanCurveProfile>)>) {
        if let Ok(mut guard) = self.fan_baseline.lock() {
            *guard = next;
        }
    }

    pub fn topology_backend(&self) -> &'static str {
        self.display_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .topology_backend
    }

    pub fn charge_available_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.charge_available)
    }

    pub fn profile_available_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.profile_available)
    }

    fn set_hardware_flags(&self, profile: bool, charge: bool) {
        self.profile_available.store(profile, Ordering::Relaxed);
        self.charge_available.store(charge, Ordering::Relaxed);
    }

    pub fn is_auto_refresh_enabled(&self) -> bool {
        self.auto_refresh.load(Ordering::Relaxed)
    }

    fn auto_refresh_epoch(&self) -> u64 {
        self.auto_refresh_epoch.load(Ordering::Relaxed)
    }

    pub fn select_external_display(&self, app: &AppWindow, idx: usize) {
        let settings = self.settings_snapshot();
        let mut cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        let Some(id) = cache.externals.get(idx).map(|ext| ext.id.clone()) else {
            return;
        };
        cache.selected_connector = Some(id);
        apply_display_cache_to_ui(app, &cache, &settings);
    }

    fn update_cached_external(
        &self,
        connector: Option<&str>,
        update: impl FnOnce(&mut ExternalDisplaySnapshot),
    ) {
        let mut cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        let idx = match connector {
            Some(conn) => cache.externals.iter().position(|ext| ext.id == conn),
            None => Some(cache.selected_index()),
        };
        if let Some(ext) = idx.and_then(|idx| cache.externals.get_mut(idx)) {
            update(ext);
        }
    }

    fn update_cached_primary(&self, update: impl FnOnce(&mut ExternalDisplaySnapshot)) {
        let mut cache = self.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ext) = cache.externals.first_mut() {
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
                    let Some(RequestState::Finished(result)) = state.requests.remove(&req_id) else {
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
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return false;
        }
        state.pending_refresh = Some(
            state
                .pending_refresh
                .map_or(RefreshKind::Full, |existing| existing.merge(RefreshKind::Full)),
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
                state
                    .requests
                    .insert(id, RequestState::Finished(Err("Hardware worker stopped".into())));
            }
        }
        cvar.notify_all();
    }

    fn close(&self) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        state.pending_refresh = None;
        state.refresh_in_flight = None;
        state.action_in_flight = false;
        let drained: Vec<_> = state.actions.drain(..).collect();
        for item in drained {
            if let Some(id) = item.request_id {
                state
                    .requests
                    .insert(id, RequestState::Finished(Err("Hardware worker stopped".into())));
            }
        }
        let started_ids: Vec<u64> = state
            .requests
            .iter()
            .filter_map(|(&id, req)| matches!(req, RequestState::Started).then_some(id))
            .collect();
        for id in started_ids {
            state
                .requests
                .insert(id, RequestState::Finished(Err("Hardware worker stopped".into())));
        }
        cvar.notify_all();
    }

    fn next_work(&self) -> WorkItem {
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

    fn finish_action(&self, request_id: Option<u64>, result: Result<ActionOutcome, String>) {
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

    fn finish_refresh(&self) {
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
    DisplayBrightness(Option<String>),
    DisplayContrast(Option<String>),
    DisplayRgb(Option<String>),
    DisplayVolume,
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
    BuiltinRefresh(i32),
    DisplayBrightness {
        connector: Option<String>,
        value: i32,
    },
    DisplayRefresh {
        connector: Option<String>,
        value: i32,
    },
    DisplayContrast {
        connector: Option<String>,
        value: i32,
    },
    DisplayColorPreset {
        connector: Option<String>,
        preset: i32,
    },
    DisplayColorPresetRaw {
        connector: Option<String>,
        vcp: u16,
    },
    DisplayRgb {
        connector: Option<String>,
        rgb: (i32, i32, i32),
    },
    DisplayInput {
        connector: Option<String>,
        vcp: u16,
    },
    DisplayScaling {
        connector: Option<String>,
        vcp: u16,
    },
    DisplayVolume(i32),
    DisplayMute(bool),
    DisplaySleep {
        connector: Option<String>,
    },
    DisplayOrientation {
        connector: Option<String>,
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
            Self::DisplayBrightness { connector, .. } => {
                Some(CoalesceKey::DisplayBrightness(connector.clone()))
            }
            Self::DisplayContrast { connector, .. } => {
                Some(CoalesceKey::DisplayContrast(connector.clone()))
            }
            Self::DisplayRgb { connector, .. } => Some(CoalesceKey::DisplayRgb(connector.clone())),
            Self::DisplayVolume(_) => Some(CoalesceKey::DisplayVolume),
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
            Self::FanPreset(profile, enabled) => client.set_responsive_fans(*profile, *enabled),
            Self::ApplyFanCurves { .. } => unreachable!("handled directly by hardware worker"),
            Self::ResetFanCurves(profile) => client.reset_fan_curves_to_defaults(*profile),
            Self::GpuMode(mode) => client.queue_gpu_mode(*mode),
            Self::CancelGpu => client.cancel_gpu_change(),
            Self::CpuTuning { enabled, context } => {
                client.set_ppt_enabled_in_context(*enabled, *context).map(|_| ())
            }
            Self::CpuLimit { watts, context } => {
                client.set_spl_limit_in_context(*watts, *context).map(|_| ())
            }
            Self::SpptLimit { watts, context } => {
                client.set_sppt_limit_in_context(*watts, *context).map(|_| ())
            }
            Self::FpptLimit { watts, context } => {
                client.set_fppt_limit_in_context(*watts, *context).map(|_| ())
            }
            Self::GpuTemperature(degrees) => client.set_nv_temp_target(*degrees),
            Self::NvBoost(watts) => client.set_nv_dynamic_boost(*watts),
            Self::BuiltinBrightness(_)
            | Self::BuiltinRefresh(_)
            | Self::DisplayBrightness { .. }
            | Self::DisplayRefresh { .. }
            | Self::DisplayContrast { .. }
            | Self::DisplayColorPreset { .. }
            | Self::DisplayColorPresetRaw { .. }
            | Self::DisplayRgb { .. }
            | Self::DisplayInput { .. }
            | Self::DisplayScaling { .. }
            | Self::DisplayVolume(_)
            | Self::DisplayMute(_)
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

    fn target(&self) -> ActionTarget {
        match self {
            Self::Refresh | Self::CycleProfile | Self::Profile(_) => ActionTarget::Global,
            Self::FanPreset(p, _)
            | Self::ApplyFanCurves { profile: p, .. }
            | Self::ResetFanCurves(p) => ActionTarget::Profile(*p),
            Self::StepLaptopBrightness(_)
            | Self::BuiltinBrightness(_)
            | Self::BuiltinRefresh(_)
            | Self::PanelOverdrive(_) => ActionTarget::BuiltinDisplay,
            Self::LinkedBrightness(_) => ActionTarget::LinkedDisplays,
            Self::StepMonitorBrightness(_) => ActionTarget::ExternalMonitor("primary".into()),
            Self::DisplayBrightness { connector, .. }
            | Self::DisplayRefresh { connector, .. }
            | Self::DisplayContrast { connector, .. }
            | Self::DisplayColorPreset { connector, .. }
            | Self::DisplayColorPresetRaw { connector, .. }
            | Self::DisplayRgb { connector, .. }
            | Self::DisplayInput { connector, .. }
            | Self::DisplayScaling { connector, .. }
            | Self::DisplaySleep { connector }
            | Self::DisplayOrientation { connector, .. } => ActionTarget::ExternalMonitor(
                connector.clone().unwrap_or_else(|| "primary".into()),
            ),
            Self::DisplayVolume(_) | Self::DisplayMute(_) => ActionTarget::Global,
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
            Self::DisplayBrightness { connector, .. } => {
                Some(PropKey::DisplayBrightness(connector.clone()))
            }
            Self::StepMonitorBrightness(_) => Some(PropKey::DisplayBrightness(None)),
            Self::DisplayRefresh { connector, .. } => Some(PropKey::DisplayRefresh(connector.clone())),
            Self::DisplayContrast { connector, .. } => Some(PropKey::DisplayContrast(connector.clone())),
            Self::DisplayColorPreset { connector, .. }
            | Self::DisplayColorPresetRaw { connector, .. } => {
                Some(PropKey::DisplayColorPreset(connector.clone()))
            }
            Self::DisplayRgb { connector, .. } => Some(PropKey::DisplayRgb(connector.clone())),
            Self::DisplayInput { connector, .. } => Some(PropKey::DisplayInput(connector.clone())),
            Self::DisplayScaling { connector, .. } => Some(PropKey::DisplayScaling(connector.clone())),
            Self::DisplayOrientation { connector, .. } => {
                Some(PropKey::DisplayOrientation(connector.clone()))
            }
            Self::DisplayVolume(_) => Some(PropKey::DisplayVolume),
            Self::DisplayMute(_) => Some(PropKey::DisplayMute),
            Self::Profile(_) | Self::CycleProfile => Some(PropKey::Profile),
            Self::ChargeLimit(_) => Some(PropKey::ChargeLimit),
            Self::ApplyFanCurves { profile, .. } => Some(PropKey::FanCurves(*profile)),
            _ => None,
        }
    }

    fn target_connector(&self) -> Option<&str> {
        match self {
            Self::DisplayBrightness { connector, .. }
            | Self::DisplayRefresh { connector, .. }
            | Self::DisplayContrast { connector, .. }
            | Self::DisplayColorPreset { connector, .. }
            | Self::DisplayColorPresetRaw { connector, .. }
            | Self::DisplayRgb { connector, .. }
            | Self::DisplayInput { connector, .. }
            | Self::DisplayScaling { connector, .. }
            | Self::DisplaySleep { connector }
            | Self::DisplayOrientation { connector, .. } => connector.as_deref(),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Snapshot {
    profile: Option<Profile>,
    choices: Vec<u32>,
    asus_present: bool,
    power_profiles_only: bool,
    automation: Option<PlatformAutomationState>,
    gpu_state: Option<GpuModeState>,
    ppt_enabled: Option<bool>,
    cpu_spec: Option<(i32, i32, i32)>,
    sppt_spec: Option<(i32, i32, i32)>,
    fppt_spec: Option<(i32, i32, i32)>,
    gpu_spec: Option<(i32, i32, i32)>,
    nv_boost_spec: Option<(i32, i32, i32)>,
    builtin_available: bool,
    builtin_name: Option<String>,
    builtin_brightness: Option<i32>,
    builtin_refresh: Option<(i32, i32, i32)>,
    custom_fans: Option<bool>,
    fan_curves: Option<Vec<FanCurveProfile>>,
    fan_support: Option<FanLayoutSupport>,
    spl: Option<i32>,
    sppt: Option<i32>,
    fppt: Option<i32>,
    nv_target: Option<i32>,
    nv_boost: Option<i32>,
    limit: Option<u8>,
    overdrive: Option<bool>,
    keyboard: Option<KeyboardState>,
}

impl Snapshot {
    fn read(client: &AsusDbusClient) -> Self {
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
            builtin_refresh: None,
            custom_fans: client.active_custom_fans().ok(),
            fan_curves,
            fan_support,
            spl: client.get_spl_limit().ok().filter(|value| *value >= 0),
            sppt: client.get_sppt_limit().ok().filter(|value| *value >= 0),
            fppt: client.get_fppt_limit().ok().filter(|value| *value >= 0),
            nv_target: client.get_nv_temp_target().ok().filter(|value| *value >= 0),
            nv_boost: client.get_nv_dynamic_boost().ok().filter(|value| *value >= 0),
            limit: client.get_charge_limit().ok(),
            overdrive: client.get_panel_overdrive().ok(),
            keyboard: client.keyboard_state().ok(),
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

    fn display(
        self,
        app: &AppWindow,
        cache: &DisplaySelectionState,
        settings: &controls::AppSettings,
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
            Some(FanLayoutSupport::ReadOnly { reason }) => reason.as_str(),
            _ => "",
        };

        if let (true, Some((cpu_curve, gpu_curve))) =
            (supported_2fan, select_cpu_gpu_curves(self.fan_curves.as_deref()))
        {
            app.set_fan_curves_available(true);
            app.set_fan_reset_available(reset_supported);
            app.set_fan_read_only_reason("".into());
            apply_fan_pair_to_ui(app, cpu_curve, gpu_curve);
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
        let (b_cur, b_low, b_high) = self.builtin_refresh.unwrap_or((-1, -1, -1));
        app.set_builtin_refresh_current(b_cur);
        app.set_builtin_refresh_low(b_low);
        app.set_builtin_refresh_high(b_high);
        app.set_linked_brightness(settings.linked_brightness);

        apply_display_cache_to_ui(app, cache, settings);

        app.set_fans(
            match self.custom_fans {
                Some(true) => "Custom curves configured in asusd",
                Some(false) => "No custom curves enabled in asusd",
                None => "Curve status unavailable",
            }
            .into(),
        );
        app.set_spl(value_with_unit(self.spl, " W"));
        app.set_nv_target(value_with_unit(self.nv_target, "°C"));
        app.set_charge_available(self.limit.is_some());
        app.set_one_shot_charge_available(self.limit.is_some());
        app.set_charge_limit(self.limit.map_or(-1, i32::from));
        app.set_overdrive_available(self.overdrive.is_some());
        app.set_overdrive(self.overdrive.unwrap_or_default());

        let (brightness, levels, mode, mut options, color) =
            self.keyboard
                .map_or((-1, 0, None, Vec::new(), None), |keyboard| {
                    (
                        i32::try_from(keyboard.brightness).unwrap_or(-1),
                        choice_mask(&keyboard.brightness_levels, &[0, 1, 2, 3]),
                        Some(keyboard.mode),
                        keyboard.modes,
                        keyboard.static_color,
                    )
                });
        options.sort_unstable();
        options.dedup();
        let ids: Vec<i32> = options
            .iter()
            .filter_map(|&id| i32::try_from(id).ok())
            .collect();
        app.set_aura_available(levels != 0 || !options.is_empty());
        app.set_brightness(brightness);
        app.set_brightness_choices(levels);
        app.set_current_effect(
            mode.map_or_else(|| "Unavailable".into(), |id| controls::aura_name(id).into()),
        );
        app.set_static_color_available(options.contains(&0));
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
                || self.overdrive.is_some()
                || levels != 0
                || !options.is_empty(),
        );
    }
}

fn select_cpu_gpu_curves(
    curves: Option<&[FanCurveProfile]>,
) -> Option<(&FanCurveProfile, &FanCurveProfile)> {
    let curves = curves?;
    if curves.len() != 2 {
        return None;
    }
    let cpu = curves.iter().find(|curve| curve.fan_name == "CPU")?;
    let gpu = curves.iter().find(|curve| curve.fan_name == "GPU")?;
    Some((cpu, gpu))
}

fn external_settings_key(ext: &ExternalDisplaySnapshot) -> String {
    controls::monitor_settings_key(&ext.edid_vendor, &ext.edid_model, &ext.edid_serial, &ext.id)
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
    if !cache.ddc_polled {
        return String::new();
    }
    for ext in &cache.externals {
        if !ext.ddc_available {
            if let Some(status) = &ext.ddc_status {
                if let Some(hint) = status.remediation_hint() {
                    return format!("{}: {hint}", ext.name);
                }
            }
        }
    }
    String::new()
}

fn format_status_summary(cache: &DisplaySelectionState) -> String {
    let backend = friendly_backend_name(cache.topology_backend);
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
) {
    app.set_topology_backend_label(friendly_backend_name(cache.topology_backend).into());
    app.set_refresh_switch_supported(cache.supports_refresh_switch);
    app.set_rotation_supported(cache.supports_rotation);
    app.set_ddc_permission_hint(format_ddc_permission_hint(cache).into());
    app.set_status_summary_label(format_status_summary(cache).into());
    app.set_display_mirrored(cache.mirrored);
    app.set_external_display_count(cache.externals.len() as i32);
    let names = formatted_external_names(&cache.externals);
    update_str_model_if_changed(app.get_external_display_names(), &names, |m| {
        app.set_external_display_names(m)
    });

    if cache.externals.is_empty() {
        app.set_display_is_external(false);
        app.set_display_name("External Monitor".into());
        app.set_selected_external_index(0);
        app.set_selected_external_connector("".into());
        app.set_ddc_min_floor(0);
        app.set_refresh_current(-1);
        app.set_refresh_low(-1);
        app.set_refresh_mid(-1);
        app.set_refresh_high(-1);
        if cache.ddc_polled {
            app.set_display_ddc_available(false);
            app.set_display_ddc_audio(false);
            app.set_display_brightness(-1);
            app.set_display_color_preset_raw(-1);
            app.set_display_input_current(-1);
            app.set_display_scaling_current(-1);
            let (vol, muted) = cache.volume.unwrap_or((100, false));
            app.set_display_volume(vol);
            app.set_display_muted(muted);
        }
        apply_capabilities_to_ui(app, None);
        return;
    }

    let idx = cache.selected_index();
    let ext = &cache.externals[idx];
    let floor = settings
        .ddc_min_floor
        .get(&external_settings_key(ext))
        .copied()
        .unwrap_or(0)
        .clamp(0, 80);
    app.set_ddc_min_floor(floor);
    app.set_display_is_external(true);
    app.set_display_name(ext.name.clone().into());
    app.set_selected_external_index(idx as i32);
    app.set_selected_external_connector(ext.id.clone().into());
    let (current, low, high) = ext.refresh.unwrap_or((-1, -1, -1));
    app.set_refresh_current(current);
    app.set_refresh_low(low);
    app.set_refresh_mid(ext.refresh_mid.unwrap_or(-1));
    app.set_refresh_high(high);
    apply_capabilities_to_ui(app, ext.capabilities.as_ref());
    if cache.ddc_polled {
        app.set_display_ddc_available(ext.ddc_available);
        app.set_display_ddc_audio(cache.ddc_audio);
        app.set_display_brightness(
            ext.brightness
                .map_or(-1, |raw| controls::ddc_to_ui_brightness(raw, floor)),
        );
        app.set_display_contrast(ext.contrast.unwrap_or(75));
        app.set_display_color_preset_raw(ext.color_preset.map_or(-1, i32::from));
        app.set_display_color_preset(ext.color_preset.map_or(0, vcp_preset_to_ui));
        let (r, g, b) = ext.rgb_gain.unwrap_or((100, 100, 100));
        app.set_display_rgb_r(r);
        app.set_display_rgb_g(g);
        app.set_display_rgb_b(b);
        app.set_display_input_current(ext.input_source.map_or(-1, i32::from));
        app.set_display_scaling_current(ext.scaling_mode.map_or(-1, i32::from));
        let (vol, muted) = cache.volume.unwrap_or((100, false));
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

fn apply_capabilities_to_ui(app: &AppWindow, caps: Option<&MonitorCapabilities>) {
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

fn apply_gpu_state_to_ui(app: &AppWindow, state: Option<&GpuModeState>) {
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
    if state.restart_required {
        app.set_graphics("Change queued by asusd for shutdown".into());
    } else {
        app.set_graphics(
            match state.active_mode {
                0 => "Integrated GPU only",
                1 => "Hybrid",
                _ => "Dedicated GPU",
            }
            .into(),
        );
    }
}

fn apply_fan_pair_to_ui(app: &AppWindow, cpu_curve: &FanCurveProfile, gpu_curve: &FanCurveProfile) {
    let cpu_t: Vec<i32> = cpu_curve.temp.iter().map(|&t| i32::from(t)).collect();
    let cpu_p: Vec<i32> = cpu_curve
        .pwm
        .iter()
        .map(|&p| controls::pwm_to_percent(p))
        .collect();
    let gpu_t: Vec<i32> = gpu_curve.temp.iter().map(|&t| i32::from(t)).collect();
    let gpu_p: Vec<i32> = gpu_curve
        .pwm
        .iter()
        .map(|&p| controls::pwm_to_percent(p))
        .collect();
    update_int_model_if_changed(app.get_cpu_curve_temps(), &cpu_t, |m| {
        app.set_cpu_curve_temps(m)
    });
    update_int_model_if_changed(app.get_cpu_curve_pwms(), &cpu_p, |m| {
        app.set_cpu_curve_pwms(m)
    });
    update_int_model_if_changed(app.get_gpu_curve_temps(), &gpu_t, |m| {
        app.set_gpu_curve_temps(m)
    });
    update_int_model_if_changed(app.get_gpu_curve_pwms(), &gpu_p, |m| {
        app.set_gpu_curve_pwms(m)
    });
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

fn ui_preset_to_vcp(preset: i32) -> u16 {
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
            Self::ApplyFanCurves { .. } => Some("Custom fan curves"),
            Self::ResetFanCurves(_) => Some("Default fan curves"),
            Self::GpuMode(_) => Some("GPU mode"),
            Self::CancelGpu => Some("GPU change cancellation"),
            Self::CpuTuning { enabled: _, .. } => Some("CPU tuning"),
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
            Self::DisplayRgb { .. } => Some("Display RGB balance"),
            Self::DisplayInput { .. } => Some("Display input source"),
            Self::DisplayScaling { .. } => Some("Display scaling mode"),
            Self::DisplayVolume(_) => Some("Monitor volume"),
            Self::DisplayMute(_) => Some("Monitor audio mute"),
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

pub fn run(queue: HardwareQueue, ui: Weak<AppWindow>) {
    let mut client = None;
    let mut ppd: Option<PowerProfilesClient> = None;
    let mut display: Option<DisplayClient> = None;
    let mut last_auto_refresh: Option<(u64, bool)> = None;
    loop {
        let result = match queue.next_work() {
            WorkItem::Shutdown => break,
            WorkItem::Action(QueuedAction {
                action,
                sequence,
                request_id,
                ..
            }) => {
                let label = action.label().unwrap_or("Hardware change");
                let mut outcome = ActionOutcome::Done;
                let mut linked_result: Option<(Option<i32>, Vec<(String, i32)>, Vec<String>)> = None;
                let mut automation_readback: Option<PlatformAutomationState> = None;
                let mut fan_readback: Option<Vec<FanCurveProfile>> = None;
                let mut gpu_refresh: Option<GpuModeState> = None;
                let result = match &action {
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
                    Action::ApplyFanCurves {
                        profile,
                        baseline,
                        edits,
                        enable,
                    } => connect(&mut client).and_then(|c| {
                        let res = c.apply_fan_curve_edits(*profile, baseline, edits, *enable)?;
                        queue.set_fan_baseline(Some((*profile, res.curves.clone())));
                        fan_readback = Some(res.curves);
                        Ok(())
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
                            match d.step_external_brightness(*delta) {
                                Ok(pct) => {
                                    outcome = ActionOutcome::Brightness(pct);
                                    Ok(())
                                }
                                Err(e) => Err(e),
                            }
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
                            Ok(updated) => {
                                if !updated.2.is_empty() {
                                    outcome = ActionOutcome::PartiallyApplied {
                                        detail: format!(
                                            "Linked brightness partially applied ({})",
                                            updated.2.join("; ")
                                        ),
                                    };
                                }
                                linked_result = Some(updated);
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Action::BuiltinBrightness(value) => display_client(&mut display)
                        .and_then(|display| display.set_builtin_brightness(*value)),
                    Action::BuiltinRefresh(value) => display_client(&mut display)
                        .and_then(|display| display.set_refresh_rate_target(true, *value)),
                    Action::DisplayBrightness { connector, value } => {
                        let floor = queue.monitor_floor_for(connector.as_deref());
                        let hw_val = controls::ui_brightness_to_ddc(*value, floor);
                        display_client(&mut display).and_then(|display| {
                            display.set_external_brightness_for(connector.as_deref(), hw_val)
                        })
                    }
                    Action::DisplayRefresh { connector, value } => display_client(&mut display)
                        .and_then(|display| {
                            display.set_external_refresh_rate_for(connector.as_deref(), *value)
                        }),
                    Action::DisplayContrast { connector, value } => {
                        display_client(&mut display).and_then(|display| {
                            display.set_contrast_for(connector.as_deref(), *value)
                        })
                    }
                    Action::DisplayColorPreset { connector, preset } => {
                        display_client(&mut display).and_then(|display| {
                            if connector.is_none() {
                                display.set_color_preset(*preset)
                            } else {
                                display.set_color_preset_raw_for(
                                    connector.as_deref(),
                                    ui_preset_to_vcp(*preset),
                                )
                            }
                        })
                    }
                    Action::DisplayColorPresetRaw { connector, vcp } => {
                        display_client(&mut display).and_then(|display| {
                            display.set_color_preset_raw_for(connector.as_deref(), *vcp)
                        })
                    }
                    Action::DisplayRgb {
                        connector,
                        rgb: (r, g, b),
                    } => display_client(&mut display).and_then(|display| {
                        display.set_rgb_gain_for(connector.as_deref(), *r, *g, *b)
                    }),
                    Action::DisplayInput { connector, vcp } => display_client(&mut display)
                        .and_then(|display| display.set_input_source(connector.as_deref(), *vcp)),
                    Action::DisplayScaling { connector, vcp } => display_client(&mut display)
                        .and_then(|display| display.set_scaling_mode(connector.as_deref(), *vcp)),
                    Action::DisplayVolume(value) => {
                        display_client(&mut display).and_then(|display| display.set_volume(*value))
                    }
                    Action::DisplayMute(value) => {
                        display_client(&mut display).and_then(|display| display.set_mute(*value))
                    }
                    Action::DisplaySleep { connector } => display_client(&mut display)
                        .and_then(|display| display.sleep_display_for(connector.as_deref())),
                    Action::DisplayOrientation { connector, value } => {
                        display_client(&mut display).and_then(|display| {
                            display.set_orientation_for(connector.as_deref(), *value)
                        })
                    }
                    _ => connect(&mut client).and_then(|client| action.apply(client)),
                };
                if result.is_ok() {
                    if let Some((_, ref updated_externals, _)) = linked_result {
                        for (conn, hw_val) in updated_externals {
                            queue.update_cached_external(Some(conn.as_str()), |ext| {
                                ext.brightness = Some(*hw_val);
                            });
                        }
                    } else {
                        update_display_cache_after_action(&queue, &action, &outcome);
                    }
                }
                let report = build_action_report(
                    sequence,
                    &action,
                    &outcome,
                    result.as_ref().err(),
                    matches!(queue.topology_backend(), "GNOME Mutter" | "mutter"),
                );
                let reply_payload = match &result {
                    Ok(()) => Ok(outcome.clone()),
                    Err(error) => Err(format!("{label} could not be confirmed. {error}")),
                };
                queue.finish_action(request_id, reply_payload);
                let queue_for_ui = queue.clone();
                ui.upgrade_in_event_loop(move |app| {
                    let succeeded = result.is_ok();
                    apply_action_result_to_ui(
                        &app,
                        &queue_for_ui,
                        &action,
                        sequence,
                        &outcome,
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
                        app.set_custom_fans(curves.iter().all(|c| c.enabled));
                        if let Some((cpu_curve, gpu_curve)) = select_cpu_gpu_curves(Some(curves)) {
                            apply_fan_pair_to_ui(&app, cpu_curve, gpu_curve);
                        }
                    }
                    if let Some(ref gpu_state) = gpu_refresh {
                        apply_gpu_state_to_ui(&app, Some(gpu_state));
                    }
                    if !queue_for_ui.has_pending_actions() {
                        app.set_busy(false);
                    }
                    if !succeeded {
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
                            | Action::DisplayOrientation { .. } => {
                                if app.window().is_visible() {
                                    app.invoke_refresh_requested();
                                }
                            }
                            _ => {}
                        }
                    }
                })
            }
            WorkItem::Refresh(kind) => {
                let refresh_seq = queue.current_sequence();
                let force_ddc = matches!(kind, RefreshKind::Full);
                let disp_result =
                    display_client(&mut display).and_then(|d| d.snapshot(force_ddc));
                let mut snapshot = Snapshot::read_with_fallback(&mut client, &mut ppd);
                if let (Some(profile), Some(curves)) =
                    (snapshot.profile, snapshot.fan_curves.as_ref())
                {
                    queue.set_fan_baseline(Some((profile as u32, curves.clone())));
                } else if snapshot.profile.is_some() {
                    queue.set_fan_baseline(None);
                }
                let mut auto_refresh_notice = None;
                if let Ok(mut disp) = disp_result {
                    snapshot.builtin_available = disp.builtin_available;
                    snapshot.builtin_name = disp.builtin_name.take();
                    snapshot.builtin_brightness = disp.builtin_brightness;
                    snapshot.builtin_refresh = disp.builtin_refresh;

                    if !queue.is_auto_refresh_enabled() {
                        last_auto_refresh = None;
                    } else if let Some(target) = auto_refresh_target(
                        true,
                        disp.builtin_available,
                        disp.mirrored,
                        disp.builtin_refresh,
                        crate::telemetry::is_ac_online(),
                    ) {
                        let epoch = queue.auto_refresh_epoch();
                        let ac_online = crate::telemetry::is_ac_online();
                        if let Some(ac) = ac_online {
                            if last_auto_refresh != Some((epoch, ac)) {
                                last_auto_refresh = Some((epoch, ac));
                                let (cur, _, _) = disp.builtin_refresh.unwrap_or((-1, -1, -1));
                                if cur != target {
                                    match display_client(&mut display)
                                        .and_then(|d| d.set_refresh_rate_target(true, target))
                                    {
                                        Ok(()) => {
                                            auto_refresh_notice = Some(Ok(format!(
                                                "Auto refresh switched to {target} Hz ({})",
                                                if ac { "AC" } else { "Battery" }
                                            )));
                                        }
                                        Err(err) => {
                                            auto_refresh_notice = Some(Err(format!(
                                                "Auto refresh to {target} Hz failed: {err}"
                                            )));
                                        }
                                    }
                                }
                            }
                        }
                    }

                    let mut cache = queue
                        .display_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    merge_display_snapshot(&mut cache, disp, force_ddc);
                }
                if snapshot.profile.is_none() {
                    ppd = None;
                }
                if !snapshot.power_profiles_only
                    && snapshot.profile.is_none()
                    && snapshot.limit.is_none()
                    && snapshot.overdrive.is_none()
                    && snapshot.keyboard.is_none()
                {
                    client = None;
                }
                queue.set_hardware_flags(
                    snapshot.profile.is_some() || !snapshot.choices.is_empty(),
                    snapshot.limit.is_some(),
                );
                queue.finish_refresh();
                let queue_for_ui = queue.clone();
                ui.upgrade_in_event_loop(move |app| {
                    {
                        let settings = queue_for_ui.settings_snapshot();
                        let cache = queue_for_ui
                            .display_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let selected = cache.selected_connector.clone();
                        let preserve_builtin_bri = !queue_for_ui
                            .can_apply_prop_at(&PropKey::BuiltinBrightness, refresh_seq);
                        let preserve_ext_bri = !queue_for_ui
                            .can_apply_prop_at(&PropKey::DisplayBrightness(selected), refresh_seq);
                        let prev_builtin_bri = app.get_builtin_brightness();
                        let prev_ext_bri = app.get_display_brightness();
                        snapshot.display(&app, &cache, &settings);
                        if preserve_builtin_bri && prev_builtin_bri >= 0 {
                            app.set_builtin_brightness(prev_builtin_bri);
                        }
                        if preserve_ext_bri && prev_ext_bri >= 0 {
                            app.set_display_brightness(prev_ext_bri);
                        }
                    }
                    if let Some(notice) = auto_refresh_notice {
                        match notice {
                            Ok(msg) if !app.get_status_error() => {
                                app.set_action_outcome_state("confirmed".into());
                                app.set_action_outcome_target("builtin".into());
                                app.set_status(msg.into());
                            }
                            Ok(_) => {}
                            Err(msg) => {
                                app.set_status_error(true);
                                app.set_action_outcome_state("unknown".into());
                                app.set_action_outcome_target("builtin".into());
                                app.set_status(msg.into());
                            }
                        }
                    }
                    if force_ddc && !queue_for_ui.has_full_refresh_active_or_pending() {
                        app.set_refreshing(false);
                    }
                })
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
) -> zbus::Result<(Option<i32>, Vec<(String, i32)>, Vec<String>)> {
    let settings = queue.settings_snapshot();
    let externals: Vec<(String, String, bool)> = {
        let cache = queue.display_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .externals
            .iter()
            .map(|ext| (ext.id.clone(), external_settings_key(ext), ext.ddc_available))
            .collect()
    };
    let client = display_client(display)?;
    let builtin_pct = value.clamp(5, 100);
    let mut builtin_ok = None;
    let mut last_err = None;
    let mut failures = Vec::new();
    match client.set_builtin_brightness(builtin_pct) {
        Ok(()) => builtin_ok = Some(builtin_pct),
        Err(err) => {
            failures.push(format!("laptop: {err}"));
            last_err = Some(err);
        }
    }

    let mut updated_externals = Vec::new();
    for (conn, key, ddc_available) in externals {
        if !ddc_available {
            continue;
        }
        let floor = settings
            .ddc_min_floor
            .get(&key)
            .copied()
            .unwrap_or(0)
            .clamp(0, 80);
        let hw_val = controls::ui_brightness_to_ddc(value, floor);
        match client.set_external_brightness_for(Some(&conn), hw_val) {
            Ok(()) => updated_externals.push((conn, hw_val)),
            Err(err) => {
                failures.push(format!("{conn}: {err}"));
                last_err = Some(err);
            }
        }
    }

    if builtin_ok.is_none() && updated_externals.is_empty() {
        return Err(last_err.unwrap_or_else(|| {
            zbus::Error::Failure("No controllable display available for linked brightness".into())
        }));
    }
    Ok((builtin_ok, updated_externals, failures))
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
        || lower.contains("not supported")
        || lower.contains("no matching")
        || lower.contains("ambiguous")
        || lower.contains("cancel or apply")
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
    is_mutter: bool,
) -> ActionResultReport {
    let label = action.label().unwrap_or("Hardware change");
    let target = action.target();
    if let Some(err) = error {
        let state = classify_error_outcome(err);
        let prefix = match state {
            OutcomeState::RejectedBeforeWrite => "rejected before write",
            OutcomeState::OutcomeUnknown => "outcome unknown",
            OutcomeState::PartiallyApplied => "partially applied",
            OutcomeState::Confirmed => "confirmed",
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

    let message = if matches!(action, Action::GpuMode(_)) {
        "GPU change queued. Restart required.".into()
    } else if matches!(
        action,
        Action::DisplayRefresh { .. } | Action::BuiltinRefresh(_)
    ) {
        if is_mutter {
            "Confirm the refresh rate in GNOME's dialog.".into()
        } else {
            "Refresh rate applied.".into()
        }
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

fn apply_action_result_to_ui(
    app: &AppWindow,
    queue: &HardwareQueue,
    action: &Action,
    sequence: u64,
    outcome: &ActionOutcome,
    linked_builtin: Option<i32>,
    report: &ActionResultReport,
) {
    let allow_ui_value_update = queue.is_latest_for_ui(action, sequence);
    match report.state {
        OutcomeState::Confirmed | OutcomeState::PartiallyApplied => {
            if allow_ui_value_update {
                action.show_confirmed_value(app);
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
                    apply_display_cache_to_ui(app, &cache, &settings);
                }
                match outcome {
                    ActionOutcome::Profile(profile) => {
                        app.set_profile(profile.as_str().into());
                        app.set_profile_id(*profile as i32);
                    }
                    ActionOutcome::Brightness(pct) => {
                        if app.get_selected_external_index() <= 0 {
                            let floor = queue.monitor_floor_for(None);
                            app.set_display_brightness(controls::ddc_to_ui_brightness(*pct, floor));
                        }
                    }
                    ActionOutcome::BuiltinBrightness(pct) => {
                        app.set_builtin_brightness(*pct);
                    }
                    ActionOutcome::Done | ActionOutcome::PartiallyApplied { .. } => {}
                }
            }
            app.set_status_error(matches!(report.state, OutcomeState::PartiallyApplied));
        }
        OutcomeState::RejectedBeforeWrite | OutcomeState::OutcomeUnknown => {
            app.set_status_error(true);
        }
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

fn merge_display_snapshot(
    cache: &mut DisplaySelectionState,
    disp: tuf_core::dbus::display::DisplaySnapshot,
    force_ddc: bool,
) {
    cache.topology_backend = disp.topology_backend;
    cache.supports_refresh_switch = disp.supports_refresh_switch;
    cache.supports_rotation = disp.supports_rotation;
    cache.mirrored = disp.mirrored;
    if force_ddc {
        cache.ddc_polled = true;
        cache.ddc_audio = disp.ddc_audio_supported;
        cache.volume = disp.volume;
        cache.externals = disp.external_displays;
    } else {
        let mut next = disp.external_displays;
        for ext in &mut next {
            if let Some(prev) = cache.externals.iter().find(|p| {
                p.id == ext.id
                    && p.edid_vendor == ext.edid_vendor
                    && p.edid_model == ext.edid_model
                    && p.edid_serial == ext.edid_serial
            }) {
                ext.bus = prev.bus;
                ext.ddc_available = prev.ddc_available;
                ext.ddc_status = prev.ddc_status.clone();
                ext.brightness = prev.brightness;
                ext.contrast = prev.contrast;
                ext.color_preset = prev.color_preset;
                ext.rgb_gain = prev.rgb_gain;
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
}

fn update_display_cache_after_action(
    queue: &HardwareQueue,
    action: &Action,
    outcome: &ActionOutcome,
) {
    let connector = action.target_connector();
    match action {
        Action::StepMonitorBrightness(_) => {
            if let ActionOutcome::Brightness(pct) = outcome {
                queue.update_cached_primary(|ext| ext.brightness = Some(*pct));
            }
        }
        Action::DisplayBrightness { value, .. } => {
            let hw_val = controls::ui_brightness_to_ddc(*value, queue.monitor_floor_for(connector));
            queue.update_cached_external(connector, |ext| ext.brightness = Some(hw_val));
        }
        Action::DisplayContrast { value, .. } => {
            queue.update_cached_external(connector, |ext| ext.contrast = Some(*value));
        }
        Action::DisplayColorPreset { preset, .. } => {
            queue.update_cached_external(connector, |ext| {
                ext.color_preset = Some(ui_preset_to_vcp(*preset))
            });
        }
        Action::DisplayColorPresetRaw { vcp, .. } => {
            queue.update_cached_external(connector, |ext| ext.color_preset = Some(*vcp));
        }
        Action::DisplayRgb { rgb, .. } => {
            queue.update_cached_external(connector, |ext| {
                ext.color_preset = Some(0x0b);
                ext.rgb_gain = Some(*rgb);
            });
        }
        Action::DisplayInput { vcp, .. } => {
            queue.update_cached_external(connector, |ext| ext.input_source = Some(*vcp));
        }
        Action::DisplayScaling { vcp, .. } => {
            queue.update_cached_external(connector, |ext| ext.scaling_mode = Some(*vcp));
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

fn connect(client: &mut Option<AsusDbusClient>) -> zbus::Result<&AsusDbusClient> {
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
    fn show_confirmed_value(&self, app: &AppWindow) {
        if let Some(connector) = self.target_connector() {
            if app.get_selected_external_connector().as_str() != connector {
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
                app.set_current_effect(controls::aura_name(*mode).into());
                app.set_active_color("".into());
            }
            Self::AuraColor((r, g, b)) => {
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
            Self::DisplayRgb { rgb: (r, g, b), .. } => {
                app.set_display_color_preset(4);
                app.set_display_color_preset_raw(0x0b);
                app.set_display_rgb_r(*r);
                app.set_display_rgb_g(*g);
                app.set_display_rgb_b(*b);
            }
            Self::DisplayInput { vcp, .. } => app.set_display_input_current(i32::from(*vcp)),
            Self::DisplayScaling { vcp, .. } => app.set_display_scaling_current(i32::from(*vcp)),
            Self::DisplayVolume(value) => app.set_display_volume(*value),
            Self::DisplayMute(value) => app.set_display_muted(*value),
            Self::Refresh
            | Self::CycleProfile
            | Self::StepMonitorBrightness(_)
            | Self::StepLaptopBrightness(_)
            | Self::LinkedBrightness(_)
            | Self::OneShotCharge
            | Self::Profile(_)
            | Self::FanPreset(_, _)
            | Self::GpuTemperature(_)
            | Self::BuiltinRefresh(_)
            | Self::DisplayRefresh { .. }
            | Self::DisplaySleep { .. }
            | Self::DisplayOrientation { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            Some(RequestState::Finished(Err("Hardware worker stopped".into())))
        );
        assert!(matches!(queue.next_work(), WorkItem::Shutdown));

        let queue = HardwareQueue::new();
        let req_id = queue
            .push_tracked_action(Action::CycleProfile, Some(Instant::now()))
            .unwrap();
        queue.request_full_refresh();
        assert!(matches!(queue.next_work(), WorkItem::Refresh(RefreshKind::Full)));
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
        assert!(matches!(queue.next_work(), WorkItem::Refresh(RefreshKind::Full)));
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
        let mut full = tuf_core::dbus::display::DisplaySnapshot::default();
        full.external_displays.push(ext.clone());
        merge_display_snapshot(&mut cache, full, true);
        assert_eq!(cache.externals[0].brightness, Some(80));
        assert_eq!(cache.externals[0].input_source, Some(0x11));

        // Fast Poll with same monitor EDID preserves DDC fields.
        let mut poll = tuf_core::dbus::display::DisplaySnapshot::default();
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
        let mut swapped = tuf_core::dbus::display::DisplaySnapshot::default();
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
        {
            let mut cache = queue.display_cache.lock().unwrap();
            cache.externals = vec![mon1, mon2];
            cache.selected_connector = Some("DP-2".into());
        }

        update_display_cache_after_action(
            &queue,
            &Action::StepMonitorBrightness(10),
            &ActionOutcome::Brightness(50),
        );

        let cache = queue.display_cache.lock().unwrap();
        assert_eq!(cache.externals[0].brightness, Some(50));
        assert_eq!(cache.externals[1].brightness, Some(75));
    }

    #[test]
    fn monitor_result_does_not_overwrite_another_selected_monitor() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        app.set_selected_external_connector("DP-2".into());
        app.set_display_brightness(75);
        Action::DisplayBrightness {
            connector: Some("DP-1".into()),
            value: 20,
        }.show_confirmed_value(&app);
        assert_eq!(app.get_display_brightness(), 75);
        Action::DisplayBrightness {
            connector: Some("DP-2".into()),
            value: 60,
        }.show_confirmed_value(&app);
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
        let (cpu, gpu) = select_cpu_gpu_curves(Some(&valid)).unwrap();
        assert_eq!(cpu.fan_name, "CPU");
        assert_eq!(gpu.fan_name, "GPU");
        let unknown = [curve("CPU"), curve("AUX")];
        assert!(select_cpu_gpu_curves(Some(&unknown)).is_none());
        let third = [curve("CPU"), curve("GPU"), curve("MID")];
        assert!(select_cpu_gpu_curves(Some(&third)).is_none());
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
        queue.update_cached_external(Some("DP-1"), |ext| ext.brightness = Some(20));
        let cache = queue.display_cache.lock().unwrap();
        assert_eq!(cache.externals[0].brightness, Some(75));
    }

    #[test]
    fn slider_coalescing_does_not_cross_barriers() {
        let queue = HardwareQueue::new();
        let brightness = |value| Action::DisplayBrightness {
            connector: Some("DP-1".into()),
            value,
        };
        queue.enqueue_action(brightness(20)).unwrap();
        queue.enqueue_action(Action::DisplayInput {
            connector: Some("DP-1".into()),
            vcp: 0x11,
        }).unwrap();
        queue.enqueue_action(brightness(80)).unwrap();
        queue.enqueue_action(Action::DisplaySleep {
            connector: Some("DP-1".into()),
        }).unwrap();
        queue.enqueue_action(brightness(60)).unwrap();
        queue.enqueue_action(Action::DisplayRefresh {
            connector: Some("DP-1".into()),
            value: 144,
        }).unwrap();
        queue.enqueue_action(brightness(40)).unwrap();
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 7);
        assert!(matches!(actions[0], Action::DisplayBrightness { value: 20, .. }));
        assert!(matches!(actions[1], Action::DisplayInput { .. }));
        assert!(matches!(actions[2], Action::DisplayBrightness { value: 80, .. }));
        assert!(matches!(actions[3], Action::DisplaySleep { .. }));
        assert!(matches!(actions[4], Action::DisplayBrightness { value: 60, .. }));
        assert!(matches!(actions[5], Action::DisplayRefresh { .. }));
        assert!(matches!(actions[6], Action::DisplayBrightness { value: 40, .. }));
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
                    connector: Some("DP-1".into()),
                    value: 30,
                },
                None,
                None,
            )
            .unwrap();
        app.set_display_brightness(85);
        queue.mark_draft_edited(PropKey::DisplayBrightness(Some("DP-1".into())));

        let action = Action::DisplayBrightness {
            connector: Some("DP-1".into()),
            value: 30,
        };
        let outcome = ActionOutcome::Done;
        let report = build_action_report(seq, &action, &outcome, None, true);
        apply_action_result_to_ui(&app, &queue, &action, seq, &outcome, None, &report);

        assert_eq!(app.get_display_brightness(), 85);
        assert_eq!(app.get_action_outcome_state().as_str(), "confirmed");
        assert_eq!(app.get_action_outcome_target().as_str(), "monitor:DP-1");
        assert_eq!(app.get_status_summary_label().as_str(), "Mutter · 1/1 DDC");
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
            false,
        );
        assert_eq!(rej.state, OutcomeState::RejectedBeforeWrite);

        let unk = build_action_report(
            2,
            &Action::ResetFanCurves(0),
            &ActionOutcome::Done,
            Some(&zbus::Error::Failure(
                "Fan update failed and automatic cooling could not be verified; cooling state is unknown".into(),
            )),
            false,
        );
        assert_eq!(unk.state, OutcomeState::OutcomeUnknown);

        let partial = build_action_report(
            3,
            &Action::LinkedBrightness(60),
            &ActionOutcome::PartiallyApplied {
                detail: "Linked brightness partially applied (DP-1: error)".into(),
            },
            None,
            false,
        );
        assert_eq!(partial.state, OutcomeState::PartiallyApplied);
    }

    #[test]
    fn slider_actions_coalesce_to_latest_value_per_target() {
        let queue = HardwareQueue::new();
        queue
            .enqueue_action(Action::DisplayBrightness {
                connector: Some("HDMI-A-1".into()),
                value: 20,
            })
            .unwrap();
        queue
            .enqueue_action(Action::DisplayBrightness {
                connector: Some("DP-1".into()),
                value: 45,
            })
            .unwrap();
        queue
            .enqueue_action(Action::DisplayBrightness {
                connector: Some("HDMI-A-1".into()),
                value: 80,
            })
            .unwrap();
        queue
            .enqueue_action(Action::BuiltinBrightness(30))
            .unwrap();
        queue
            .enqueue_action(Action::BuiltinBrightness(65))
            .unwrap();

        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 4);
        match &actions[0] {
            Action::DisplayBrightness { connector, value } => {
                assert_eq!(connector.as_deref(), Some("HDMI-A-1"));
                assert_eq!(*value, 20);
            }
            _ => panic!("expected HDMI-A-1 display brightness"),
        }
        match &actions[1] {
            Action::DisplayBrightness { connector, value } => {
                assert_eq!(connector.as_deref(), Some("DP-1"));
                assert_eq!(*value, 45);
            }
            _ => panic!("expected DP-1 display brightness"),
        }
        assert!(matches!(&actions[2], Action::DisplayBrightness { value: 80, .. }));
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
        assert!(hint.contains("Dell U2723QE"));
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
                vec![
                    "Low power".into(),
                    "Balanced".into(),
                    "Performance".into(),
                ]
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
        assert_eq!(edits[0].points[4], (None, Some(controls::percent_to_pwm(45))));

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
        assert!(app.get_gpu_pending_label().contains("Queued for restart: Eco"));
    }
}
