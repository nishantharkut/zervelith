use ddcci_linux::MonitorHint;
use zbus::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    Normal = 0,
    Rotate90 = 1,
    Rotate180 = 2,
    Rotate270 = 3,
}

impl Orientation {
    pub fn from_id(id: i32) -> Option<Self> {
        match id {
            0 => Some(Self::Normal),
            1 => Some(Self::Rotate90),
            2 => Some(Self::Rotate180),
            3 => Some(Self::Rotate270),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TopologyMode {
    pub id: String,
    pub width: i32,
    pub height: i32,
    pub refresh_hz: f64,
}

/// Outcome of applying a compositor topology or refresh/orientation change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayApplyStatus {
    Applied,
    PendingConfirmation { detail: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TopologyMonitor {
    pub connector: String,
    pub drm_device: Option<String>,
    pub display_name: String,
    pub is_builtin: bool,
    pub hint: MonitorHint,
    pub orientation: Option<Orientation>,
    pub mirror_group: Vec<String>,
    pub current_hz: Option<i32>,
    pub low_hz: Option<i32>,
    pub mid_hz: Option<i32>,
    pub high_hz: Option<i32>,
    pub current_mode_id: Option<String>,
    pub current_width: i32,
    pub current_height: i32,
    pub refresh_modes: Vec<TopologyMode>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TopologySnapshot {
    pub backend_name: &'static str,
    pub supports_refresh_switch: bool,
    pub supports_rotation: bool,
    pub mirrored: bool,
    pub builtin: Option<TopologyMonitor>,
    pub externals: Vec<TopologyMonitor>,
}

impl TopologySnapshot {
    pub fn primary_external(&self) -> Option<&TopologyMonitor> {
        self.externals.first()
    }
}

pub trait TopologyBackend {
    fn backend_name(&self) -> &'static str;
    fn snapshot(&self) -> Result<TopologySnapshot>;
    fn set_refresh_rate(
        &self,
        connector: Option<&str>,
        builtin: bool,
        selected_hz: i32,
    ) -> Result<DisplayApplyStatus>;
    fn set_mode_by_id(
        &self,
        _connector: Option<&str>,
        _builtin: bool,
        _mode_id: &str,
    ) -> Result<DisplayApplyStatus> {
        Err(zbus::Error::Failure(
            "Explicit mode ID selection is unavailable on this backend".into(),
        ))
    }
    fn set_orientation(
        &self,
        connector: Option<&str>,
        orientation: Orientation,
    ) -> Result<DisplayApplyStatus>;
}

pub fn is_builtin_connector_name(connector: &str) -> bool {
    let lower = connector.to_ascii_lowercase();
    lower.starts_with("edp-") || lower.starts_with("lvds-") || lower == "edp"
}

/// Computes sorted refresh choices at the active `(width, height)` resolution, retaining distinct backend mode IDs while extracting `(low, mid, high)` tiers.
pub fn compute_refresh_tiers(
    modes: Vec<TopologyMode>,
    active_width: i32,
    active_height: i32,
) -> (Option<i32>, Option<i32>, Option<i32>, Vec<TopologyMode>) {
    let mut matching: Vec<TopologyMode> = modes
        .into_iter()
        .filter(|m| {
            m.width == active_width
                && m.height == active_height
                && m.refresh_hz.is_finite()
                && m.refresh_hz > 0.0
        })
        .collect();
    matching.sort_by(|a, b| a.refresh_hz.total_cmp(&b.refresh_hz));
    let mut seen_ids = std::collections::HashSet::new();
    matching.retain(|m| seen_ids.insert(m.id.clone()));

    let mut rounded: Vec<i32> = matching
        .iter()
        .map(|m| m.refresh_hz.round() as i32)
        .collect();
    rounded.dedup();
    if rounded.len() < 2 {
        return (None, None, None, matching);
    }
    let low = rounded[0];
    let high = rounded[rounded.len() - 1];
    if low == high {
        return (None, None, None, matching);
    }
    let mid = if rounded.len() >= 3 {
        Some(rounded[rounded.len() / 2])
    } else {
        None
    };
    (Some(low), mid, Some(high), matching)
}

pub fn format_display_name(
    connector: &str,
    raw_name: Option<&str>,
    vendor: &str,
    model: &str,
    is_builtin: bool,
) -> String {
    if is_builtin {
        return format!("Built-in ({connector})");
    }
    if let Some(raw) = raw_name {
        let cleaned = raw.replace('"', "").trim().to_string();
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    let fallback = format!("{vendor} {model}").trim().to_string();
    if fallback.is_empty() {
        connector.to_string()
    } else {
        fallback
    }
}
