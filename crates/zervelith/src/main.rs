mod autostart;
mod controls;
mod cooling;
mod demo;
mod diagnose;
mod fan_editor;
mod hardware;
mod preset_gate;
mod signals;
mod telemetry;
mod tray;

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::winit_030::{winit, WinitWindowAccessor};
use slint::{ComponentHandle, Weak};
use zbus::blocking::{connection::Builder, Proxy};
use zbus::fdo::{RequestNameFlags, RequestNameReply};

use controls::{CliCommand, ThemePreference};
use cooling::CoolingRequest;
use hardware::{Action, ActionOutcome, DisplayRefreshSelection, HardwareQueue, PropKey};
use tray::{load_tray_icon, ZervelithTray};
use zervelith_core::{read_board_name, CoolingMode, BOARD_NAME_PATH};

slint::include_modules!();

const APP_NAME: &str = "io.github.nishantharkut.Zervelith";
const APP_PATH: &str = "/io/github/nishantharkut/Zervelith";
const CONTROL_DBUS_TIMEOUT: Duration = Duration::from_secs(2);
const SHORTCUT_WORKER_TIMEOUT: Duration = Duration::from_secs(12);
const SHORTCUT_DBUS_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) fn show_window(ui: &Weak<AppWindow>) -> zbus::fdo::Result<()> {
    ui.upgrade_in_event_loop(|app| present_window(&app))
        .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))
}

fn present_window(app: &AppWindow) {
    if let Err(error) = app.show() {
        eprintln!("Could not show Zervelith: {error}");
        return;
    }
    app.window().set_minimized(false);
    app.window().with_winit_window(|window| {
        // On Wayland focus_window is a no-op. The compositor decides whether to
        // focus or mark the app after a request for attention.
        if !window.has_focus() {
            match window.is_minimized() {
                Some(true) => window.set_minimized(false),
                Some(false) => window.focus_window(),
                None => window
                    .request_user_attention(Some(winit::window::UserAttentionType::Informational)),
            }
        }
    });
    app.invoke_refresh_requested();
}

pub(crate) fn toggle_window(ui: &Weak<AppWindow>) -> zbus::fdo::Result<()> {
    ui.upgrade_in_event_loop(|app| {
        let window = app.window();
        let needs_activation = window.with_winit_window(|native| {
            // Wayland does not expose WM-minimized state. An unfocused
            // mapped window should be presented before it can be hidden.
            native.is_minimized().unwrap_or_else(|| !native.has_focus())
        });
        if window.is_visible() && !needs_activation.unwrap_or_else(|| window.is_minimized()) {
            let _ = app.hide();
        } else {
            present_window(&app);
        }
    })
    .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))
}

fn sampling_visible(app: &AppWindow) -> bool {
    app.window().is_visible() && !app.window().is_minimized()
}

struct Activation {
    ui: Weak<AppWindow>,
    queue: HardwareQueue,
}

#[zbus::interface(name = "io.github.nishantharkut.Zervelith")]
impl Activation {
    fn show(&self) -> zbus::fdo::Result<()> {
        show_window(&self.ui)
    }

    fn toggle(&self) -> zbus::fdo::Result<()> {
        toggle_window(&self.ui)
    }

    fn cycle_profile(&self) -> zbus::fdo::Result<String> {
        match self
            .queue
            .execute_blocking(Action::CycleProfile, SHORTCUT_WORKER_TIMEOUT)
        {
            Ok(ActionOutcome::Profile(profile)) => Ok(profile.as_str().into()),
            Ok(ActionOutcome::PartiallyApplied { detail }) => Err(zbus::fdo::Error::Failed(detail)),
            Ok(_) => Err(zbus::fdo::Error::Failed(
                "Unexpected operating mode result".into(),
            )),
            Err(error) => Err(zbus::fdo::Error::Failed(error)),
        }
    }

    fn step_monitor_brightness(&self, delta: i32) -> zbus::fdo::Result<i32> {
        if !(-100..=100).contains(&delta) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "Brightness step {delta} must be between -100 and 100"
            )));
        }
        match self.queue.execute_blocking(
            Action::StepMonitorBrightness(delta),
            SHORTCUT_WORKER_TIMEOUT,
        ) {
            Ok(ActionOutcome::Brightness(pct)) => Ok(pct),
            Ok(ActionOutcome::PartiallyApplied { detail }) => Err(zbus::fdo::Error::Failed(detail)),
            Ok(_) => Err(zbus::fdo::Error::Failed(
                "Unexpected monitor brightness result".into(),
            )),
            Err(error) => Err(zbus::fdo::Error::Failed(error)),
        }
    }

    fn step_laptop_brightness(&self, delta: i32) -> zbus::fdo::Result<i32> {
        if !(-100..=100).contains(&delta) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "Brightness step {delta} must be between -100 and 100"
            )));
        }
        match self
            .queue
            .execute_blocking(Action::StepLaptopBrightness(delta), SHORTCUT_WORKER_TIMEOUT)
        {
            Ok(ActionOutcome::BuiltinBrightness(pct)) => Ok(pct),
            Ok(ActionOutcome::PartiallyApplied { detail }) => Err(zbus::fdo::Error::Failed(detail)),
            Ok(_) => Err(zbus::fdo::Error::Failed(
                "Unexpected laptop brightness result".into(),
            )),
            Err(error) => Err(zbus::fdo::Error::Failed(error)),
        }
    }

    fn set_monitor_input(&self, code: u16) -> zbus::fdo::Result<()> {
        match self.queue.execute_blocking(
            Action::DisplayInput {
                target: None,
                vcp: code,
            },
            SHORTCUT_WORKER_TIMEOUT,
        ) {
            Ok(
                ActionOutcome::PartiallyApplied { detail }
                | ActionOutcome::AcceptedUnverified { detail },
            ) => Err(zbus::fdo::Error::Failed(detail)),
            Ok(_) => Ok(()),
            Err(error) => Err(zbus::fdo::Error::Failed(error)),
        }
    }
}

fn require_selected_target(
    app: &AppWindow,
    sender: &HardwareQueue,
) -> Option<zervelith_core::dbus::display::DisplayTarget> {
    if let Some(target) = sender.selected_target(app) {
        return Some(target);
    }
    app.set_status_error(true);
    app.set_action_outcome_state("rejected".into());
    app.set_status("Refresh displays and select a connected external monitor".into());
    None
}

fn submit(app: &AppWindow, queue: &HardwareQueue, action: Action) {
    match action {
        Action::Refresh => {
            if queue.request_full_refresh() {
                app.set_refreshing(true);
            } else {
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Hardware worker unavailable".into());
            }
        }
        other => {
            if app.get_busy() && !other.is_coalescable() {
                return;
            }
            let is_fan_action = other.changes_fans();
            let label = other.label();
            if is_fan_action {
                queue.fan_change_started();
            }
            match queue.enqueue_action(other) {
                Ok(()) => {
                    app.set_busy(true);
                    if is_fan_action {
                        app.set_fan_sync_state("Applying".into());
                        app.set_fan_sync_is_error(false);
                    }
                    if let Some(label) = label {
                        app.set_status_error(false);
                        app.set_action_outcome_state("".into());
                        app.set_status(format!("Requesting {label}…").into());
                    }
                }
                Err(error) => {
                    if is_fan_action {
                        queue.fan_change_finished();
                    }
                    app.set_status_error(true);
                    app.set_action_outcome_state("rejected".into());
                    app.set_status(format!("Hardware worker unavailable: {error}").into());
                }
            }
        }
    }
}

fn request_sample(app: &AppWindow, samples: &SyncSender<()>) {
    if !app.get_sensor_pending() && samples.try_send(()).is_ok() {
        app.set_sensor_pending(true);
    }
}

fn selected_connector(app: &AppWindow) -> Option<String> {
    let conn = app.get_selected_external_connector();
    (!conn.is_empty()).then(|| conn.to_string())
}

fn observed_tuning_context(app: &AppWindow) -> zervelith_core::dbus::asus_client::TuningContext {
    let profile = u32::try_from(app.get_profile_id()).ok();
    let ac_online = match app.get_ac_status().as_str() {
        "Connected" => Some(true),
        "Disconnected" => Some(false),
        _ => None,
    };
    zervelith_core::dbus::asus_client::TuningContext { profile, ac_online }
}

fn apply_theme_preference(app: &AppWindow, preference: ThemePreference) {
    app.set_theme_preference(preference as i32);
    app.set_dark_mode(preference.is_dark(app.get_system_dark_mode()));
}

fn show_settings_read_error(app: &AppWindow, error: &std::io::Error) {
    app.set_settings_load_error(format!("The original file is preserved. {error}").into());
    app.set_settings_can_recover(error.kind() == std::io::ErrorKind::InvalidData);
}

fn report_display_setting_save_failure(app: &AppWindow, setting: &str, error: &std::io::Error) {
    if error.kind() == std::io::ErrorKind::InvalidData {
        show_settings_read_error(app, error);
    }
    app.set_status_error(true);
    app.set_status(format!("Could not save {setting}: {error}").into());
}

