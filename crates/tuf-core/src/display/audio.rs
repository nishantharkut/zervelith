use std::process::Command;
use zbus::{Error, Result};

/// Minimum safe floor (%) when unmuting speaker volume so sudden spikes never startle the user.
pub const SAFE_UNMUTE_FLOOR_PERCENT: i32 = 8;

pub fn read_os_audio_volume() -> Result<(i32, bool)> {
    let output = Command::new("wpctl")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .output()
        .map_err(|e| Error::Failure(format!("Failed to run wpctl: {e}")))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let muted = text.contains("[MUTED]");
    let mut parts = text.split_whitespace();
    while let Some(word) = parts.next() {
        if word == "Volume:" {
            if let Some(val_str) = parts.next() {
                if let Ok(val) = val_str.parse::<f64>() {
                    return Ok((((val * 100.0).round() as i32).clamp(0, 100), muted));
                }
            }
        }
    }
    Ok((100, false))
}

pub fn set_os_audio_volume(percent: i32) -> Result<()> {
    let frac = f64::from(percent.clamp(0, 100)) / 100.0;
    let status = Command::new("wpctl")
        .args(["set-volume", "@DEFAULT_AUDIO_SINK@", &format!("{frac:.2}")])
        .status()
        .map_err(|e| Error::Failure(format!("Failed to run wpctl: {e}")))?;
    if !status.success() {
        return Err(Error::Failure("Could not update audio volume via wpctl".into()));
    }
    Ok(())
}

pub fn set_os_audio_mute(muted: bool) -> Result<()> {
    let flag = if muted { "1" } else { "0" };
    let status = Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SINK@", flag])
        .status()
        .map_err(|e| Error::Failure(format!("Failed to run wpctl: {e}")))?;
    if !status.success() {
        return Err(Error::Failure("Could not toggle audio mute via wpctl".into()));
    }
    Ok(())
}
