use std::fmt::Write;
use std::time::{Duration, Instant};

use slint::{Model, ModelRc, SharedString, VecModel};
use zervelith_core::dbus::asus_client::{check_limit_edit_version, FanCurveEdit, FanCurveProfile};
use zervelith_core::{is_responsive_fan_curve, match_named_fan_preset, Profile};

use crate::{controls, AppWindow};

pub const FAN_TEMP_MIN: i32 = 20;
pub const FAN_TEMP_MAX: i32 = 110;
pub const FAN_PCT_MIN: i32 = 0;
pub const FAN_PCT_MAX: i32 = 100;

const PLOT_VIEWBOX: f32 = 1000.0;
const OVERLAP_RADIUS_SQ: f32 = 0.032 * 0.032;
const RESET_ARM_WINDOW: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanChannel {
    Cpu = 0,
    Gpu = 1,
}

impl FanChannel {
    pub fn from_index(idx: i32) -> Option<Self> {
        match idx {
            0 => Some(Self::Cpu),
            1 => Some(Self::Gpu),
            _ => None,
        }
    }

    pub const fn as_index(self) -> i32 {
        self as i32
    }
}

/// Single editable point preserving untouched raw firmware PWM bytes until duty is modified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanPointDraft {
    pub temp: i32,
    pub percent: i32,
    pub raw_pwm: Option<u8>,
    pub pwm_edited: bool,
}

impl FanPointDraft {
    fn from_curve_point(temp: u8, pwm: u8) -> Self {
        Self {
            temp: i32::from(temp),
            percent: controls::pwm_to_percent(pwm),
            raw_pwm: Some(pwm),
            pwm_edited: false,
        }
    }

    fn effective_pwm(&self) -> u8 {
        if self.pwm_edited {
            controls::percent_to_pwm(self.percent)
        } else {
            self.raw_pwm
                .unwrap_or_else(|| controls::percent_to_pwm(self.percent))
        }
    }
}

/// Confirmed active cooling mode derived strictly from verified readbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanModeStatus {
    Unknown,
    BiosAutomatic,
    ResponsivePreset,
    CustomCurves,
}

impl FanModeStatus {
    pub const fn title(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::BiosAutomatic => "BIOS Automatic",
            Self::ResponsivePreset => "Responsive Preset",
            Self::CustomCurves => "Custom Curves",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Unknown => "Fan curve state could not be confirmed from asusd",
            Self::BiosAutomatic => "Firmware default BIOS fan tables active",
            Self::ResponsivePreset => "Responsive preset curves active in asusd",
            Self::CustomCurves => "User custom 8-point curves active in asusd",
        }
    }
}

/// Application-owned draft and baseline state for the interactive 8-point fan editor.
#[derive(Debug, Clone)]
pub struct FanEditorModel {
    confirmed_profile: Option<u32>,
    confirmed_curves: Option<(FanCurveProfile, FanCurveProfile)>,
    custom_fans: Option<bool>,
    fan_curves_available: bool,
    fan_reset_available: bool,
    ppt_enabled: bool,
    /// The experimental setting that allows edits while power limits are on.
    limit_edit_enabled: bool,
    asusd_version: Option<String>,

    draft_profile: Option<u32>,
    origin_baseline: Option<(FanCurveProfile, FanCurveProfile)>,
    cpu: [FanPointDraft; 8],
    gpu: [FanPointDraft; 8],

    selected_fan: FanChannel,
    selected_point: usize,
    dirty: bool,
    conflict: bool,
    profile_mismatch: bool,
    reset_armed_until: Option<Instant>,
}

impl Default for FanEditorModel {
    fn default() -> Self {
        Self {
            confirmed_profile: None,
            confirmed_curves: None,
            custom_fans: None,
            fan_curves_available: false,
            fan_reset_available: false,
            ppt_enabled: false,
            limit_edit_enabled: false,
            asusd_version: None,
            draft_profile: None,
            origin_baseline: None,
            cpu: default_points(),
            gpu: default_points(),
            selected_fan: FanChannel::Cpu,
            selected_point: 0,
            dirty: false,
            conflict: false,
            profile_mismatch: false,
            reset_armed_until: None,
        }
    }
}

fn default_points() -> [FanPointDraft; 8] {
    let temps = [40u8, 48, 56, 64, 72, 80, 88, 96];
    let pwms = [0u8, 38, 71, 107, 148, 189, 230, 255];
    std::array::from_fn(|i| FanPointDraft::from_curve_point(temps[i], pwms[i]))
}

