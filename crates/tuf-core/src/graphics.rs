use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct NvidiaRuntime {
    pub state: Option<String>,
    pub outputs: Option<Vec<String>>,
    pub temp_c: Option<f32>,
    pub temp_unavailable_reason: Option<String>,
}

impl NvidiaRuntime {
    pub fn read() -> Option<Self> {
        Self::read_at(Path::new("/sys/class/drm"))
    }

    fn read_at(root: &Path) -> Option<Self> {
        let entries: Vec<_> = fs::read_dir(root).ok()?.flatten().collect();
        let mut cards = entries.iter().filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let number = name.strip_prefix("card")?;
            if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let vendor = fs::read_to_string(entry.path().join("device/vendor")).ok()?;
            (vendor.trim() == "0x10de").then_some((name, entry.path()))
        });
        let (name, path) = cards.next()?;
        if cards.next().is_some() {
            return None;
        }

        let state = fs::read_to_string(path.join("device/power/runtime_status"))
            .ok()
            .map(|value| value.trim().into());
        // The DRM enabled attribute reads the current encoder assignment.
        let mut outputs = Vec::new();
        let prefix = format!("{name}-");
        let mut complete = true;
        for entry in &entries {
            let file = entry.file_name();
            let Some(connector) = file.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
                continue;
            };
            let setting = fs::read_to_string(entry.path().join("enabled")).ok();
            match setting.as_deref().map(str::trim) {
                Some("enabled") => outputs.push(connector.to_string()),
                Some("disabled") => {}
                _ => complete = false,
            }
        }
        outputs.sort_unstable();
        let (temp_c, temp_unavailable_reason) = read_nvidia_temp_safely(&path, state.as_deref());
        Some(Self {
            state,
            outputs: complete.then_some(outputs),
            temp_c,
            temp_unavailable_reason,
        })
    }
}

fn read_nvidia_temp_safely(
    card_path: &Path,
    runtime_status: Option<&str>,
) -> (Option<f32>, Option<String>) {
    match runtime_status {
        Some("active") => {}
        Some(state) => {
            return (
                None,
                Some(format!("Unavailable while dGPU is {state} (avoids wakeup)")),
            );
        }
        None => {
            return (
                None,
                Some("Unavailable: dGPU runtime power state unknown".into()),
            );
        }
    }
    let hwmon_dir = card_path.join("device/hwmon");
    let Ok(entries) = fs::read_dir(&hwmon_dir) else {
        return (
            None,
            Some("No non-waking kernel hwmon sensor exposed".into()),
        );
    };
    let mut dirs: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("hwmon"))
        })
        .collect();
    dirs.sort();
    for dir in dirs {
        let Ok(raw) = fs::read_to_string(dir.join("temp1_input")) else {
            continue;
        };
        if let Ok(millideg) = raw.trim().parse::<i32>() {
            let deg = millideg as f32 / 1_000.0;
            if (-20.0..=150.0).contains(&deg) {
                return (Some(deg), None);
            }
        }
    }
    (
        None,
        Some("No non-waking kernel hwmon sensor exposed".into()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_only_outputs_enabled_on_the_nvidia_card() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        for (name, value) in [
            ("card0/device/vendor", "0x1002"),
            ("card0-eDP-1/enabled", "enabled"),
            ("card2/device/vendor", "0x10de"),
            ("card2/device/power/runtime_status", "active"),
            ("card2-DP-1/enabled", "disabled"),
            ("card2-HDMI-A-1/enabled", "enabled"),
            ("card20-DP-1/enabled", "enabled"),
        ] {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, value).unwrap();
        }
        let info = NvidiaRuntime::read_at(dir).unwrap();
        assert_eq!(info.state, Some("active".into()));
        assert_eq!(info.outputs, Some(vec!["HDMI-A-1".into()]));
        assert_eq!(info.temp_c, None);
        assert!(info
            .temp_unavailable_reason
            .as_deref()
            .is_some_and(|r| r.contains("hwmon")));

        // Add non-waking kernel hwmon sensor under the active card.
        let hwmon_temp = dir.join("card2/device/hwmon/hwmon3/temp1_input");
        std::fs::create_dir_all(hwmon_temp.parent().unwrap()).unwrap();
        std::fs::write(&hwmon_temp, "54000\n").unwrap();
        let active_with_sensor = NvidiaRuntime::read_at(dir).unwrap();
        assert_eq!(active_with_sensor.temp_c, Some(54.0));
        assert_eq!(active_with_sensor.temp_unavailable_reason, None);

        // When dGPU is suspended, hwmon must NOT be polled even if the path exists.
        std::fs::write(dir.join("card2/device/power/runtime_status"), "suspended\n").unwrap();
        let suspended = NvidiaRuntime::read_at(dir).unwrap();
        assert_eq!(suspended.state, Some("suspended".into()));
        assert_eq!(suspended.temp_c, None);
        assert!(suspended
            .temp_unavailable_reason
            .as_deref()
            .is_some_and(|r| r.contains("suspended")));

        std::fs::remove_file(dir.join("card2-HDMI-A-1/enabled")).unwrap();
        assert_eq!(NvidiaRuntime::read_at(dir).unwrap().outputs, None);
    }
}
