use std::collections::HashMap;

use ddcci_linux::MonitorHint;
use zbus::blocking::{Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::zvariant::OwnedValue;
use zbus::{Error, Result};

use super::topology::{
    format_display_name, is_builtin_connector_name, DisplayApplyStatus, Orientation,
    TopologyBackend, TopologyMode, TopologyMonitor, TopologySnapshot,
};

const MUTTER: &str = "org.gnome.Mutter.DisplayConfig";
const PATH: &str = "/org/gnome/Mutter/DisplayConfig";

type Properties = HashMap<String, OwnedValue>;
pub type MonitorId = (String, String, String, String);
pub type Mode = (String, i32, i32, f64, f64, Vec<f64>, Properties);
pub type Monitor = (MonitorId, Vec<Mode>, Properties);
pub type Logical = (i32, i32, f64, u32, bool, Vec<MonitorId>, Properties);
pub type CurrentState = (u32, Vec<Monitor>, Vec<Logical>, Properties);
type MonitorRequest<'a> = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<(&'a str, &'a str, Properties)>,
);

pub struct MutterBackend<'a>(pub &'a Connection);

impl<'a> MutterBackend<'a> {
    pub fn is_available(&self) -> bool {
        self.proxy()
            .and_then(|p| p.call::<_, _, CurrentState>("GetCurrentState", &()))
            .is_ok()
    }

    pub fn read_backlight_panel(&self) -> Option<BuiltinPanelReading> {
        let proxy = self.proxy().ok()?;
        let panel = read_panel(&proxy).ok()?;
        let span = (panel.max - panel.min).max(1) as f64;
        let pct = (((panel.value - panel.min) as f64 / span) * 100.0).round() as i32;
        Some(BuiltinPanelReading {
            serial: panel.serial,
            connector: panel.connector,
            min: panel.min,
            max: panel.max,
            raw: panel.value,
            percent: pct.clamp(0, 100),
        })
    }

    pub fn read_builtin_brightness(&self) -> Option<i32> {
        self.read_backlight_panel().map(|p| p.percent)
    }

    pub fn set_builtin_brightness_for_connector(
        &self,
        expected_connector: &str,
        percent: i32,
    ) -> Result<()> {
        let proxy = self.proxy()?;
        let panel = read_panel(&proxy)?;
        if !panel.connector.eq_ignore_ascii_case(expected_connector) {
            return Err(Error::Failure(format!(
                "Built-in panel changed from '{}' to '{}' before write",
                expected_connector, panel.connector
            )));
        }
        let value = panel.min
            + (((panel.max - panel.min) as f64) * f64::from(percent) / 100.0).round() as i32;
        if value != panel.value {
            proxy.call::<_, _, ()>("SetBacklight", &(panel.serial, &panel.connector, value))?;
        }
        let confirmed = read_panel(&proxy)?;
        if confirmed.connector != panel.connector || confirmed.value != value {
            return Err(Error::Failure(
                "Laptop brightness readback did not match".into(),
            ));
        }
        Ok(())
    }

    fn proxy(&self) -> Result<Proxy<'a>> {
        zbus::blocking::proxy::Builder::new(self.0)
            .destination(MUTTER)?
            .path(PATH)?
            .interface(MUTTER)?
            .cache_properties(CacheProperties::No)
            .build()
    }
}