pub fn select_cpu_gpu_curves(
    curves: Option<&[FanCurveProfile]>,
) -> Option<(&FanCurveProfile, &FanCurveProfile)> {
    let curves = curves?;
    if curves.len() != 2 {
        return None;
    }
    let cpu = curves.iter().find(|c| c.fan_name == "CPU")?;
    let gpu = curves.iter().find(|c| c.fan_name == "GPU")?;
    Some((cpu, gpu))
}

fn points_from_curve(curve: &FanCurveProfile) -> [FanPointDraft; 8] {
    std::array::from_fn(|i| FanPointDraft::from_curve_point(curve.temp[i], curve.pwm[i]))
}

fn curves_shape_equal(
    a: &(FanCurveProfile, FanCurveProfile),
    b: &(FanCurveProfile, FanCurveProfile),
) -> bool {
    a.0.temp == b.0.temp && a.0.pwm == b.0.pwm && a.1.temp == b.1.temp && a.1.pwm == b.1.pwm
}

fn temp_to_norm_x(temp: i32) -> f32 {
    ((temp.clamp(FAN_TEMP_MIN, FAN_TEMP_MAX) - FAN_TEMP_MIN) as f32)
        / ((FAN_TEMP_MAX - FAN_TEMP_MIN) as f32)
}

fn pct_to_norm_y(pct: i32) -> f32 {
    1.0 - (pct.clamp(FAN_PCT_MIN, FAN_PCT_MAX) as f32) / 100.0
}

fn svg_polyline(pts: [(f32, f32); 8], fill: bool) -> String {
    let mut out = String::with_capacity(160);
    for (i, (nx, ny)) in pts.iter().enumerate() {
        let x = nx * PLOT_VIEWBOX;
        let y = ny * PLOT_VIEWBOX;
        let cmd = if i == 0 { 'M' } else { 'L' };
        let _ = write!(&mut out, "{cmd} {x:.1} {y:.1} ");
    }
    if fill {
        let last_x = pts[7].0 * PLOT_VIEWBOX;
        let first_x = pts[0].0 * PLOT_VIEWBOX;
        let _ = write!(&mut out, "L {last_x:.1} 1000.0 L {first_x:.1} 1000.0 Z");
    }
    out
}