fn update_theme_preference(
    app: &AppWindow,
    queue: &HardwareQueue,
    preference: ThemePreference,
    save: impl FnOnce(&controls::AppSettings) -> std::io::Result<()>,
) {
    match queue.update_settings_with(|s| s.theme = preference, save) {
        Ok(()) => {
            apply_theme_preference(app, preference);
            app.set_desktop_settings_status("Appearance saved.".into());
        }
        Err(error) => {
            if error.kind() == std::io::ErrorKind::InvalidData {
                show_settings_read_error(app, &error);
            }
            app.set_desktop_settings_status(format!("Could not save appearance: {error}").into());
        }
    }
}

/// Returns to automatic cooling. While custom power limits are on, this also removes them, so the
/// first request only opens a confirmation.
fn request_automatic_cooling(app: &AppWindow, queue: &HardwareQueue) {
    let Ok(profile) = u32::try_from(app.get_profile_id()) else {
        return;
    };
    if !app.get_fan_limit_edit_available() {
        submit(app, queue, Action::FanPreset(profile, false));
        return;
    }
    let now = Instant::now();
    let confirmed = {
        let mut gate = queue.preset_gate();
        let confirmed = gate.request_automatic_without_limits(profile, now);
        gate.push_to_ui(app, now);
        confirmed
    };
    if confirmed {
        submit(app, queue, Action::AutomaticWithoutLimits(profile));
    } else {
        expire_confirmation(app, queue);
    }
}

/// Takes the warning down when it expires. A newer one has not expired and stays.
fn expire_confirmation(app: &AppWindow, queue: &HardwareQueue) {
    let ui = app.as_weak();
    let sender = queue.clone();
    let expired = preset_gate::CONFIRM_WINDOW + Duration::from_millis(100);
    slint::Timer::single_shot(expired, move || {
        if let Some(app) = ui.upgrade() {
            sender.preset_gate().push_to_ui(&app, Instant::now());
        }
    });
}

