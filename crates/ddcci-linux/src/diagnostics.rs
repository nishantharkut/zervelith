use std::fs;
use std::path::{Path, PathBuf};

use crate::edid::{
    candidate_i2c_buses_in, drm_bus_for_connector_in, drm_connector_dpms_on_in,
    drm_edid_for_connector_in, EdidSummary,
};

/// Actionable diagnosis explaining why external DDC/CI control succeeded or failed on a connector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdcAccessStatus {
    Available { bus: u8, edid: Option<EdidSummary> },
    PermissionDenied { dev_path: PathBuf },
    KernelModuleMissing,
    MonitorAsleep { connector: String },
    OsdDisabledOrNoAck { connector: String, bus: Option<u8> },
    NoExternalMonitor,
}

impl DdcAccessStatus {
    pub fn remediation_hint(&self) -> Option<&'static str> {
        match self {
            Self::PermissionDenied { .. } => Some(
                "Grant /dev/i2c access: install ddcutil or install 60-ddcci-linux-i2c.rules (or add your user to group `i2c`) and replug/re-login.",
            ),
            Self::KernelModuleMissing => {
                Some("Load the Linux I2C character device module: `sudo modprobe i2c-dev`.")
            }
            Self::OsdDisabledOrNoAck { .. } => Some(
                "Enable DDC/CI in the monitor's on-screen menu (OSD), or check whether your HDMI/DisplayPort adapter blocks I2C.",
            ),
            Self::MonitorAsleep { .. } => {
                Some("Monitor is in DPMS power saving mode; wake the screen to query DDC/CI.")
            }
            Self::Available { .. } | Self::NoExternalMonitor => None,
        }
    }
}

/// Diagnoses `/sys/class/i2c-dev`, `/dev/i2c-*`, and DRM connector access without mutating monitor registers.
pub fn diagnose_connector_in(
    drm_root: &Path,
    i2c_sys_root: &Path,
    dev_root: &Path,
    connector: Option<&str>,
) -> DdcAccessStatus {
    let buses_sys = candidate_i2c_buses_in(i2c_sys_root, drm_root);
    let any_i2c_sys = fs::read_dir(i2c_sys_root)
        .ok()
        .is_some_and(|mut d| d.next().is_some());
    if !any_i2c_sys {
        return DdcAccessStatus::KernelModuleMissing;
    }

    if let Some(conn) = connector {
        if !drm_connector_dpms_on_in(drm_root, conn) {
            return DdcAccessStatus::MonitorAsleep {
                connector: conn.to_string(),
            };
        }
        if let Some(bus) = drm_bus_for_connector_in(drm_root, conn) {
            let dev_path = dev_root.join(format!("i2c-{bus}"));
            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&dev_path)
            {
                Ok(_) => {
                    return DdcAccessStatus::Available {
                        bus,
                        edid: drm_edid_for_connector_in(drm_root, conn),
                    };
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    return DdcAccessStatus::PermissionDenied { dev_path };
                }
                Err(_) => {}
            }
        }
    }

    let mut denied_path = None;
    let mut usable_bus = None;
    for bus in buses_sys {
        let dev_path = dev_root.join(format!("i2c-{bus}"));
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&dev_path)
        {
            Ok(_) => {
                usable_bus = usable_bus.or(Some(bus));
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if denied_path.is_none() {
                    denied_path = Some(dev_path);
                }
            }
            Err(_) => {}
        }
    }

    if let Some(dev_path) = denied_path {
        return DdcAccessStatus::PermissionDenied { dev_path };
    }
    if let Some(conn) = connector {
        return DdcAccessStatus::OsdDisabledOrNoAck {
            connector: conn.to_string(),
            bus: usable_bus,
        };
    }
    if usable_bus.is_some() {
        DdcAccessStatus::OsdDisabledOrNoAck {
            connector: "external".into(),
            bus: usable_bus,
        }
    } else {
        DdcAccessStatus::NoExternalMonitor
    }
}