impl TopologyBackend for MutterBackend<'_> {
    fn backend_name(&self) -> &'static str {
        "GNOME Mutter"
    }

    fn snapshot(&self) -> Result<TopologySnapshot> {
        let proxy = self.proxy()?;
        let state: CurrentState = proxy.call("GetCurrentState", &())?;
        Ok(topology_from_mutter_state(&state))
    }

    fn set_refresh_rate(
        &self,
        connector: Option<&str>,
        builtin: bool,
        selected_hz: i32,
    ) -> Result<DisplayApplyStatus> {
        let proxy = self.proxy()?;
        if !proxy.get_property::<bool>("ApplyMonitorsConfigAllowed")? {
            return Err(Error::Failure(
                "GNOME does not allow refresh rate changes".into(),
            ));
        }
        let state: CurrentState = proxy.call("GetCurrentState", &())?;
        let dual = dual_plan(&state);
        if dual.mirrored {
            return Err(Error::Failure(
                "Refresh selection is unavailable while displays are mirrored".into(),
            ));
        }
        let target = match (connector, builtin) {
            (Some(conn), false) => find_external_target(&dual, conn)?,
            (None, true) => dual
                .builtin
                .as_ref()
                .ok_or_else(|| Error::Failure("Built-in laptop display is not active".into()))?,
            _ => dual
                .external
                .as_ref()
                .or(dual.builtin.as_ref())
                .ok_or_else(|| Error::Failure("No active display found".into()))?,
        };
        let mode = select_refresh_mode(target, selected_hz)?;
        if target.current.is_some_and(|c| c.0 == mode.0) {
            return Ok(DisplayApplyStatus::Applied);
        }
        apply_mutter_change(
            &proxy,
            &state,
            &target.connector,
            Some(mode.0.as_str()),
            None,
        )
    }

    fn set_mode_by_id(
        &self,
        connector: Option<&str>,
        builtin: bool,
        mode_id: &str,
    ) -> Result<DisplayApplyStatus> {
        let proxy = self.proxy()?;
        if !proxy.get_property::<bool>("ApplyMonitorsConfigAllowed")? {
            return Err(Error::Failure(
                "GNOME does not allow display mode changes".into(),
            ));
        }
        let state: CurrentState = proxy.call("GetCurrentState", &())?;
        let dual = dual_plan(&state);
        let target = match (connector, builtin) {
            (Some(conn), false) => find_external_target(&dual, conn)?,
            (None, true) => dual
                .builtin
                .as_ref()
                .ok_or_else(|| Error::Failure("Built-in laptop display is not active".into()))?,
            _ => dual
                .external
                .as_ref()
                .or(dual.builtin.as_ref())
                .ok_or_else(|| Error::Failure("No active display found".into()))?,
        };
        if !target.choices.iter().any(|m| m.0 == mode_id) {
            return Err(Error::Failure(
                "Requested mode ID is unavailable in GNOME".into(),
            ));
        }
        if target.mirror_group.len() > 1 {
            return Err(Error::Failure(
                "Display mode selection is unavailable for a mirrored output".into(),
            ));
        }
        if target.current.is_some_and(|c| c.0 == mode_id) {
            return Ok(DisplayApplyStatus::Applied);
        }
        apply_mutter_change(&proxy, &state, &target.connector, Some(mode_id), None)
    }

    fn set_orientation(
        &self,
        connector: Option<&str>,
        orientation: Orientation,
    ) -> Result<DisplayApplyStatus> {
        let proxy = self.proxy()?;
        if !proxy.get_property::<bool>("ApplyMonitorsConfigAllowed")? {
            return Err(Error::Failure(
                "GNOME does not allow display rotation right now".into(),
            ));
        }
        let state: CurrentState = proxy.call("GetCurrentState", &())?;
        let dual = dual_plan(&state);
        let target = find_rotation_target(&dual, connector)?;
        if target.mirror_group.len() > 1 {
            return Err(Error::Failure(
                "Separate mirrored displays before rotating this output".into(),
            ));
        }
        if target.orientation == Some(orientation) {
            return Ok(DisplayApplyStatus::Applied);
        }
        apply_mutter_change(
            &proxy,
            &state,
            &target.connector,
            None,
            Some(orientation as u32),
        )
    }
}

pub struct BuiltinPanelReading {
    pub serial: u32,
    pub connector: String,
    pub min: i32,
    pub max: i32,
    pub raw: i32,
    pub percent: i32,
}

struct Panel {
    serial: u32,
    connector: String,
    min: i32,
    max: i32,
    value: i32,
}