fn wire_controls(app: &AppWindow, queue: &HardwareQueue) {
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_draft_edited(move |kind| {
        let Some(app) = ui.upgrade() else { return };
        let prop = match kind {
            TuningAction::BuiltinBrightness => PropKey::BuiltinBrightness,
            TuningAction::DisplayBrightness => PropKey::DisplayBrightness(selected_connector(&app)),
            _ => return,
        };
        sender.mark_draft_edited(prop);
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_tuning_requested(move |kind, value| {
        let Some(app) = ui.upgrade() else { return };
        let action = match kind {
            TuningAction::Profile => Action::Profile(value as u32),
            TuningAction::Fan if value == 0 => {
                request_automatic_cooling(&app, &sender);
                return;
            }
            TuningAction::Fan if app.get_profile_id() >= 0 => {
                Action::FanPreset(app.get_profile_id() as u32, true)
            }
            TuningAction::Gpu => Action::GpuMode(value),
            TuningAction::CancelGpu => Action::CancelGpu,
            TuningAction::CpuTuning => Action::CpuTuning {
                enabled: value != 0,
                context: observed_tuning_context(&app),
            },
            TuningAction::CpuLimit => Action::CpuLimit {
                watts: value,
                context: observed_tuning_context(&app),
            },
            TuningAction::GpuTemperature => Action::GpuTemperature(value),
            TuningAction::BuiltinBrightness => Action::BuiltinBrightness(value),
            TuningAction::BuiltinRefresh => {
                Action::BuiltinRefresh(DisplayRefreshSelection::Rate(value))
            }
            TuningAction::DisplayBrightness => {
                let Some(target) = require_selected_target(&app, &sender) else {
                    return;
                };
                Action::DisplayBrightness { target, value }
            }
            TuningAction::DisplayRefresh => {
                let Some(target) = require_selected_target(&app, &sender) else {
                    return;
                };
                Action::DisplayRefresh {
                    target,
                    value: DisplayRefreshSelection::Rate(value),
                }
            }
            _ => return,
        };
        submit(&app, &sender, action);
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_charge_limit_changed(move |value| {
        if let (Some(app), Ok(value)) = (ui.upgrade(), u8::try_from(value)) {
            submit(&app, &sender, Action::ChargeLimit(value));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_custom_charge_requested(move |text| {
        if let Some(app) = ui.upgrade() {
            match controls::parse_charge_limit(&text) {
                Some(limit) => submit(&app, &sender, Action::ChargeLimit(limit)),
                None => {
                    app.set_status_error(true);
                    app.set_action_outcome_state("rejected".into());
                    app.set_status("Enter a whole number from 20 to 100.".into());
                }
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_one_shot_charge_requested(move || {
        if let Some(app) = ui.upgrade() {
            submit(&app, &sender, Action::OneShotCharge);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_ac_automation_changed(move |enabled, profile| {
        if let Some(app) = ui.upgrade() {
            if let Ok(profile) = u32::try_from(profile) {
                submit(&app, &sender, Action::AcAutomation(enabled, profile));
            } else {
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Select a valid AC platform profile.".into());
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_battery_automation_changed(move |enabled, profile| {
        if let Some(app) = ui.upgrade() {
            if let Ok(profile) = u32::try_from(profile) {
                submit(&app, &sender, Action::BatteryAutomation(enabled, profile));
            } else {
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Select a valid battery platform profile.".into());
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_disable_nvidia_on_battery_changed(move |enabled| {
        if let Some(app) = ui.upgrade() {
            submit(&app, &sender, Action::DisableNvidiaOnBattery(enabled));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_linked_epp_changed(move |enabled| {
        if let Some(app) = ui.upgrade() {
            submit(&app, &sender, Action::LinkedEpp(enabled));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_auto_refresh_toggled(move |enabled| {
        if let Some(app) = ui.upgrade() {
            match sender.update_settings(|s| s.auto_refresh = enabled) {
                Ok(()) => {
                    app.set_auto_refresh_enabled(enabled);
                    app.set_status_error(false);
                    app.set_status(
                        if enabled {
                            "Auto refresh rate on AC / Battery enabled"
                        } else {
                            "Auto refresh rate on AC / Battery disabled"
                        }
                        .into(),
                    );
                    if enabled {
                        sender.request_poll();
                    }
                }
                Err(error) => {
                    report_display_setting_save_failure(&app, "automatic refresh", &error);
                }
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_edit_fans_with_power_limits_toggled(move |enabled| {
        if let Some(app) = ui.upgrade() {
            match sender.update_settings(|s| s.edit_fans_with_power_limits = enabled) {
                Ok(()) => {
                    app.set_edit_fans_with_power_limits_enabled(enabled);
                    sender.fan_editor_set_limit_edit(&app, enabled);
                    app.set_desktop_settings_status(
                        if enabled {
                            "Editing fans with power limits on is enabled"
                        } else {
                            "Editing fans with power limits on is disabled"
                        }
                        .into(),
                    );
                }
                Err(error) => app.set_desktop_settings_status(
                    format!("Could not save the fan editing setting: {error}").into(),
                ),
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_cooling_mode_requested(move |id| {
        if let Some(app) = ui.upgrade() {
            let request =
                CoolingMode::from_id(&id).map_or(CoolingRequest::EndMode, CoolingRequest::Mode);
            submit(&app, &sender, Action::Cooling(request));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_firmware_curve_requested(move || {
        if let Some(app) = ui.upgrade() {
            submit(
                &app,
                &sender,
                Action::Cooling(CoolingRequest::FirmwareCurve),
            );
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_cooling_conflict_resolved(move |put_back| {
        if let Some(app) = ui.upgrade() {
            if put_back {
                submit(&app, &sender, Action::Cooling(CoolingRequest::PutBack));
            } else {
                sender.keep_current_cooling();
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_keep_cooling_toggled(move |enabled| {
        if let Some(app) = ui.upgrade() {
            match sender.update_settings(|s| s.keep_cooling = enabled) {
                Ok(()) => {
                    app.set_keep_cooling_enabled(enabled);
                    if enabled {
                        sender.keep_current_cooling();
                    }
                    sender.push_cooling_to_ui(&app);
                }
                Err(error) => {
                    app.set_status_error(true);
                    app.set_status(format!("Could not save this setting: {error}").into());
                }
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_background_monitoring_toggled(move |enabled| {
        if let Some(app) = ui.upgrade() {
            match sender.update_settings(|s| s.background_monitoring = enabled) {
                Ok(()) => {
                    app.set_background_monitoring_enabled(enabled);
                    app.set_desktop_settings_status(
                        if enabled {
                            "Background monitoring enabled"
                        } else {
                            "Background monitoring disabled"
                        }
                        .into(),
                    );
                }
                Err(error) => app.set_desktop_settings_status(
                    format!("Could not save background monitoring: {error}").into(),
                ),
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_sppt_limit_requested(move |watts| {
        if let Some(app) = ui.upgrade() {
            if watts < 0 {
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Enter a valid whole number of watts for SPPT.".into());
            } else {
                submit(
                    &app,
                    &sender,
                    Action::SpptLimit {
                        watts,
                        context: observed_tuning_context(&app),
                    },
                );
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fppt_limit_requested(move |watts| {
        if let Some(app) = ui.upgrade() {
            if watts < 0 {
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Enter a valid whole number of watts for FPPT.".into());
            } else {
                submit(
                    &app,
                    &sender,
                    Action::FpptLimit {
                        watts,
                        context: observed_tuning_context(&app),
                    },
                );
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_nv_boost_requested(move |watts| {
        if let Some(app) = ui.upgrade() {
            if watts < 0 {
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Enter a valid whole number of watts for Dynamic Boost.".into());
            } else {
                submit(&app, &sender, Action::NvBoost(watts));
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_custom_fan_curves_applied(move |cpu_t, cpu_p, gpu_t, gpu_p| {
        use slint::Model;
        if let Some(app) = ui.upgrade() {
            let Ok(profile) = u32::try_from(app.get_profile_id()) else {
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Platform profile is unavailable".into());
                return;
            };
            let ct: Vec<i32> = cpu_t.iter().collect();
            let cp: Vec<i32> = cpu_p.iter().collect();
            let gt: Vec<i32> = gpu_t.iter().collect();
            let gp: Vec<i32> = gpu_p.iter().collect();
            match sender.build_fan_curve_edits(profile, &ct, &cp, &gt, &gp) {
                Ok((baseline, edits)) => submit(
                    &app,
                    &sender,
                    Action::ApplyFanCurves {
                        profile,
                        baseline,
                        edits,
                        enable: true,
                    },
                ),
                Err(err) => {
                    app.set_status_error(true);
                    app.set_action_outcome_state("rejected".into());
                    app.set_status(err.into());
                }
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_curves_reset_requested(move || {
        if let Some(app) = ui.upgrade() {
            if let Ok(profile) = u32::try_from(app.get_profile_id()) {
                submit(&app, &sender, Action::ResetFanCurves(profile));
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_fan_selected(move |idx| {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_select_fan(&app, idx);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_point_selected(move |idx| {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_select_point(&app, idx);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_point_stepped(move |delta| {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_step_point(&app, delta);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_plot_clicked(move |nx, ny| {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_click_plot(&app, nx, ny);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_plot_dragged(move |nx, ny| {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_drag_plot(&app, nx, ny);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_point_nudged(move |dt, dp| {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_nudge(&app, dt, dp);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_numeric_temp_submitted(move |temp| {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_set_numeric(&app, Some(temp), None);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_numeric_pwm_submitted(move |pwm| {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_set_numeric(&app, None, Some(pwm));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_apply_clicked(move || {
        if let Some(app) = ui.upgrade() {
            match sender.fan_editor_build_apply_action(&app) {
                Ok(action) => submit(&app, &sender, action),
                Err(err) => {
                    app.set_status_error(true);
                    app.set_action_outcome_state("rejected".into());
                    app.set_status(err.into());
                }
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_discard_clicked(move || {
        if let Some(app) = ui.upgrade() {
            sender.fan_editor_discard(&app);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_bios_automatic_clicked(move || {
        if let Some(app) = ui.upgrade() {
            request_automatic_cooling(&app, &sender);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_editor_reset_firmware_clicked(move || {
        if let Some(app) = ui.upgrade() {
            match sender.fan_editor_trigger_reset_action(&app) {
                Ok(Some(action)) => submit(&app, &sender, action),
                Ok(None) => {}
                Err(err) => {
                    app.set_status_error(true);
                    app.set_action_outcome_state("rejected".into());
                    app.set_status(err.into());
                }
            }
        }
    });
    queue.sync_fan_editor_to_ui(app);
    queue.push_fan_verification_to_ui(app);
    queue.preset_gate().push_to_ui(app, Instant::now());
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_named_preset_requested(move |preset_id| {
        if let Some(app) = ui.upgrade() {
            let Ok(profile) = u32::try_from(app.get_profile_id()) else {
                app.set_status_error(true);
                app.set_action_outcome_state("rejected".into());
                app.set_status("Platform profile is unavailable".into());
                return;
            };
            let Some(preset) = zervelith_core::FanPresetKind::from_id(&preset_id) else {
                return;
            };
            let now = Instant::now();
            let confirmed = {
                let mut gate = sender.preset_gate();
                let confirmed = gate.request(preset, profile, now);
                gate.push_to_ui(&app, now);
                confirmed
            };
            if confirmed {
                submit(&app, &sender, Action::NamedFanPreset(profile, preset));
            } else {
                expire_confirmation(&app, &sender);
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_restore_user_curve_requested(move || {
        if let Some(app) = ui.upgrade() {
            if let Ok(profile) = u32::try_from(app.get_profile_id()) {
                submit(&app, &sender, Action::RestoreSavedUserCurves(profile));
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_fan_repair_requested(move |restore_curve| {
        if let Some(app) = ui.upgrade() {
            if let Ok(profile) = u32::try_from(app.get_profile_id()) {
                submit(
                    &app,
                    &sender,
                    Action::RepairCooling {
                        profile,
                        restore_curve,
                    },
                );
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_external_display_selected(move |idx| {
        if let (Some(app), Ok(idx)) = (ui.upgrade(), usize::try_from(idx)) {
            sender.select_external_display(&app, idx);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_overdrive_changed(move |enabled| {
        if let Some(app) = ui.upgrade() {
            submit(&app, &sender, Action::PanelOverdrive(enabled));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_brightness_changed(move |value| {
        if let (Some(app), Ok(value)) = (ui.upgrade(), u32::try_from(value)) {
            submit(&app, &sender, Action::Brightness(value));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_aura_mode_changed(move |value| {
        if let (Some(app), Ok(value)) = (ui.upgrade(), u32::try_from(value)) {
            submit(&app, &sender, Action::AuraMode(value));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_aura_color_selected(move |text| {
        if let Some(app) = ui.upgrade() {
            match controls::parse_hex(&text) {
                Some(color) => submit(&app, &sender, Action::AuraColor(color)),
                None => {
                    app.set_status_error(true);
                    app.set_action_outcome_state("rejected".into());
                    app.set_status("Enter a six-digit color such as #38BDF8.".into());
                }
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_page_changed(move |_| {
        if let Some(app) = ui.upgrade() {
            sender.disarm_display_confirmations(&app);
            sender.fan_editor_disarm_reset(&app);
            let mut gate = sender.preset_gate();
            gate.disarm();
            gate.push_to_ui(&app, Instant::now());
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_contrast_changed(move |value| {
        if let Some(app) = ui.upgrade() {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(&app, &sender, Action::DisplayContrast { target, value });
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_color_preset_changed(move |preset| {
        if let Some(app) = ui.upgrade() {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(&app, &sender, Action::DisplayColorPreset { target, preset });
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_color_preset_raw_changed(move |code| {
        if let (Some(app), Ok(vcp)) = (ui.upgrade(), u16::try_from(code)) {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(&app, &sender, Action::DisplayColorPresetRaw { target, vcp });
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_rgb_changed(move |r, g, b| {
        if let Some(app) = ui.upgrade() {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(
                &app,
                &sender,
                Action::DisplayRgbPreset {
                    target,
                    rgb: (r, g, b),
                },
            );
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_rgb_channel_changed(move |channel_idx, value| {
        if let Some(app) = ui.upgrade() {
            let channel = match channel_idx {
                0 => zervelith_core::dbus::display::RgbChannel::Red,
                1 => zervelith_core::dbus::display::RgbChannel::Green,
                2 => zervelith_core::dbus::display::RgbChannel::Blue,
                _ => return,
            };
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(
                &app,
                &sender,
                Action::DisplayRgbChannel {
                    target,
                    channel,
                    value,
                },
            );
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_arm_input_requested(move |code| {
        if let Some(app) = ui.upgrade() {
            if let Some(action) = sender.trigger_input_confirmation(&app, code) {
                submit(&app, &sender, action);
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_input_changed(move |code| {
        if let (Some(app), Ok(vcp)) = (ui.upgrade(), u16::try_from(code)) {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(
                &app,
                &sender,
                Action::DisplayInput {
                    target: Some(target),
                    vcp,
                },
            );
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_scaling_changed(move |code| {
        if let (Some(app), Ok(vcp)) = (ui.upgrade(), u16::try_from(code)) {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(&app, &sender, Action::DisplayScaling { target, vcp });
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_volume_changed(move |value| {
        if let Some(app) = ui.upgrade() {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(&app, &sender, Action::MonitorVolume { target, value });
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_mute_toggled(move |muted| {
        if let Some(app) = ui.upgrade() {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(&app, &sender, Action::MonitorMute { target, muted });
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_system_volume_changed(move |value| {
        if let Some(app) = ui.upgrade() {
            submit(&app, &sender, Action::SystemVolume(value));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_system_mute_toggled(move |muted| {
        if let Some(app) = ui.upgrade() {
            submit(&app, &sender, Action::SystemMute(muted));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_arm_sleep_requested(move || {
        if let Some(app) = ui.upgrade() {
            if let Some(action) = sender.trigger_standby_confirmation(&app) {
                submit(&app, &sender, action);
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_sleep_requested(move || {
        if let Some(app) = ui.upgrade() {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(
                &app,
                &sender,
                Action::DisplaySleep {
                    target: Some(target),
                },
            );
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_confirm_disarm(move || {
        if let Some(app) = ui.upgrade() {
            sender.disarm_display_confirmations(&app);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_retry_failed_brightness(move || {
        if let Some(app) = ui.upgrade() {
            if let Some(action) = sender.retry_failed_brightness_action(&app) {
                submit(&app, &sender, action);
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_discard_failed_brightness(move || {
        if let Some(app) = ui.upgrade() {
            sender.discard_failed_brightness_draft(&app);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_mode_selected(move |builtin, index| {
        use slint::Model;
        if let Some(app) = ui.upgrade() {
            let ids = if builtin {
                app.get_builtin_mode_ids()
            } else {
                app.get_display_mode_ids()
            };
            let Some(mode) = usize::try_from(index)
                .ok()
                .and_then(|index| ids.row_data(index))
            else {
                return;
            };
            let value = DisplayRefreshSelection::Mode(mode.to_string());
            let action = if builtin {
                Action::BuiltinRefresh(value)
            } else {
                let Some(target) = require_selected_target(&app, &sender) else {
                    return;
                };
                Action::DisplayRefresh { target, value }
            };
            submit(&app, &sender, action);
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_display_orientation_changed(move |value| {
        if let Some(app) = ui.upgrade() {
            let Some(target) = require_selected_target(&app, &sender) else {
                return;
            };
            submit(&app, &sender, Action::DisplayOrientation { target, value });
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_autostart_toggled(move |enabled| {
        if let Some(app) = ui.upgrade() {
            if sender.is_demo_mode() {
                app.set_autostart_enabled(enabled);
                app.set_desktop_settings_status(
                    "Demo mode: login setting previewed (not saved).".into(),
                );
                return;
            }
            match autostart::set_enabled(enabled).and_then(|()| autostart::enabled()) {
                Ok(actual) if actual == enabled => {
                    app.set_autostart_enabled(actual);
                    app.set_desktop_settings_status("Login setting saved.".into());
                }
                Ok(actual) => {
                    app.set_autostart_enabled(actual);
                    app.set_desktop_settings_status("Could not confirm the login setting.".into());
                }
                Err(error) => {
                    app.set_desktop_settings_status(
                        format!("Could not save login setting: {error}").into(),
                    );
                }
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_theme_preference_changed(move |index| {
        if let (Some(app), Some(preference)) = (ui.upgrade(), ThemePreference::from_index(index)) {
            if sender.is_demo_mode() {
                update_theme_preference(&app, &sender, preference, |_| Ok(()));
            } else {
                update_theme_preference(&app, &sender, preference, controls::save_settings);
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_recover_settings_requested(move || {
        let Some(app) = ui.upgrade() else { return };
        if !app.get_settings_can_recover() {
            return;
        }
        match sender.recover_settings() {
            Ok(backup) => {
                app.set_settings_load_error("".into());
                app.set_settings_can_recover(false);
                let name = backup.file_name().unwrap_or_default().to_string_lossy();
                app.set_desktop_settings_status(
                    format!("Preferences restored. Original saved as {name}.").into(),
                );
            }
            Err(error) => app.set_desktop_settings_status(
                format!("Could not recover preferences: {error}").into(),
            ),
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_linked_brightness_toggled(move |enabled| {
        if let Some(app) = ui.upgrade() {
            match sender.update_settings(|s| s.linked_brightness = enabled) {
                Ok(()) => {
                    app.set_linked_brightness(enabled);
                    app.set_status_error(false);
                    app.set_status(
                        if enabled {
                            "Linked display brightness enabled"
                        } else {
                            "Linked display brightness disabled"
                        }
                        .into(),
                    );
                }
                Err(error) => {
                    report_display_setting_save_failure(&app, "linked brightness", &error);
                }
            }
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_apply_linked_brightness(move |value| {
        if let Some(app) = ui.upgrade() {
            submit(&app, &sender, Action::LinkedBrightness(value));
        }
    });
    let ui = app.as_weak();
    let sender = queue.clone();
    app.on_ddc_min_floor_changed(move |floor| {
        if let Some(app) = ui.upgrade() {
            let clamped = floor.clamp(0, 80);
            if let Some(key) = sender.selected_monitor_settings_key() {
                match sender.update_settings(|s| {
                    // Store zero explicitly so a legacy floor cannot reappear via fallback.
                    s.ddc_min_floor.insert(key, clamped);
                }) {
                    Ok(()) => {
                        sender.refresh_selected_floor_ui(&app);
                        app.set_status_error(false);
                        app.set_status(
                            if clamped == 0 {
                                "Removed monitor minimum brightness floor".into()
                            } else {
                                format!("Monitor minimum brightness floor set to {clamped}%")
                            }
                            .into(),
                        );
                    }
                    Err(error) => {
                        report_display_setting_save_failure(&app, "brightness floor", &error);
                    }
                }
            } else {
                app.set_status_error(true);
                app.set_status("Select a connected monitor to save a brightness floor.".into());
            }
        }
    });
}

/// Draws on the CPU. In the demo on an FA507NU, loading the graphics driver took the window from
/// about 26 MB to 110 MB and made it start more slowly.
fn configure_renderer() {
    std::env::set_var("SLINT_BACKEND", "winit-software");
}

fn configure_startup_activation() -> Result<(), slint::PlatformError> {
    use winit::platform::startup_notify::{
        reset_activation_token_env, WindowAttributesExtStartupNotify,
    };
    let token = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|token| !token.is_empty()));
    reset_activation_token_env();
    if let Some(token) = token {
        let selection = std::env::var("SLINT_BACKEND").unwrap_or_default();
        let (backend, renderer) = selection
            .split_once('-')
            .map_or((selection.as_str(), None), |(backend, renderer)| {
                (backend, Some(renderer))
            });
        if backend != "winit" {
            return Ok(());
        }
        let token = std::cell::RefCell::new(Some(winit::window::ActivationToken::from_raw(token)));
        let mut selector = slint::BackendSelector::new()
            .backend_name("winit".into())
            .with_winit_window_attributes_hook(move |attributes| {
                if let Some(token) = token.borrow_mut().take() {
                    attributes.with_activation_token(token)
                } else {
                    attributes
                }
            });
        if let Some(renderer) = renderer {
            selector = selector.renderer_name(renderer.into());
        }
        selector.select()?;
    }
    Ok(())
}

fn usage_text() -> &'static str {
    concat!(
        "Usage: zervelith [OPTION]\n\n",
        "Options:\n",
        "  --minimized                          Start hidden in the system tray\n",
        "  --toggle                             Toggle main window visibility\n",
        "  --cycle-profile                      Cycle active performance profile\n",
        "  --step-monitor-brightness <DELTA>    Adjust external monitor brightness by DELTA (-100..=100)\n",
        "  --step-laptop-brightness <DELTA>     Adjust built-in panel brightness by DELTA (-100..=100)\n",
        "  --set-monitor-input <CODE>           Switch external monitor input source (e.g. 0x11 for HDMI-1)\n",
        "  --list-displays                      List detected internal/external displays and DDC/CI status\n",
        "  --diagnose                           Print privacy-sanitized system and display diagnostics\n",
        "  --demo                               Launch interactive UI preview with simulated hardware & displays\n",
        "  -h, --help                           Print this help text",
    )
}

fn call_running<R>(
    timeout: Duration,
    call: impl FnOnce(&Proxy<'_>) -> zbus::Result<R>,
) -> zbus::Result<R> {
    let session = Builder::session()?.method_timeout(timeout).build()?;
    let proxy = Proxy::new(&session, APP_NAME, APP_PATH, APP_NAME)?;
    call(&proxy)
}

fn is_instance_absent(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        ),
        zbus::Error::FDO(fdo) => matches!(
            fdo.as_ref(),
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
        ),
        _ => false,
    }
}

fn try_forward_to_running(cmd: CliCommand) -> Result<bool, Box<dyn std::error::Error>> {
    match cmd {
        CliCommand::Open => match call_running(CONTROL_DBUS_TIMEOUT, |proxy| {
            proxy.call::<_, _, ()>("Show", &())
        }) {
            Ok(()) => Ok(true),
            Err(err) if is_instance_absent(&err) => Ok(false),
            Err(err) => Err(err.into()),
        },
        CliCommand::Toggle => match call_running(CONTROL_DBUS_TIMEOUT, |proxy| {
            proxy.call::<_, _, ()>("Toggle", &())
        }) {
            Ok(()) => Ok(true),
            Err(err) if is_instance_absent(&err) => Ok(false),
            Err(err) => Err(err.into()),
        },
        CliCommand::Minimized => {
            let session = Builder::session()?
                .method_timeout(CONTROL_DBUS_TIMEOUT)
                .build()?;
            let dbus = zbus::blocking::fdo::DBusProxy::new(&session)?;
            let name: zbus::names::BusName<'_> = APP_NAME.try_into()?;
            Ok(dbus.name_has_owner(name)?)
        }
        CliCommand::Help
        | CliCommand::CycleProfile
        | CliCommand::StepMonitorBrightness(_)
        | CliCommand::StepLaptopBrightness(_)
        | CliCommand::SetMonitorInput(_)
        | CliCommand::ListDisplays
        | CliCommand::Diagnose
        | CliCommand::Demo => Ok(false),
    }
}

fn run_profile_shortcut() -> Result<(), Box<dyn std::error::Error>> {
    match call_running(SHORTCUT_DBUS_TIMEOUT, |proxy| {
        proxy.call::<_, _, String>("CycleProfile", &())
    }) {
        Ok(profile) => {
            println!("Operating mode: {profile}");
            return Ok(());
        }
        Err(err) if is_instance_absent(&err) => {}
        Err(err) => return Err(err.into()),
    }
    if let Ok(client) = zervelith_core::AsusDbusClient::new() {
        if let Ok(profile) = client.cycle_profile() {
            println!("Operating mode: {}", profile.as_str());
            return Ok(());
        }
    }
    let ppd = zervelith_core::platform::PowerProfilesClient::new()?;
    let avail = ppd.available_profiles().unwrap_or_default();
    let cur = ppd.active_profile()?;
    let order = if avail.is_empty() {
        vec![
            zervelith_core::Profile::Balanced,
            zervelith_core::Profile::Performance,
            zervelith_core::Profile::Quiet,
        ]
    } else {
        avail
    };
    let idx = order.iter().position(|&p| p == cur).unwrap_or(0);
    let next = order[(idx + 1) % order.len()];
    ppd.set_profile(next)?;
    println!("Operating mode: {}", next.as_str());
    Ok(())
}

fn run_brightness_shortcut(delta: i32) -> Result<(), Box<dyn std::error::Error>> {
    match call_running(SHORTCUT_DBUS_TIMEOUT, |proxy| {
        proxy.call::<_, _, i32>("StepMonitorBrightness", &(delta,))
    }) {
        Ok(next) => {
            println!("Monitor brightness: {next}%");
            return Ok(());
        }
        Err(err) if is_instance_absent(&err) => {}
        Err(err) => return Err(err.into()),
    }
    let client = zervelith_core::dbus::display::DisplayClient::new()?;
    let settings = controls::load_settings()?;
    let target = client.resolve_display_target(None)?;
    let floor = controls::floor_for_target(&settings, &target);
    let (resolved, next_ui, _) = client
        .step_external_brightness_with_floor(&target, delta, floor)
        .map_err(|err| format!("{} brightness step failed: {err}", target.display_label()))?;
    println!("{} brightness: {next_ui}%", resolved.display_label());
    Ok(())
}

fn run_laptop_brightness_shortcut(delta: i32) -> Result<(), Box<dyn std::error::Error>> {
    match call_running(SHORTCUT_DBUS_TIMEOUT, |proxy| {
        proxy.call::<_, _, i32>("StepLaptopBrightness", &(delta,))
    }) {
        Ok(next) => {
            println!("Laptop brightness: {next}%");
            return Ok(());
        }
        Err(err) if is_instance_absent(&err) => {}
        Err(err) => return Err(err.into()),
    }
    let next =
        zervelith_core::dbus::display::DisplayClient::new()?.step_builtin_brightness(delta)?;
    println!("Laptop brightness: {next}%");
    Ok(())
}

fn run_monitor_input_shortcut(code: u16) -> Result<(), Box<dyn std::error::Error>> {
    match call_running(SHORTCUT_DBUS_TIMEOUT, |proxy| {
        proxy.call::<_, _, ()>("SetMonitorInput", &(code,))
    }) {
        Ok(()) => {
            println!("Primary monitor input set to 0x{code:02X} (verified)");
            return Ok(());
        }
        Err(err) if is_instance_absent(&err) => {}
        Err(err) => return Err(err.into()),
    }
    let client = zervelith_core::dbus::display::DisplayClient::new()?;
    let target = client.resolve_display_target(None)?;
    let label = target.display_label();
    match client.set_input_source_targeted(&target, code) {
        Ok(zervelith_core::dbus::display::VcpWriteStatus::Verified) => {
            println!("{label} input set to 0x{code:02X} (verified)");
            Ok(())
        }
        Ok(zervelith_core::dbus::display::VcpWriteStatus::AcceptedUnverified { detail }) => {
            Err(detail.into())
        }
        Err(err) => Err(format!("Failed to set input 0x{code:02X} on {label}: {err}").into()),
    }
}

fn run_list_displays() -> Result<(), Box<dyn std::error::Error>> {
    let snap = zervelith_core::dbus::display::DisplayClient::new()?.snapshot(true)?;
    println!("Backend: {}", snap.topology_backend);
    if snap.builtin_available {
        println!(
            "Built-in: {} | brightness: {}",
            snap.builtin_name.as_deref().unwrap_or("Laptop Display"),
            snap.builtin_brightness
                .map_or_else(|| "unavailable".into(), |b| format!("{b}%")),
        );
    }
    if snap.external_displays.is_empty() {
        println!("External: none detected");
    } else {
        for ext in snap.external_displays {
            let status = if ext.ddc_available {
                format!(
                    "DDC online (bus={}, brightness={})",
                    ext.bus.map_or_else(|| "?".into(), |b| b.to_string()),
                    ext.brightness
                        .map_or_else(|| "?".into(), |b| format!("{b}%")),
                )
            } else {
                ext.ddc_status
                    .as_ref()
                    .and_then(|s| s.remediation_hint())
                    .unwrap_or("DDC unavailable")
                    .to_string()
            };
            println!(
                "External [{}]: {} ({} {}) | {}",
                ext.id, ext.name, ext.edid_vendor, ext.edid_model, status
            );
        }
    }
    Ok(())
}

fn read_system_model_name() -> String {
    if let Ok(raw) = fs::read_to_string("/sys/class/dmi/id/product_name") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("To be filled by O.E.M.") {
            return trimmed.to_string();
        }
    }
    if let Ok(raw) = fs::read_to_string("/sys/class/dmi/id/board_name") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("To be filled by O.E.M.") {
            return trimmed.to_string();
        }
    }
    "Linux System".into()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cmd = match controls::parse_cli_args(std::env::args_os()) {
        Ok(cmd) => cmd,
        Err(msg) => {
            eprintln!("{msg}\n\n{}", usage_text());
            return Err(msg.into());
        }
    };
    match cmd {
        CliCommand::Help => {
            println!("{}", usage_text());
            return Ok(());
        }
        CliCommand::Diagnose => {
            println!("{}", diagnose::build_diagnostic_report());
            return Ok(());
        }
        CliCommand::ListDisplays => return run_list_displays(),
        CliCommand::CycleProfile => return run_profile_shortcut(),
        CliCommand::StepMonitorBrightness(delta) => return run_brightness_shortcut(delta),
        CliCommand::StepLaptopBrightness(delta) => return run_laptop_brightness_shortcut(delta),
        CliCommand::SetMonitorInput(code) => return run_monitor_input_shortcut(code),
        CliCommand::Open | CliCommand::Minimized | CliCommand::Toggle | CliCommand::Demo => {}
    }

    let demo_mode = matches!(cmd, CliCommand::Demo);
    if !demo_mode && try_forward_to_running(cmd)? {
        return Ok(());
    }

    let start_minimized = matches!(cmd, CliCommand::Minimized);
    configure_renderer();
    configure_startup_activation()?;

    let _ = slint::set_xdg_app_id("zervelith");
    let app = AppWindow::new()?;
    let settings = if demo_mode {
        controls::AppSettings {
            theme: ThemePreference::Dark,
            ..controls::AppSettings::default()
        }
    } else {
        match controls::load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                show_settings_read_error(&app, &error);
                app.set_status_error(true);
                app.set_status("Saved preferences are unreadable. Defaults are active.".into());
                eprintln!("Could not read saved preferences: {error}");
                controls::AppSettings::default()
            }
        }
    };
    app.set_auto_refresh_enabled(settings.auto_refresh);
    app.set_background_monitoring_enabled(settings.background_monitoring);
    app.set_edit_fans_with_power_limits_enabled(settings.edit_fans_with_power_limits);
    app.set_keep_cooling_enabled(settings.keep_cooling);
    app.set_linked_brightness(settings.linked_brightness);
    apply_theme_preference(&app, settings.theme);
    let queue = if demo_mode {
        HardwareQueue::new_demo(settings)
    } else {
        HardwareQueue::with_settings(settings)
    };
    let _session = if demo_mode {
        None
    } else {
        let session = Builder::session()?
            .method_timeout(CONTROL_DBUS_TIMEOUT)
            .serve_at(
                APP_PATH,
                Activation {
                    ui: app.as_weak(),
                    queue: queue.clone(),
                },
            )?
            .build()?;
        match session.request_name_with_flags(APP_NAME, RequestNameFlags::DoNotQueue.into()) {
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {}
            Ok(RequestNameReply::Exists | RequestNameReply::InQueue)
            | Err(zbus::Error::NameTaken) => {
                match cmd {
                    CliCommand::Toggle => {
                        Proxy::new(&session, APP_NAME, APP_PATH, APP_NAME)?
                            .call::<_, _, ()>("Toggle", &())?;
                    }
                    CliCommand::Open => {
                        Proxy::new(&session, APP_NAME, APP_PATH, APP_NAME)?
                            .call::<_, _, ()>("Show", &())?;
                    }
                    _ => {}
                }
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
        Some(session)
    };

    let detected_model = read_system_model_name();
    app.set_model(if demo_mode && detected_model == "Linux System" {
        "ASUS TUF Gaming A15".into()
    } else {
        detected_model.into()
    });
    if demo_mode {
        app.set_autostart_enabled(false);
        app.set_desktop_settings_status(
            "Demo mode active: hardware, config, and login writes stay in memory.".into(),
        );
    } else {
        match autostart::enabled() {
            Ok(enabled) => app.set_autostart_enabled(enabled),
            Err(error) => {
                app.set_desktop_settings_status(
                    format!("Could not read the login setting: {error}").into(),
                );
            }
        }
    }

    let tray_available = Arc::new(AtomicBool::new(false));
    let tray_stop = if demo_mode {
        None
    } else {
        let tray = ZervelithTray {
            ui: app.as_weak(),
            watcher_online: Arc::new(AtomicBool::new(true)),
            registered: tray_available.clone(),
            charge_available: queue.charge_available_flag(),
            profile_available: queue.profile_available_flag(),
            icon: load_tray_icon(),
        };
        Some(tray::spawn(tray)?)
    };
    let (sample_sender, sample_requests) = sync_channel(1);
    let window_visible = Arc::new(AtomicBool::new(!start_minimized));
    let availability = tray_available.clone();
    let close_ui = app.as_weak();
    let close_visible = Arc::clone(&window_visible);
    app.window().on_close_requested(move || {
        close_visible.store(false, Ordering::Relaxed);
        if let Some(app) = close_ui.upgrade() {
            app.set_sensor_pending(false);
        }
        if demo_mode || !availability.load(Ordering::Relaxed) {
            let _ = slint::quit_event_loop();
        }
        slint::CloseRequestResponse::HideWindow
    });
    app.on_quit(|| {
        let _ = slint::quit_event_loop();
    });

    let ui = app.as_weak();
    let worker_queue = queue.clone();
    let demo_hint = demo_mode.then(|| Arc::new(telemetry::DemoTelemetryHint::default()));
    let worker_hint = demo_hint.clone();
    let worker = std::thread::Builder::new()
        .name(
            if demo_mode {
                "zervelith-demo-worker"
            } else {
                "zervelith-hw"
            }
            .into(),
        )
        .spawn(move || {
            if let Some(hint) = worker_hint {
                demo::run(worker_queue, ui, hint);
            } else {
                hardware::run(worker_queue, ui);
            }
        })?;
    queue
        .preset_gate()
        .set_board_name(read_board_name(Path::new(BOARD_NAME_PATH)));
    wire_controls(&app, &queue);
    let signal_handle = (!demo_mode).then(|| signals::spawn(queue.clone(), app.as_weak()));

    let ui = app.as_weak();
    let telemetry_queue = queue.clone();
    let telemetry_visible = Arc::clone(&window_visible);
    std::thread::Builder::new()
        .name("zervelith-sensors".into())
        .spawn(move || {
            if let Some(hint) = demo_hint {
                telemetry::run_demo(sample_requests, ui, hint);
            } else {
                telemetry::run(sample_requests, ui, telemetry_queue, telemetry_visible);
            }
        })?;

    let telemetry = slint::Timer::default();
    let ui = app.as_weak();
    let samples = sample_sender.clone();
    let timer_visible = Arc::clone(&window_visible);
    telemetry.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(1),
        move || {
            if let Some(app) = ui.upgrade() {
                let visible = sampling_visible(&app);
                timer_visible.store(visible, Ordering::Relaxed);
                if visible {
                    request_sample(&app, &samples);
                } else {
                    // The telemetry thread sets its own pace while hidden.
                    app.set_sensor_pending(false);
                }
            }
        },
    );

    let ui = app.as_weak();
    let queue_for_refresh = queue.clone();
    app.on_refresh_requested(move || {
        if let Some(app) = ui.upgrade() {
            if sampling_visible(&app) {
                request_sample(&app, &sample_sender);
            }
            submit(&app, &queue_for_refresh, Action::Refresh);
        }
    });

    let refresh = slint::Timer::default();
    let ui = app.as_weak();
    let queue_for_timer = queue.clone();
    refresh.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(5),
        move || {
            if ui.upgrade().is_some_and(|app| {
                (sampling_visible(&app) || queue_for_timer.is_auto_refresh_enabled())
                    && !app.get_busy()
                    && !app.get_refreshing()
            }) {
                queue_for_timer.request_poll();
            }
        },
    );

    if !start_minimized {
        app.show()?;
    } else {
        let ui = app.as_weak();
        slint::Timer::single_shot(Duration::from_secs(2), move || {
            if !tray_available.load(Ordering::Acquire) {
                if let Some(app) = ui.upgrade() {
                    tray::show_fallback(&app);
                }
            }
        });
    }
    app.invoke_refresh_requested();

    let result = slint::run_event_loop_until_quit();
    if let Some(handle) = signal_handle {
        handle.stop();
    }
    queue.shutdown();
    let _ = app.hide();
    drop(tray_stop);
    drop(telemetry);
    drop(refresh);
    drop(app);
    // An in-flight settings write finishes before shutdown. Refresh reads are bounded by D-Bus timeouts.
    if worker.join().is_err() {
        return Err("Hardware worker stopped unexpectedly".into());
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hardware::RefreshKind;

    #[test]
    fn keyboard_navigation_reaches_settings_and_skips_unavailable_tabs() {
        use slint::platform::{Key, WindowEvent};

        i_slint_backend_testing::init_no_event_loop();
        for dark in [true, false] {
            let app = AppWindow::new().unwrap();
            let current_tab = std::rc::Rc::new(std::cell::Cell::new(0));
            let observed_tab = current_tab.clone();
            app.on_page_changed(move |page| observed_tab.set(page));
            app.set_dark_mode(dark);
            app.set_battery_present(false);
            app.window().set_size(slint::PhysicalSize::new(500, 680));
            app.show().unwrap();
            let press = |key: Key| {
                let text: slint::SharedString = key.into();
                app.window()
                    .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                app.window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
            };
            for _ in 0..10 {
                press(Key::Tab);
                press(Key::RightArrow);
                if current_tab.get() == 1 {
                    break;
                }
            }
            assert_eq!(current_tab.get(), 1);
            press(Key::RightArrow);
            assert_eq!(current_tab.get(), 2);
            press(Key::RightArrow);
            assert_eq!(current_tab.get(), 3);
            press(Key::RightArrow);
            assert_eq!(current_tab.get(), 6);
            press(Key::Space);
            press(Key::Return);
            assert_eq!(current_tab.get(), 6);
            press(Key::LeftArrow);
            assert_eq!(current_tab.get(), 3);
            press(Key::Home);
            assert_eq!(current_tab.get(), 0);
            press(Key::End);
            assert_eq!(current_tab.get(), 6);
        }
    }

    #[test]
    fn preferences_publish_appearance_and_auto_refresh_only_after_saving() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        apply_theme_preference(&app, ThemePreference::System);
        assert!(app.get_dark_mode());

        update_theme_preference(&app, &queue, ThemePreference::Light, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert!(app
            .get_desktop_settings_status()
            .starts_with("Could not save appearance"));
        assert!(app.get_dark_mode());
        assert_eq!(app.get_theme_preference(), ThemePreference::System as i32);
        assert_eq!(queue.settings_snapshot().theme, ThemePreference::System);
        assert!(queue
            .update_settings_with(
                |s| s.auto_refresh = true,
                |_| { Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)) }
            )
            .is_err());
        assert!(!queue.is_auto_refresh_enabled());

        update_theme_preference(&app, &queue, ThemePreference::Light, |candidate| {
            assert_eq!(candidate.theme, ThemePreference::Light);
            assert!(app.get_dark_mode());
            Ok(())
        });
        assert!(!app.get_dark_mode());
        assert_eq!(app.get_theme_preference(), ThemePreference::Light as i32);
        assert_eq!(queue.settings_snapshot().theme, ThemePreference::Light);
    }

    #[test]
    fn cooling_mode_controls_request_modes_and_resolve_conflicts() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new_demo(controls::AppSettings::default());
        wire_controls(&app, &queue);
        let mut last_request = |invoke: &dyn Fn()| {
            app.set_busy(false);
            invoke();
            match queue.drain_test_state().0.as_slice() {
                [Action::Cooling(request)] => Some(*request),
                [] => None,
                _ => panic!("expected one cooling request"),
            }
        };
        for (id, expected) in [
            ("cool", CoolingRequest::Mode(CoolingMode::Cool)),
            ("quiet", CoolingRequest::Mode(CoolingMode::Quiet)),
            ("fast", CoolingRequest::Mode(CoolingMode::Fast)),
            ("off", CoolingRequest::EndMode),
        ] {
            assert_eq!(
                last_request(&|| app.invoke_cooling_mode_requested(id.into())),
                Some(expected)
            );
        }
        assert_eq!(
            last_request(&|| app.invoke_cooling_conflict_resolved(true)),
            Some(CoolingRequest::PutBack)
        );
        // Keeping the new settings writes nothing to the hardware.
        assert_eq!(
            last_request(&|| app.invoke_cooling_conflict_resolved(false)),
            None
        );
        assert_eq!(
            last_request(&|| app.invoke_fan_firmware_curve_requested()),
            Some(CoolingRequest::FirmwareCurve)
        );

        assert!(!app.get_keep_cooling_enabled());
        app.invoke_keep_cooling_toggled(true);
        assert!(app.get_keep_cooling_enabled());
        assert!(queue.settings_snapshot().keep_cooling);
    }

    #[test]
    fn the_background_monitoring_switch_updates_the_setting() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        // Demo mode keeps the change in memory.
        let queue = HardwareQueue::new_demo(controls::AppSettings::default());
        wire_controls(&app, &queue);

        assert!(app.get_background_monitoring_enabled());
        app.invoke_background_monitoring_toggled(false);
        assert!(!app.get_background_monitoring_enabled());
        assert!(!queue.settings_snapshot().background_monitoring);
    }

    #[test]
    fn clicking_a_charge_limit_during_refresh_queues_one_change() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        wire_controls(&app, &queue);

        submit(&app, &queue, Action::Refresh);
        app.invoke_charge_limit_changed(77);
        app.invoke_charge_limit_changed(80);

        let (actions, pending) = queue.drain_test_state();
        assert_eq!(pending, Some(RefreshKind::Full));
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ChargeLimit(77)));
    }

    #[test]
    fn full_refresh_is_not_dropped_while_busy_or_refreshing_and_poll_does_not_stack() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        wire_controls(&app, &queue);

        app.invoke_charge_limit_changed(80);
        assert!(app.get_busy());

        if !app.get_busy() && !app.get_refreshing() {
            queue.request_poll();
        }
        submit(&app, &queue, Action::Refresh);
        if !app.get_busy() && !app.get_refreshing() {
            queue.request_poll();
        }
        queue.request_poll();

        assert!(app.get_refreshing());
        let (actions, pending) = queue.drain_test_state();
        assert_eq!(actions.len(), 1);
        assert_eq!(pending, Some(RefreshKind::Full));
    }

    #[test]
    fn instance_absent_matches_only_service_unknown_or_name_has_no_owner() {
        let missing_service =
            zbus::Error::FDO(Box::new(zbus::fdo::Error::ServiceUnknown("missing".into())));
        let no_owner = zbus::Error::FDO(Box::new(zbus::fdo::Error::NameHasNoOwner(
            "no owner".into(),
        )));
        let failed = zbus::Error::FDO(Box::new(zbus::fdo::Error::Failed("hw error".into())));
        let no_reply = zbus::Error::FDO(Box::new(zbus::fdo::Error::NoReply("timeout".into())));

        assert!(is_instance_absent(&missing_service));
        assert!(is_instance_absent(&no_owner));
        assert!(!is_instance_absent(&failed));
        assert!(!is_instance_absent(&no_reply));
    }

    #[test]
    fn phase_b_controls_validate_inputs_and_route_selected_connector() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        wire_controls(&app, &queue);

        app.invoke_sppt_limit_requested(-1);
        assert!(app.get_status_error());
        assert!(!app.get_busy());

        app.set_profile_id(1);
        let bad_temps =
            slint::ModelRc::new(slint::VecModel::from(vec![50, 48, 56, 64, 72, 80, 88, 96]));
        let good_pwms =
            slint::ModelRc::new(slint::VecModel::from(vec![0, 15, 28, 42, 58, 74, 90, 100]));
        app.invoke_custom_fan_curves_applied(
            bad_temps,
            good_pwms.clone(),
            good_pwms.clone(),
            good_pwms,
        );
        assert!(app.get_status_error());
        assert!(!app.get_busy());

        app.set_status_error(false);
        app.set_selected_external_connector("DP-2".into());
        app.invoke_display_input_changed(0x1b);
        assert!(!app.get_busy());
        assert!(app.get_status_error());
        queue.seed_external_displays_for_test(vec![
            zervelith_core::dbus::display::ExternalDisplaySnapshot {
                id: "DP-2".into(),
                attachment_revision: 1,
                ..Default::default()
            },
        ]);
        app.invoke_display_input_changed(0x1b);
        assert!(app.get_busy());
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            Action::DisplayInput {
                target: Some(target),
                vcp: 0x1b
            } if target.connector == "DP-2" && target.revision == 1
        ));

        app.set_busy(false);
        app.invoke_tuning_requested(TuningAction::DisplayRefresh, 120);
        app.set_busy(false);
        app.invoke_display_orientation_changed(1);
        app.set_busy(false);
        app.invoke_display_rgb_channel_changed(1, 77);
        app.set_busy(false);
        app.invoke_system_volume_changed(55);
        app.set_busy(false);
        app.invoke_page_changed(0);
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 4);
        assert!(matches!(
            &actions[0],
            Action::DisplayRefresh {
                target,
                value: DisplayRefreshSelection::Rate(120)
            } if target.connector == "DP-2"
        ));
        assert!(matches!(
            &actions[1],
            Action::DisplayOrientation {
                target,
                value: 1
            } if target.connector == "DP-2"
        ));
        assert!(matches!(
            &actions[2],
            Action::DisplayRgbChannel {
                target,
                channel: zervelith_core::dbus::display::RgbChannel::Green,
                value: 77
            } if target.connector == "DP-2"
        ));
        assert!(matches!(&actions[3], Action::SystemVolume(55)));
    }

    #[test]
    fn adaptive_ui_hides_asus_battery_sections_and_wires_linked_brightness() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        wire_controls(&app, &queue);

        app.window().set_size(slint::LogicalSize::new(500.0, 620.0));
        app.set_aura_available(false);
        app.set_battery_present(false);
        app.set_power_profiles_available(true);
        app.set_profile("Balanced".into());
        app.set_profile_id(0);
        app.set_profile_choices(0b0111);
        app.set_topology_backend_label("KScreen".into());
        app.set_status_summary_label("KScreen · DDC unavailable".into());
        app.set_display_is_external(true);
        app.set_display_ddc_available(false);
        app.set_ddc_permission_hint(
            "Dell U2723QE: Grant /dev/i2c access: install 60-ddcci-linux-i2c.rules".into(),
        );
        for dark in [true, false] {
            app.set_dark_mode(dark);
            assert_eq!(app.get_dark_mode(), dark);
        }

        assert!(!app.get_aura_available());
        assert!(!app.get_battery_present());
        assert_eq!(
            app.get_status_summary_label().as_str(),
            "KScreen · DDC unavailable"
        );

        app.invoke_apply_linked_brightness(65);
        assert!(app.get_busy());
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::LinkedBrightness(65)));
    }

    #[test]
    fn phase_3a_fan_editor_ui_interactions_boundaries_tab_roundtrip_and_gated_reset() {
        use zervelith_core::dbus::asus_client::FanCurveProfile;

        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        wire_controls(&app, &queue);

        let pair = vec![
            FanCurveProfile {
                fan_name: "CPU".into(),
                temp: [40, 48, 56, 64, 72, 80, 88, 96],
                pwm: [10, 22, 40, 65, 95, 135, 185, 240],
                enabled: false,
            },
            FanCurveProfile {
                fan_name: "GPU".into(),
                temp: [42, 50, 58, 66, 74, 82, 90, 98],
                pwm: [12, 22, 42, 68, 98, 138, 188, 244],
                enabled: false,
            },
        ];

        app.set_profile_id(0);
        queue.seed_fan_editor_for_test(&app, Some(0), Some(false), Some(&pair), true, true, false);
        assert_eq!(app.get_fan_mode_label().as_str(), "BIOS Automatic");
        assert!(!app.get_fan_editor_dirty());

        // Dragging point 0 in the plot to minimum boundary updates draft without queuing any hardware write.
        app.invoke_fan_editor_plot_clicked(0.22, 0.96);
        app.invoke_fan_editor_plot_dragged(0.0, 0.85);
        assert!(app.get_fan_editor_dirty());
        assert_eq!(app.get_fan_editor_point_temp(), 20);
        let (actions, _) = queue.drain_test_state();
        assert!(actions.is_empty());

        // Switching tabs preserves draft and selected fan/point.
        app.invoke_page_changed(0);
        app.invoke_page_changed(2);
        assert!(app.get_fan_editor_dirty());
        assert_eq!(app.get_fan_editor_point_temp(), 20);

        // External AC/profile change locks Apply and shows draft's original profile name ("Balanced").
        app.set_profile_id(1);
        queue.seed_fan_editor_for_test(&app, Some(1), Some(false), Some(&pair), true, true, false);
        assert!(app.get_fan_editor_profile_mismatch());
        assert_eq!(app.get_fan_editor_draft_profile_name().as_str(), "Balanced");
        assert!(!app.get_fan_editor_can_apply());
        app.invoke_fan_editor_apply_clicked();
        assert!(app.get_status_error());
        assert!(queue.drain_test_state().0.is_empty());

        // Switching back to Balanced allows Apply; click queues ApplyFanCurves preserving raw PWM 22 on point 1.
        app.set_status_error(false);
        app.set_profile_id(0);
        queue.seed_fan_editor_for_test(&app, Some(0), Some(false), Some(&pair), true, true, false);
        assert!(app.get_fan_editor_can_apply());
        app.invoke_fan_editor_apply_clicked();
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ApplyFanCurves { profile, edits, .. } => {
                assert_eq!(*profile, 0);
                assert_eq!(edits[0].points[0].0, Some(20));
                assert_eq!(edits[0].points[1], (None, None));
            }
            _ => panic!("expected ApplyFanCurves"),
        }

        // Reset firmware curves requires two clicks (arm then confirm) and disarms on tab switch.
        app.set_busy(false);
        app.invoke_fan_editor_reset_firmware_clicked();
        assert!(app.get_fan_editor_reset_armed());
        assert!(queue.drain_test_state().0.is_empty());
        app.invoke_page_changed(0);
        assert!(!app.get_fan_editor_reset_armed());
        app.invoke_fan_editor_reset_firmware_clicked();
        assert!(app.get_fan_editor_reset_armed());
        app.invoke_fan_editor_reset_firmware_clicked();
        assert!(!app.get_fan_editor_reset_armed());
        assert!(matches!(
            queue.drain_test_state().0[0],
            Action::ResetFanCurves(0)
        ));

        // Unsupported/read-only fan layout leaves custom editor disabled, and both window sizes/themes stay valid.
        queue.seed_fan_editor_for_test(&app, Some(0), Some(false), None, false, false, false);
        assert!(!app.get_fan_editor_can_apply());
        for (w, h) in [(500.0, 540.0), (580.0, 780.0)] {
            app.window().set_size(slint::LogicalSize::new(w, h));
            for dark in [true, false] {
                app.set_dark_mode(dark);
                assert_eq!(app.get_dark_mode(), dark);
            }
        }
    }

    #[test]
    fn phase_3a_asus_views_sync_aura_lock_multi_device_and_separate_battery_caps() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        wire_controls(&app, &queue);

        // Battery capability separation: charge limit unavailable while one-shot charge stays available.
        app.set_battery_present(true);
        app.set_charge_available(false);
        app.set_one_shot_charge_available(true);
        app.invoke_one_shot_charge_requested();
        assert!(matches!(
            queue.drain_test_state().0[0],
            Action::OneShotCharge
        ));
        app.set_busy(false);

        // Aura effect picker tracks confirmed mode ID; multi-device ambiguity disables writes cleanly.
        app.set_aura_available(true);
        app.set_aura_ids(slint::ModelRc::new(slint::VecModel::from(vec![0, 1, 10])));
        app.set_aura_names(slint::ModelRc::new(slint::VecModel::from(vec![
            "Static".into(),
            "Breathing".into(),
            "Rainbow Cycle".into(),
        ])));
        app.set_aura_mode_id(10);
        assert_eq!(app.get_aura_mode_id(), 10);

        app.set_aura_available(false);
        app.set_aura_ambiguous(true);
        app.set_aura_unavailable_reason(
            "2 Aura devices found; writes disabled until the built-in device can be identified."
                .into(),
        );
        assert!(!app.get_aura_available());
        assert!(app.get_aura_ambiguous());
    }

    #[test]
    fn named_fan_preset_and_user_curve_restore_queue_expected_actions() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let queue = HardwareQueue::new();
        wire_controls(&app, &queue);
        app.set_profile_id(0);

        // The first request opens the confirmation.
        app.invoke_fan_named_preset_requested("balanced_dev".into());
        app.invoke_fan_named_preset_requested("balanced_dev".into());
        assert_eq!(app.get_fan_sync_state().as_str(), "Applying");
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            actions[0],
            Action::NamedFanPreset(0, zervelith_core::FanPresetKind::BalancedDev)
        ));

        app.set_busy(false);
        app.invoke_fan_restore_user_curve_requested();
        let (actions, _) = queue.drain_test_state();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::RestoreSavedUserCurves(0)));

        for restore in [false, true] {
            app.set_busy(false);
            app.invoke_fan_repair_requested(restore);
            let (actions, _) = queue.drain_test_state();
            assert!(matches!(
                actions.as_slice(),
                [Action::RepairCooling { profile: 0, restore_curve }] if *restore_curve == restore
            ));
        }
    }

    #[test]
    fn automatic_cooling_with_power_limits_needs_the_setting_and_a_confirmation() {
        use zervelith_core::dbus::asus_client::FanCurveProfile;

        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        // Demo mode keeps the setting in memory.
        let queue = HardwareQueue::new_demo(controls::AppSettings::default());
        wire_controls(&app, &queue);
        app.set_profile_id(0);
        app.set_ppt_enabled(true);
        let pair = ["CPU", "GPU"].map(|name| FanCurveProfile {
            fan_name: name.into(),
            temp: [40, 48, 56, 64, 72, 80, 88, 96],
            pwm: [10, 22, 40, 65, 95, 224, 255, 255],
            enabled: true,
        });
        queue
            .fan_editor
            .lock()
            .unwrap()
            .set_asusd_version(Some("6.5.0".into()));
        queue.seed_fan_editor_for_test(&app, Some(0), Some(true), Some(&pair), true, true, true);

        // Off by default: nothing is unlocked, and the request goes out unconfirmed as before for
        // the worker to refuse.
        assert!(!app.get_edit_fans_with_power_limits_enabled());
        assert!(!app.get_fan_limit_edit_available());
        app.invoke_fan_editor_bios_automatic_clicked();
        assert!(matches!(
            queue.drain_test_state().0.as_slice(),
            [Action::FanPreset(0, false)]
        ));

        app.set_busy(false);
        app.invoke_edit_fans_with_power_limits_toggled(true);
        assert!(queue.settings_snapshot().edit_fans_with_power_limits);
        assert!(app.get_fan_limit_edit_available());
        app.invoke_fan_editor_bios_automatic_clicked();
        assert!(app.get_fan_automatic_armed());
        assert_eq!(app.get_fan_preset_armed().as_str(), "");
        assert!(queue.drain_test_state().0.is_empty());
        app.invoke_tuning_requested(TuningAction::Fan, 0);
        assert!(!app.get_fan_automatic_armed());
        assert!(matches!(
            queue.drain_test_state().0.as_slice(),
            [Action::AutomaticWithoutLimits(0)]
        ));

        app.invoke_edit_fans_with_power_limits_toggled(false);
        assert!(!app.get_fan_limit_edit_available());
    }

    #[test]
    fn an_untested_board_confirms_before_applying_a_named_preset() {
        i_slint_backend_testing::init_no_event_loop();
        for board in [Some("FA507NU"), Some("FA506IU"), None] {
            let app = AppWindow::new().unwrap();
            let queue = HardwareQueue::new();
            queue.preset_gate().set_board_name(board.map(String::from));
            wire_controls(&app, &queue);
            app.set_profile_id(0);
            assert!(!app.get_fan_presets_tested());

            app.invoke_fan_named_preset_requested("heavy_dev".into());
            assert_eq!(app.get_fan_preset_armed().as_str(), "heavy_dev");
            assert!(queue.drain_test_state().0.is_empty());

            // Leaving the page withdraws the confirmation.
            app.invoke_page_changed(0);
            assert_eq!(app.get_fan_preset_armed().as_str(), "");
            app.invoke_fan_named_preset_requested("heavy_dev".into());
            assert!(queue.drain_test_state().0.is_empty());

            app.invoke_fan_named_preset_requested("heavy_dev".into());
            assert_eq!(app.get_fan_preset_armed().as_str(), "");
            let (actions, _) = queue.drain_test_state();
            assert!(matches!(
                actions.as_slice(),
                [Action::NamedFanPreset(
                    0,
                    zervelith_core::FanPresetKind::HeavyDev
                )]
            ));
        }
    }
}