fn svg_dashed_polyline(pts: [(f32, f32); 8]) -> String {
    const DASH_LEN: f32 = 22.0;
    const GAP_LEN: f32 = 16.0;
    let mut out = String::with_capacity(512);
    for seg in pts.windows(2) {
        let (x0, y0) = (seg[0].0 * PLOT_VIEWBOX, seg[0].1 * PLOT_VIEWBOX);
        let (x1, y1) = (seg[1].0 * PLOT_VIEWBOX, seg[1].1 * PLOT_VIEWBOX);
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1.0 {
            continue;
        }
        let mut pos = 0.0;
        while pos < len {
            let end = (pos + DASH_LEN).min(len);
            let t0 = pos / len;
            let t1 = end / len;
            let _ = write!(
                &mut out,
                "M {:.1} {:.1} L {:.1} {:.1} ",
                x0 + dx * t0,
                y0 + dy * t0,
                x0 + dx * t1,
                y0 + dy * t1,
            );
            pos += DASH_LEN + GAP_LEN;
        }
    }
    out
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

impl FanEditorModel {
    pub fn set_limit_edit(&mut self, enabled: bool) {
        self.limit_edit_enabled = enabled;
    }

    pub fn set_asusd_version(&mut self, version: Option<String>) {
        self.asusd_version = version;
    }

    /// Whether active curves can be changed while power limits stay on.
    fn limit_edit_available(&self) -> bool {
        self.ppt_enabled
            && self.fan_curves_available
            && self.limit_edit_enabled
            && self.custom_fans == Some(true)
            && check_limit_edit_version(self.asusd_version.as_deref()).is_ok()
    }

    /// Why the setting is on but the fans are still locked, or an empty string.
    fn limit_edit_note(&self) -> String {
        if !self.ppt_enabled || !self.limit_edit_enabled || self.limit_edit_available() {
            return String::new();
        }
        check_limit_edit_version(self.asusd_version.as_deref())
            .err()
            .unwrap_or_else(|| "custom fan curves must be active first".into())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync_hardware(
        &mut self,
        profile: Option<u32>,
        custom_fans: Option<bool>,
        curves: Option<&[FanCurveProfile]>,
        fan_curves_available: bool,
        fan_reset_available: bool,
        ppt_enabled: bool,
        now: Instant,
    ) {
        let profile_changed = profile != self.confirmed_profile;
        self.confirmed_profile = profile;
        self.custom_fans = custom_fans;
        self.fan_curves_available = fan_curves_available;
        self.fan_reset_available = fan_reset_available;
        self.ppt_enabled = ppt_enabled;

        let pair = select_cpu_gpu_curves(curves).map(|(c, g)| (c.clone(), g.clone()));
        if profile_changed || !fan_reset_available || ppt_enabled {
            self.reset_armed_until = None;
        } else {
            self.expire_reset_arm_if_needed(now);
        }

        if let Some(ref next_pair) = pair {
            self.confirmed_curves = Some(next_pair.clone());
        } else if profile_changed {
            self.confirmed_curves = None;
        }

        if self.dirty {
            self.profile_mismatch =
                profile.is_some() && self.draft_profile.is_some() && profile != self.draft_profile;
            if !self.profile_mismatch {
                if let (Some(ref origin), Some(ref latest)) = (&self.origin_baseline, &pair) {
                    self.conflict = !curves_shape_equal(origin, latest);
                }
            }
            return;
        }

        self.profile_mismatch = false;
        self.conflict = false;
        if let (Some(prof), Some(next_pair)) = (profile, pair) {
            self.draft_profile = Some(prof);
            self.origin_baseline = Some(next_pair.clone());
            self.cpu = points_from_curve(&next_pair.0);
            self.gpu = points_from_curve(&next_pair.1);
        }
    }

    pub fn on_apply_succeeded(&mut self, profile: u32, readback: Option<&[FanCurveProfile]>) {
        self.dirty = false;
        self.conflict = false;
        self.profile_mismatch = false;
        self.reset_armed_until = None;
        if let Some((cpu, gpu)) = select_cpu_gpu_curves(readback) {
            let pair = (cpu.clone(), gpu.clone());
            self.confirmed_profile = Some(profile);
            self.confirmed_curves = Some(pair.clone());
            self.custom_fans = Some(cpu.enabled && gpu.enabled);
            self.draft_profile = Some(profile);
            self.origin_baseline = Some(pair.clone());
            self.cpu = points_from_curve(&pair.0);
            self.gpu = points_from_curve(&pair.1);
        }
    }

    pub fn on_reset_succeeded(&mut self, profile: u32, readback: Option<&[FanCurveProfile]>) {
        self.dirty = false;
        self.conflict = false;
        self.profile_mismatch = false;
        self.reset_armed_until = None;
        self.custom_fans = Some(false);
        if let Some((cpu, gpu)) = select_cpu_gpu_curves(readback) {
            let pair = (cpu.clone(), gpu.clone());
            self.confirmed_profile = Some(profile);
            self.confirmed_curves = Some(pair.clone());
            self.draft_profile = Some(profile);
            self.origin_baseline = Some(pair.clone());
            self.cpu = points_from_curve(&pair.0);
            self.gpu = points_from_curve(&pair.1);
        }
    }

    pub fn on_action_failed(&mut self) {
        self.reset_armed_until = None;
    }

    pub fn discard_edits(&mut self) {
        self.dirty = false;
        self.conflict = false;
        self.profile_mismatch = false;
        self.reset_armed_until = None;
        if let (Some(prof), Some(pair)) = (self.confirmed_profile, self.confirmed_curves.clone()) {
            self.draft_profile = Some(prof);
            self.origin_baseline = Some(pair.clone());
            self.cpu = points_from_curve(&pair.0);
            self.gpu = points_from_curve(&pair.1);
        }
    }

    pub fn select_fan(&mut self, fan: FanChannel) {
        self.selected_fan = fan;
    }

    pub fn select_point(&mut self, index: usize) {
        self.selected_point = index.min(7);
    }

    pub fn step_selected_point(&mut self, delta: isize) {
        let next = (self.selected_point as isize + delta).rem_euclid(8) as usize;
        self.selected_point = next;
    }

    pub fn click_plot_at(&mut self, norm_x: f32, norm_y: f32) -> usize {
        let pts = self.active_points();
        let mut best_dist = f32::MAX;
        let mut dists = [0.0f32; 8];
        for (i, p) in pts.iter().enumerate() {
            let dx = temp_to_norm_x(p.temp) - norm_x;
            let dy = pct_to_norm_y(p.percent) - norm_y;
            let d = dx * dx + dy * dy;
            dists[i] = d;
            if d < best_dist {
                best_dist = d;
            }
        }
        let close: Vec<usize> = dists
            .iter()
            .enumerate()
            .filter_map(|(i, &d)| (d <= (best_dist + OVERLAP_RADIUS_SQ)).then_some(i))
            .collect();
        let next = if close.contains(&self.selected_point) && close.len() > 1 {
            let pos = close
                .iter()
                .position(|&i| i == self.selected_point)
                .unwrap_or(0);
            close[(pos + 1) % close.len()]
        } else {
            dists
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.total_cmp(b.1))
                .map_or(0, |(i, _)| i)
        };
        self.selected_point = next;
        next
    }

    pub fn drag_selected_to(&mut self, norm_x: f32, norm_y: f32) {
        if !self.editing_allowed() {
            return;
        }
        let temp = (FAN_TEMP_MIN as f32
            + norm_x.clamp(0.0, 1.0) * ((FAN_TEMP_MAX - FAN_TEMP_MIN) as f32))
            .round() as i32;
        let pct = (100.0 * (1.0 - norm_y.clamp(0.0, 1.0))).round() as i32;
        self.set_point_clamped(self.selected_point, Some(temp), Some(pct));
    }

    pub fn nudge_selected(&mut self, delta_temp: i32, delta_pct: i32) {
        if !self.editing_allowed() {
            return;
        }
        let idx = self.selected_point;
        let cur = &self.active_points()[idx];
        let next_t = (delta_temp != 0).then_some(cur.temp + delta_temp);
        let next_p = (delta_pct != 0).then_some(cur.percent + delta_pct);
        self.set_point_clamped(idx, next_t, next_p);
    }

    pub fn set_selected_numeric(&mut self, temp: Option<i32>, percent: Option<i32>) {
        if !self.editing_allowed() {
            return;
        }
        self.set_point_clamped(self.selected_point, temp, percent);
    }

    fn set_point_clamped(&mut self, idx: usize, temp: Option<i32>, percent: Option<i32>) {
        let arr = match self.selected_fan {
            FanChannel::Cpu => &mut self.cpu,
            FanChannel::Gpu => &mut self.gpu,
        };
        if let Some(t) = temp {
            let lo = if idx == 0 {
                FAN_TEMP_MIN
            } else {
                arr[idx - 1].temp
            };
            let hi = if idx == 7 {
                FAN_TEMP_MAX
            } else {
                arr[idx + 1].temp
            };
            let clamped = t.clamp(lo.min(hi), lo.max(hi));
            arr[idx].temp = clamped;
        }
        if let Some(p) = percent {
            let lo = if idx == 0 {
                FAN_PCT_MIN
            } else {
                arr[idx - 1].percent
            };
            let hi = if idx == 7 {
                FAN_PCT_MAX
            } else {
                arr[idx + 1].percent
            };
            let clamped = p.clamp(lo.min(hi), lo.max(hi));
            if clamped != arr[idx].percent {
                arr[idx].percent = clamped;
                arr[idx].pwm_edited = true;
                arr[idx].raw_pwm = Some(controls::percent_to_pwm(clamped));
            }
        }
        self.recompute_dirty();
    }

    fn recompute_dirty(&mut self) {
        let Some((ref cpu_base, ref gpu_base)) = self.confirmed_curves else {
            self.dirty = true;
            return;
        };
        let differs = |draft: &[FanPointDraft; 8], base: &FanCurveProfile| {
            draft.iter().enumerate().any(|(i, pt)| {
                pt.temp != i32::from(base.temp[i]) || pt.effective_pwm() != base.pwm[i]
            })
        };
        self.dirty = differs(&self.cpu, cpu_base) || differs(&self.gpu, gpu_base);
        if !self.dirty {
            self.conflict = false;
            self.profile_mismatch = false;
        }
    }

    pub fn arm_or_confirm_reset(&mut self, now: Instant) -> bool {
        if !self.fan_curves_available || !self.fan_reset_available || self.ppt_enabled {
            self.reset_armed_until = None;
            return false;
        }
        if self
            .reset_armed_until
            .is_some_and(|deadline| now <= deadline)
        {
            self.reset_armed_until = None;
            return true;
        }
        self.reset_armed_until = Some(now + RESET_ARM_WINDOW);
        false
    }

    pub fn disarm_reset(&mut self) {
        self.reset_armed_until = None;
    }

    fn expire_reset_arm_if_needed(&mut self, now: Instant) {
        if self
            .reset_armed_until
            .is_some_and(|deadline| now > deadline)
        {
            self.reset_armed_until = None;
        }
    }

    pub fn is_reset_armed(&self, now: Instant) -> bool {
        self.reset_armed_until
            .is_some_and(|deadline| now <= deadline)
    }

    fn editing_allowed(&self) -> bool {
        self.fan_curves_available && (!self.ppt_enabled || self.limit_edit_available())
    }

    pub fn can_apply(&self) -> bool {
        self.editing_allowed()
            && self.dirty
            && !self.profile_mismatch
            && self.confirmed_curves.is_some()
            && self.confirmed_profile.is_some()
    }

    pub fn confirmed_mode_status(&self) -> FanModeStatus {
        match self.custom_fans {
            None => FanModeStatus::Unknown,
            Some(false) => FanModeStatus::BiosAutomatic,
            Some(true) => match &self.confirmed_curves {
                Some((cpu, gpu))
                    if match_named_fan_preset(&[cpu.clone(), gpu.clone()]).is_some() =>
                {
                    FanModeStatus::CustomCurves
                }
                Some((cpu, gpu))
                    if is_responsive_fan_curve(cpu) && is_responsive_fan_curve(gpu) =>
                {
                    FanModeStatus::ResponsivePreset
                }
                _ => FanModeStatus::CustomCurves,
            },
        }
    }

    pub fn draft_profile_label(&self) -> String {
        self.draft_profile
            .and_then(Profile::from_u32)
            .map_or_else(|| "Previous profile".into(), |p| p.as_str().into())
    }

    pub fn build_edits(
        &self,
        active_profile: u32,
    ) -> Result<(Vec<FanCurveProfile>, Vec<FanCurveEdit>), String> {
        if self.ppt_enabled && !self.limit_edit_available() {
            return Err("Restore Default CPU Power Tuning before editing custom fan curves".into());
        }
        let Some((ref cpu_base, ref gpu_base)) = self.confirmed_curves else {
            return Err("Refresh fan curves for the active profile before applying".into());
        };
        if self.confirmed_profile != Some(active_profile)
            || (self.dirty && self.draft_profile != Some(active_profile))
        {
            return Err(format!(
                "Draft belongs to {}; switch back or discard before applying",
                self.draft_profile_label()
            ));
        }

        let validate = |pts: &[FanPointDraft; 8], name: &str| -> Result<(), String> {
            let t: Vec<i32> = pts.iter().map(|p| p.temp).collect();
            let p: Vec<i32> = pts.iter().map(|p| p.percent).collect();
            controls::parse_fan_curve_points(&t, &p)
                .map(|_| ())
                .map_err(|e| format!("{name} curve invalid: {e}"))
        };
        validate(&self.cpu, "CPU")?;
        validate(&self.gpu, "GPU")?;

        let make_edit = |name: &str, pts: &[FanPointDraft; 8], base: &FanCurveProfile| {
            let mut changes = [(None, None); 8];
            let mut any = false;
            for i in 0..8 {
                let target_t = pts[i].temp as u8;
                if target_t != base.temp[i] {
                    changes[i].0 = Some(target_t);
                    any = true;
                }
                let target_pwm = pts[i].effective_pwm();
                if target_pwm != base.pwm[i] {
                    changes[i].1 = Some(target_pwm);
                    any = true;
                }
            }
            any.then(|| FanCurveEdit {
                fan_name: name.into(),
                points: changes,
            })
        };

        let edits: Vec<FanCurveEdit> = [
            make_edit("CPU", &self.cpu, cpu_base),
            make_edit("GPU", &self.gpu, gpu_base),
        ]
        .into_iter()
        .flatten()
        .collect();

        Ok((vec![cpu_base.clone(), gpu_base.clone()], edits))
    }

    pub fn active_points(&self) -> &[FanPointDraft; 8] {
        match self.selected_fan {
            FanChannel::Cpu => &self.cpu,
            FanChannel::Gpu => &self.gpu,
        }
    }

    #[cfg(test)]
    pub fn point_at(&self, fan: FanChannel, idx: usize) -> &FanPointDraft {
        match fan {
            FanChannel::Cpu => &self.cpu[idx.min(7)],
            FanChannel::Gpu => &self.gpu[idx.min(7)],
        }
    }

    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[cfg(test)]
    pub fn has_conflict(&self) -> bool {
        self.conflict
    }

    #[cfg(test)]
    pub fn has_profile_mismatch(&self) -> bool {
        self.profile_mismatch
    }

    #[cfg(test)]
    pub fn selected_fan(&self) -> FanChannel {
        self.selected_fan
    }

    #[cfg(test)]
    pub fn selected_point(&self) -> usize {
        self.selected_point
    }

    pub fn push_to_ui(&self, app: &AppWindow, now: Instant) {
        let mode = self.confirmed_mode_status();
        app.set_fan_mode_label(mode.title().into());
        app.set_fans(mode.subtitle().into());

        let sel = self.selected_fan;
        let pts = self.active_points();
        let temps: Vec<i32> = pts.iter().map(|p| p.temp).collect();
        let pwms: Vec<i32> = pts.iter().map(|p| p.percent).collect();
        let norm_xs: Vec<f32> = pts.iter().map(|p| temp_to_norm_x(p.temp)).collect();
        let norm_ys: Vec<f32> = pts.iter().map(|p| pct_to_norm_y(p.percent)).collect();
        let draft_coords: [(f32, f32); 8] = std::array::from_fn(|i| (norm_xs[i], norm_ys[i]));
        let draft_path = svg_polyline(draft_coords, false);
        let draft_fill = svg_polyline(draft_coords, true);

        let base_path = match &self.confirmed_curves {
            Some((cpu_b, gpu_b)) => {
                let base = match sel {
                    FanChannel::Cpu => cpu_b,
                    FanChannel::Gpu => gpu_b,
                };
                let coords: [(f32, f32); 8] = std::array::from_fn(|i| {
                    (
                        temp_to_norm_x(i32::from(base.temp[i])),
                        pct_to_norm_y(controls::pwm_to_percent(base.pwm[i])),
                    )
                });
                svg_dashed_polyline(coords)
            }
            None => String::new(),
        };

        let labels: Vec<String> = (1..=8).map(|n| format!("P{n}")).collect();
        update_str_model_if_changed(app.get_fan_point_labels(), &labels, |m| {
            app.set_fan_point_labels(m)
        });

        app.set_fan_editor_selected_fan(sel.as_index());
        app.set_fan_editor_selected_point(self.selected_point as i32);
        app.set_fan_editor_temps(ModelRc::new(VecModel::from(temps)));
        app.set_fan_editor_pwms(ModelRc::new(VecModel::from(pwms)));
        app.set_fan_editor_norm_xs(ModelRc::new(VecModel::from(norm_xs)));
        app.set_fan_editor_norm_ys(ModelRc::new(VecModel::from(norm_ys)));
        app.set_fan_editor_draft_path(draft_path.into());
        app.set_fan_editor_draft_fill_path(draft_fill.into());
        app.set_fan_editor_baseline_path(base_path.into());
        app.set_fan_editor_dirty(self.dirty);
        app.set_fan_editor_can_apply(self.can_apply());
        app.set_fan_editor_profile_mismatch(self.profile_mismatch);
        app.set_fan_editor_draft_profile_name(self.draft_profile_label().into());
        app.set_fan_editor_conflict(self.conflict);
        app.set_fan_editor_reset_armed(self.is_reset_armed(now));
        app.set_fan_limit_edit_available(self.limit_edit_available());
        app.set_fan_limit_edit_note(self.limit_edit_note().into());

        let idx = self.selected_point;
        let pt = &pts[idx];
        let lo_t = if idx == 0 {
            FAN_TEMP_MIN
        } else {
            pts[idx - 1].temp
        };
        let hi_t = if idx == 7 {
            FAN_TEMP_MAX
        } else {
            pts[idx + 1].temp
        };
        let lo_p = if idx == 0 {
            FAN_PCT_MIN
        } else {
            pts[idx - 1].percent
        };
        let hi_p = if idx == 7 {
            FAN_PCT_MAX
        } else {
            pts[idx + 1].percent
        };
        app.set_fan_editor_point_temp(pt.temp);
        app.set_fan_editor_point_pwm(pt.percent);
        app.set_fan_editor_temp_can_dec(pt.temp > lo_t);
        app.set_fan_editor_temp_can_inc(pt.temp < hi_t);
        app.set_fan_editor_pwm_can_dec(pt.percent > lo_p);
        app.set_fan_editor_pwm_can_inc(pt.percent < hi_p);

        // Keep legacy curve array properties synchronized with draft values for diagnostics/tests.
        let cpu_t: Vec<i32> = self.cpu.iter().map(|p| p.temp).collect();
        let cpu_p: Vec<i32> = self.cpu.iter().map(|p| p.percent).collect();
        let gpu_t: Vec<i32> = self.gpu.iter().map(|p| p.temp).collect();
        let gpu_p: Vec<i32> = self.gpu.iter().map(|p| p.percent).collect();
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pair(enabled: bool) -> Vec<FanCurveProfile> {
        vec![
            FanCurveProfile {
                fan_name: "CPU".into(),
                temp: [40, 48, 56, 64, 72, 80, 88, 96],
                pwm: [10, 22, 40, 65, 95, 135, 185, 240],
                enabled,
            },
            FanCurveProfile {
                fan_name: "GPU".into(),
                temp: [42, 50, 58, 66, 74, 82, 90, 98],
                pwm: [12, 22, 42, 68, 98, 138, 188, 244],
                enabled,
            },
        ]
    }

    #[test]
    fn untouched_pwm_byte_22_is_preserved_across_temp_and_other_point_edits() {
        let mut model = FanEditorModel::default();
        let now = Instant::now();
        let pair = sample_pair(false);
        model.sync_hardware(Some(0), Some(false), Some(&pair), true, true, false, now);

        // Select point 1 (raw PWM = 22) and nudge ONLY temperature, then edit point 4 duty.
        model.select_point(1);
        model.nudge_selected(1, 0);
        model.select_fan(FanChannel::Gpu);
        assert_eq!(model.selected_fan(), FanChannel::Gpu);
        assert_eq!(model.selected_point(), 1);
        model.select_fan(FanChannel::Cpu);
        model.select_point(4);
        model.nudge_selected(0, 5);
        assert!(model.is_dirty());

        let (_, edits) = model.build_edits(0).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].fan_name, "CPU");
        // Temp changed at point 1, PWM untouched so byte 22 stays None!
        assert_eq!(edits[0].points[1], (Some(49), None));
        assert_eq!(edits[0].points[4].0, None);
        assert!(edits[0].points[4].1.is_some());
    }

    #[test]
    fn drag_and_keyboard_respect_bounds_and_disambiguate_overlapping_points() {
        let mut model = FanEditorModel::default();
        let now = Instant::now();
        let mut pair = sample_pair(false);
        // Make points 2 and 3 overlap at exact same coordinates (56°C, ~25%).
        pair[0].temp[3] = 56;
        pair[0].pwm[3] = 64;
        pair[0].pwm[2] = 64;
        model.sync_hardware(Some(0), Some(false), Some(&pair), true, true, false, now);

        let nx = temp_to_norm_x(56);
        let ny = pct_to_norm_y(controls::pwm_to_percent(64));
        let first = model.click_plot_at(nx, ny);
        let second = model.click_plot_at(nx, ny);
        assert_ne!(first, second);
        assert!([2usize, 3usize].contains(&first));
        assert!([2usize, 3usize].contains(&second));

        // Keyboard boundary check: point 0 clamped at 20°C and 0% without underflowing.
        model.select_point(0);
        model.drag_selected_to(0.0, 1.0);
        model.nudge_selected(-10, -10);
        assert_eq!(model.point_at(FanChannel::Cpu, 0).temp, FAN_TEMP_MIN);
        assert_eq!(model.point_at(FanChannel::Cpu, 0).percent, FAN_PCT_MIN);

        // Point 7 clamped at 110°C and 100%.
        model.select_point(7);
        model.drag_selected_to(1.0, 0.0);
        model.nudge_selected(10, 10);
        assert_eq!(model.point_at(FanChannel::Cpu, 7).temp, FAN_TEMP_MAX);
        assert_eq!(model.point_at(FanChannel::Cpu, 7).percent, FAN_PCT_MAX);
    }

    #[test]
    fn profile_switch_conflict_and_failed_apply_preserve_draft() {
        let mut model = FanEditorModel::default();
        let t0 = Instant::now();
        let pair0 = sample_pair(false);
        model.sync_hardware(Some(0), Some(false), Some(&pair0), true, true, false, t0);

        model.select_point(3);
        model.nudge_selected(0, 10);
        assert!(model.is_dirty());
        assert!(model.can_apply());
        let expected_pct = model.point_at(FanChannel::Cpu, 3).percent;

        // Switching active profile externally to Performance preserves draft, names Balanced, and blocks Apply.
        let pair1 = sample_pair(false);
        model.sync_hardware(Some(1), Some(false), Some(&pair1), true, true, false, t0);
        assert!(model.is_dirty());
        assert!(model.has_profile_mismatch());
        assert!(!model.can_apply());
        assert_eq!(model.draft_profile_label(), "Balanced");
        assert_eq!(model.point_at(FanChannel::Cpu, 3).percent, expected_pct);
        assert!(model.build_edits(1).is_err());

        // Switching back to Balanced clears mismatch cleanly.
        model.sync_hardware(Some(0), Some(false), Some(&pair0), true, true, false, t0);
        assert!(!model.has_profile_mismatch());
        assert!(model.can_apply());

        // Another tool updates point 5 in Balanced while user draft is active -> conflict flagged, draft kept.
        let mut modified = sample_pair(true);
        modified[0].pwm[5] = 175;
        model.sync_hardware(Some(0), Some(true), Some(&modified), true, true, false, t0);
        assert!(model.has_conflict());
        assert!(model.is_dirty());
        assert_eq!(model.point_at(FanChannel::Cpu, 3).percent, expected_pct);

        // Failed Apply/Reset preserves draft and updates confirmed state independently.
        model.on_action_failed();
        assert!(model.is_dirty());
        assert_eq!(model.point_at(FanChannel::Cpu, 3).percent, expected_pct);

        // Confirmed Apply clears dirty & conflict.
        model.on_apply_succeeded(0, Some(&modified));
        assert!(!model.is_dirty());
        assert!(!model.has_conflict());
        assert_eq!(model.confirmed_mode_status(), FanModeStatus::CustomCurves);
    }

    #[test]
    fn reset_requires_two_step_arming_within_window() {
        let mut model = FanEditorModel::default();
        let t0 = Instant::now();
        let pair = sample_pair(true);
        model.sync_hardware(Some(0), Some(true), Some(&pair), true, true, false, t0);

        assert!(!model.arm_or_confirm_reset(t0));
        assert!(model.is_reset_armed(t0 + Duration::from_secs(2)));
        // Past 4s window -> expires and re-arms instead of firing.
        let expired = t0 + Duration::from_secs(5);
        assert!(!model.arm_or_confirm_reset(expired));
        assert!(model.is_reset_armed(expired));
        // Second click within deadline confirms!
        assert!(model.arm_or_confirm_reset(expired + Duration::from_secs(1)));
        assert!(!model.is_reset_armed(expired + Duration::from_secs(1)));
    }

    #[test]
    fn power_limits_lock_the_editor_unless_the_setting_and_version_allow_edits() {
        let pair = sample_pair(true);
        let model = |setting: bool, version: Option<&str>, custom: bool| {
            let mut model = FanEditorModel::default();
            model.set_limit_edit(setting);
            model.set_asusd_version(version.map(String::from));
            model.sync_hardware(
                Some(0),
                Some(custom),
                Some(&pair),
                true,
                true,
                true,
                Instant::now(),
            );
            model.nudge_selected(0, 5);
            model
        };
        for (setting, version, custom, note) in [
            (false, Some("6.5.0"), true, ""),
            (true, Some("6.3.7"), true, "this is 6.3.7"),
            (true, None, true, "did not report"),
            (true, Some("garbage"), true, "not readable"),
            (true, Some("6.5.0"), false, "must be active"),
        ] {
            let locked = model(setting, version, custom);
            assert!(!locked.is_dirty());
            assert!(!locked.can_apply());
            assert!(locked.build_edits(0).is_err());
            assert_eq!(locked.limit_edit_note().is_empty(), note.is_empty());
            assert!(locked.limit_edit_note().contains(note));
        }

        let mut open = model(true, Some("6.3.8"), true);
        assert!(open.can_apply());
        assert_eq!(open.build_edits(0).unwrap().1.len(), 1);
        assert_eq!(open.limit_edit_note(), "");
        // Restoring firmware curves rewrites the profile, so it stays locked.
        let now = Instant::now();
        assert!(!open.arm_or_confirm_reset(now));
        assert!(!open.arm_or_confirm_reset(now));
    }

    #[test]
    fn named_heavy_dev_preset_is_classified_as_custom_not_responsive_preset() {
        let mut model = FanEditorModel::default();
        let curves = zervelith_core::FanPresetKind::HeavyDev.curves(true);
        model.sync_hardware(
            Some(0),
            Some(true),
            Some(&curves),
            true,
            true,
            false,
            Instant::now(),
        );
        assert_eq!(model.confirmed_mode_status(), FanModeStatus::CustomCurves);
    }
}