fn read_panel(proxy: &Proxy<'_>) -> Result<Panel> {
    let (serial, panels): (u32, Vec<HashMap<String, OwnedValue>>) =
        proxy.get_property("Backlight")?;
    let mut internal = panels.iter().filter_map(|properties| {
        let connector = <&str>::try_from(properties.get("connector")?).ok()?;
        if !is_builtin_connector_name(connector) {
            return None;
        }
        let active = bool::try_from(properties.get("active")?).ok()?;
        let min = i32::try_from(properties.get("min")?).ok()?;
        let max = i32::try_from(properties.get("max")?).ok()?;
        let value = i32::try_from(properties.get("value")?).ok()?;
        (active && min >= 0 && max > min && (min..=max).contains(&value)).then(|| Panel {
            serial,
            connector: connector.into(),
            min,
            max,
            value,
        })
    });
    let panel = internal
        .next()
        .ok_or_else(|| Error::Failure("GNOME reports no active laptop backlight".into()))?;
    if internal.next().is_some() {
        return Err(Error::Failure(
            "More than one active laptop backlight".into(),
        ));
    }
    Ok(panel)
}

#[derive(Clone)]
pub(crate) struct DisplayTarget<'a> {
    pub connector: String,
    pub display_name: String,
    pub hint: MonitorHint,
    pub is_builtin: bool,
    pub orientation: Option<Orientation>,
    pub mirror_group: Vec<String>,
    pub current: Option<&'a Mode>,
    pub low: Option<&'a Mode>,
    pub mid: Option<&'a Mode>,
    pub high: Option<&'a Mode>,
    pub choices: Vec<&'a Mode>,
}

pub(crate) struct DualPlan<'a> {
    pub mirrored: bool,
    pub builtin: Option<DisplayTarget<'a>>,
    pub external: Option<DisplayTarget<'a>>,
    pub externals: Vec<DisplayTarget<'a>>,
}

pub(crate) fn topology_from_mutter_state(state: &CurrentState) -> TopologySnapshot {
    let dual = dual_plan(state);
    let to_monitor = |t: &DisplayTarget<'_>| TopologyMonitor {
        connector: t.connector.clone(),
        drm_device: None,
        display_name: t.display_name.clone(),
        is_builtin: t.is_builtin,
        hint: t.hint.clone(),
        orientation: t.orientation,
        mirror_group: t.mirror_group.clone(),
        current_hz: t.current.map(hz),
        low_hz: t.low.map(hz),
        mid_hz: t.mid.map(hz),
        high_hz: t.high.map(hz),
        current_mode_id: t.current.map(|m| m.0.clone()),
        current_width: t.current.map_or(0, |m| m.1),
        current_height: t.current.map_or(0, |m| m.2),
        refresh_modes: t
            .choices
            .iter()
            .map(|m| TopologyMode {
                id: m.0.clone(),
                width: m.1,
                height: m.2,
                refresh_hz: m.3,
            })
            .collect(),
    };
    TopologySnapshot {
        backend_name: "GNOME Mutter",
        supports_refresh_switch: true,
        supports_rotation: true,
        mirrored: dual.mirrored,
        builtin: dual.builtin.as_ref().map(to_monitor),
        externals: dual.externals.iter().map(to_monitor).collect(),
    }
}

