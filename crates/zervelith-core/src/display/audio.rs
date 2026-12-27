use std::process::Command;

use ddcci_linux::command::run_bounded;
use zbus::{Error, Result};

use super::tool::{run_change, WPCTL_TIMEOUT};

/// Minimum safe floor (%) when unmuting speaker volume so sudden spikes never startle the user.
pub const SAFE_UNMUTE_FLOOR_PERCENT: i32 = 8;

pub fn read_os_audio_volume() -> Result<(i32, bool)> {
    let output = run_bounded(
        Command::new("wpctl").args(["get-volume", "@DEFAULT_AUDIO_SINK@"]),
        WPCTL_TIMEOUT,
    )
    .map_err(|e| Error::Failure(format!("Failed to run wpctl: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(Error::Failure(if detail.is_empty() {
            "Could not query default audio sink via wpctl".into()
        } else {
            format!("wpctl default audio sink failed: {detail}")
        }));
    }
    parse_wpctl_volume_output(&String::from_utf8_lossy(&output.stdout))
}

pub fn parse_wpctl_volume_output(text: &str) -> Result<(i32, bool)> {
    let muted = text.contains("[MUTED]");
    let mut parts = text.split_whitespace();
    while let Some(word) = parts.next() {
        if word == "Volume:" {
            if let Some(val_str) = parts.next() {
                if let Ok(val) = val_str.parse::<f64>() {
                    if val.is_finite() && val >= 0.0 {
                        return Ok((((val * 100.0).round() as i32).clamp(0, 100), muted));
                    }
                }
            }
        }
    }
    Err(Error::Failure(
        "Could not parse default audio sink volume from wpctl output".into(),
    ))
}

pub fn set_os_audio_volume(percent: i32) -> Result<()> {
    let frac = f64::from(percent.clamp(0, 100)) / 100.0;
    let status = run_change(
        Command::new("wpctl").args(["set-volume", "@DEFAULT_AUDIO_SINK@", &format!("{frac:.2}")]),
        WPCTL_TIMEOUT,
        |e| format!("Failed to run wpctl: {e}"),
    )?;
    if !status.success() {
        return Err(Error::Failure(
            "Could not update audio volume via wpctl".into(),
        ));
    }
    Ok(())
}

pub fn set_os_audio_mute(muted: bool) -> Result<()> {
    let flag = if muted { "1" } else { "0" };
    let status = run_change(
        Command::new("wpctl").args(["set-mute", "@DEFAULT_AUDIO_SINK@", flag]),
        WPCTL_TIMEOUT,
        |e| format!("Failed to run wpctl: {e}"),
    )?;
    if !status.success() {
        return Err(Error::Failure(
            "Could not toggle audio mute via wpctl".into(),
        ));
    }
    Ok(())
}