pub(crate) fn dual_plan(state: &CurrentState) -> DualPlan<'_> {
    let (_, monitors, logical, _) = state;
    let mirrored = logical.iter().any(|pos| pos.5.len() > 1);
    let mut builtin: Option<DisplayTarget<'_>> = None;
    let mut externals: Vec<DisplayTarget<'_>> = Vec::new();

    for pos in logical {
        for monitor_id in &pos.5 {
            let Some((_, modes, panel)) = monitors.iter().find(|m| &m.0 == monitor_id) else {
                continue;
            };
            let is_builtin = is_set(panel, "is-builtin");
            let current = modes.iter().find(|mode| is_set(&mode.6, "is-current"));
            let (low, mid, high, choices) = if let Some(curr) =
                current.filter(|c| !c.0.ends_with("+vrr") && !is_set(&c.6, "is-interlaced"))
            {
                let mut filtered: Vec<&Mode> = modes
                    .iter()
                    .filter(|mode| {
                        mode.1 == curr.1
                            && mode.2 == curr.2
                            && !mode.0.ends_with("+vrr")
                            && !is_set(&mode.6, "is-interlaced")
                            && mode.3.is_finite()
                            && mode.3 > 0.0
                            && mode.5.iter().any(|scale| (scale - pos.2).abs() < 0.001)
                    })
                    .collect();
                filtered.sort_by(|a, b| a.3.total_cmp(&b.3));
                let mut seen_ids = std::collections::HashSet::new();
                filtered.retain(|m| seen_ids.insert(m.0.clone()));
                let mut distinct_hz: Vec<i32> = filtered.iter().map(|m| hz(m)).collect();
                distinct_hz.dedup();
                if distinct_hz.len() >= 2 && distinct_hz[0] != distinct_hz[distinct_hz.len() - 1] {
                    let l = filtered.first().copied();
                    let h = filtered.last().copied();
                    let mid_hz = distinct_hz.get(distinct_hz.len() / 2).copied();
                    let m = if distinct_hz.len() >= 3 {
                        mid_hz.and_then(|target| filtered.iter().copied().find(|m| hz(m) == target))
                    } else {
                        None
                    };
                    (l, m, h, filtered)
                } else {
                    (None, None, None, filtered)
                }
            } else {
                (None, None, None, Vec::new())
            };

            let raw_name = panel
                .get("display-name")
                .and_then(|v| <&str>::try_from(v).ok());
            let mirror_group: Vec<String> = if pos.5.len() > 1 {
                pos.5.iter().map(|id| id.0.clone()).collect()
            } else {
                Vec::new()
            };
            let target = DisplayTarget {
                connector: monitor_id.0.clone(),
                display_name: format_display_name(
                    &monitor_id.0,
                    raw_name,
                    &monitor_id.1,
                    &monitor_id.2,
                    is_builtin,
                ),
                hint: MonitorHint {
                    vendor: monitor_id.1.clone(),
                    model: monitor_id.2.clone(),
                    serial: monitor_id.3.clone(),
                    product_code: 0,
                    serial_binary: 0,
                },
                is_builtin,
                orientation: Orientation::from_id(pos.3 as i32),
                mirror_group,
                current,
                low,
                mid,
                high,
                choices,
            };

            if is_builtin && builtin.is_none() {
                builtin = Some(target);
            } else if !is_builtin && !externals.iter().any(|e| e.connector == target.connector) {
                externals.push(target);
            }
        }
    }

    let external = externals.first().cloned();
    DualPlan {
        mirrored,
        builtin,
        external,
        externals,
    }
}

fn find_external_target<'a>(
    dual: &'a DualPlan<'a>,
    connector: &str,
) -> Result<&'a DisplayTarget<'a>> {
    dual.externals
        .iter()
        .find(|t| t.connector == connector)
        .or_else(|| {
            dual.externals
                .iter()
                .find(|t| t.connector.eq_ignore_ascii_case(connector))
        })
        .ok_or_else(|| Error::Failure(format!("External display '{connector}' is not connected")))
}

fn find_rotation_target<'a>(
    dual: &'a DualPlan<'a>,
    connector: Option<&str>,
) -> Result<&'a DisplayTarget<'a>> {
    match connector {
        Some(conn) => dual
            .externals
            .iter()
            .find(|t| t.connector == conn)
            .or_else(|| {
                dual.externals
                    .iter()
                    .find(|t| t.connector.eq_ignore_ascii_case(conn))
            })
            .or_else(|| {
                dual.builtin
                    .as_ref()
                    .filter(|b| b.connector == conn || b.connector.eq_ignore_ascii_case(conn))
            })
            .ok_or_else(|| Error::Failure(format!("Display '{conn}' is not connected"))),
        None => dual
            .external
            .as_ref()
            .or(dual.builtin.as_ref())
            .ok_or_else(|| Error::Failure("No active display found to rotate".into())),
    }
}

fn select_refresh_mode<'a>(target: &DisplayTarget<'a>, selected: i32) -> Result<&'a Mode> {
    target
        .choices
        .iter()
        .find(|m| hz(m) == selected)
        .copied()
        .ok_or_else(|| Error::Failure("That refresh rate is no longer available".into()))
}

fn panel_write_props(panel: &Properties) -> Result<Properties> {
    let mut out = Properties::new();
    for (read, write) in [
        ("color-mode", "color-mode"),
        ("rgb-range", "rgb-range"),
        ("is-underscanning", "underscanning"),
    ] {
        if let Some(value) = panel.get(read) {
            out.insert(write.into(), value.try_clone()?);
        }
    }
    Ok(out)
}

pub(crate) fn logical_bounds(
    pos: &Logical,
    monitors: &[Monitor],
    override_connector: Option<&str>,
    override_mode: Option<&str>,
    override_transform: Option<u32>,
) -> (i32, i32) {
    let Some(first_id) = pos.5.first() else {
        return (0, 0);
    };
    let Some((_, modes, _)) = monitors.iter().find(|m| &m.0 == first_id) else {
        return (0, 0);
    };
    let mode = override_mode
        .filter(|_| override_connector == Some(first_id.0.as_str()))
        .and_then(|name| modes.iter().find(|m| m.0 == name))
        .or_else(|| modes.iter().find(|m| is_set(&m.6, "is-current")));
    let Some(m) = mode else {
        return (0, 0);
    };
    let tr = override_transform
        .filter(|_| override_connector == Some(first_id.0.as_str()))
        .unwrap_or(pos.3);
    let (w, h) = if tr % 2 == 1 { (m.2, m.1) } else { (m.1, m.2) };
    (
        (f64::from(w) / pos.2).round() as i32,
        (f64::from(h) / pos.2).round() as i32,
    )
}

fn apply_mutter_change(
    proxy: &Proxy<'_>,
    state: &CurrentState,
    target_connector: &str,
    new_mode: Option<&str>,
    new_transform: Option<u32>,
) -> Result<DisplayApplyStatus> {
    let (serial, monitors, logical, global) = state;
    let mut globals = Properties::new();
    if is_set(global, "supports-changing-layout-mode") {
        if let Some(layout) = global.get("layout-mode") {
            globals.insert("layout-mode".into(), layout.try_clone()?);
        }
    }

    let mut delta_x = 0i32;
    let mut target_right = i32::MAX;
    if new_transform.is_some() {
        if let Some(pos) = logical
            .iter()
            .find(|p| p.5.iter().any(|id| id.0 == target_connector))
        {
            let (old_w, _) = logical_bounds(pos, monitors, None, None, None);
            let (new_w, _) = logical_bounds(
                pos,
                monitors,
                Some(target_connector),
                new_mode,
                new_transform,
            );
            delta_x = new_w - old_w;
            target_right = pos.0 + old_w;
        }
    }

    let mut req: Vec<MonitorRequest> = Vec::new();
    for pos in logical {
        let mut group = Vec::new();
        let mut pos_transform = pos.3;
        for id in &pos.5 {
            let Some((_, modes, panel)) = monitors.iter().find(|m| &m.0 == id) else {
                continue;
            };
            let current_mode = modes
                .iter()
                .find(|m| is_set(&m.6, "is-current"))
                .ok_or_else(|| Error::Failure("Current display mode is unknown".into()))?;
            let mode_name = if id.0 == target_connector {
                if let Some(tr) = new_transform {
                    pos_transform = tr;
                }
                new_mode.unwrap_or(current_mode.0.as_str())
            } else {
                current_mode.0.as_str()
            };
            let props = panel_write_props(panel)?;
            group.push((id.0.as_str(), mode_name, props));
        }
        let adj_x = if delta_x != 0 && pos.0 >= target_right {
            pos.0 + delta_x
        } else {
            pos.0
        };
        req.push((adj_x, pos.1, pos.2, pos_transform, pos.4, group));
    }

    proxy.call::<_, _, ()>("ApplyMonitorsConfig", &(*serial, 0u32, &req, &globals))?;
    proxy.call::<_, _, ()>("ApplyMonitorsConfig", &(*serial, 2u32, &req, &globals))?;
    Ok(DisplayApplyStatus::PendingConfirmation {
        detail: "Confirm display configuration change in GNOME's dialog.".into(),
    })
}

fn hz(mode: &Mode) -> i32 {
    mode.3.round() as i32
}

fn is_set(props: &Properties, key: &str) -> bool {
    props.get(key).and_then(|value| bool::try_from(value).ok()) == Some(true)
}
