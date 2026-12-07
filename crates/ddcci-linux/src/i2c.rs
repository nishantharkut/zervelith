use std::fs::{self, File};
use std::io;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::edid::{
    cached_edid_valid, candidate_i2c_buses, drm_bus_for_dir, drm_edid_bytes_for_dir,
    find_drm_target_dir, read_edid_over_i2c, EdidSummary, MonitorHint,
};
use crate::mccs::VCP_BRIGHTNESS;
use crate::quirk::quirk_for_edid;
use crate::transport::{
    build_capabilities_request, build_get_vcp_packet, build_set_vcp_packet,
    parse_capabilities_reply, parse_vcp_reply, read_capabilities_with, DdcError, DdcTransport,
    VcpValue,
};

const I2C_SLAVE: libc::c_ulong = 0x0703;
const DDC_ADDR: libc::c_ulong = 0x37;
const BASE_SETTLE_MS: u64 = 50;

#[derive(Clone)]
struct CachedBusEntry {
    connector: Option<String>,
    drm_device: Option<String>,
    bus: u8,
    hint: Option<MonitorHint>,
    edid: EdidSummary,
}

#[derive(Default)]
struct I2cBusCache {
    entries: Vec<CachedBusEntry>,
    unavailable: Vec<(Option<String>, Option<MonitorHint>, Instant)>,
}

static I2C_CACHE: Mutex<I2cBusCache> = Mutex::new(I2cBusCache::new());

impl I2cBusCache {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            unavailable: Vec::new(),
        }
    }
}

struct FlockGuard<'a>(&'a File);

impl Drop for FlockGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_i2c_lock(file: &File) -> Result<FlockGuard<'_>, DdcError> {
    let fd = file.as_raw_fd();
    for _ in 0..20 {
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(FlockGuard(file));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        // Fallback smoothly if filesystem doesn't support flock cleanly on devtmpfs edge cases.
        return Ok(FlockGuard(file));
    }
    Err(DdcError::Timeout)
}

trait I2cRawOps: Send + Sync {
    fn read_edid(&self, fd: RawFd) -> Option<EdidSummary>;
    fn select_ddc_addr(&self, fd: RawFd) -> Result<(), DdcError>;
    fn write_packet(&self, fd: RawFd, packet: &[u8]) -> isize;
    fn read_reply(&self, fd: RawFd, reply: &mut [u8]) -> isize;
}

struct LinuxI2cRawOps;

impl I2cRawOps for LinuxI2cRawOps {
    fn read_edid(&self, fd: RawFd) -> Option<EdidSummary> {
        read_edid_over_i2c(fd)
    }

    fn select_ddc_addr(&self, fd: RawFd) -> Result<(), DdcError> {
        unsafe {
            if libc::ioctl(fd, I2C_SLAVE, DDC_ADDR) < 0 {
                return Err(DdcError::Io(
                    "Failed to select DDC/CI I2C address 0x37".into(),
                ));
            }
        }
        Ok(())
    }

    fn write_packet(&self, fd: RawFd, packet: &[u8]) -> isize {
        unsafe { libc::write(fd, packet.as_ptr() as *const libc::c_void, packet.len()) }
    }

    fn read_reply(&self, fd: RawFd, reply: &mut [u8]) -> isize {
        unsafe { libc::read(fd, reply.as_mut_ptr() as *mut libc::c_void, reply.len()) }
    }
}

/// Direct Linux `/dev/i2c-N` DDC/CI transport with cross-process `flock`, DRM lookup, and adaptive delays.
pub struct LinuxI2cTransport {
    connector: Option<String>,
    drm_path: Option<PathBuf>,
    file: File,
    bus: u8,
    edid: EdidSummary,
    settle_ms: u64,
    ops: std::sync::Arc<dyn I2cRawOps>,
}

impl LinuxI2cTransport {
    /// Opens the matching external monitor `/dev/i2c-N` device via DRM symlink or safe unambiguous lookup.
    pub fn open_target(
        connector: Option<&str>,
        hint: Option<&MonitorHint>,
    ) -> Result<Self, DdcError> {
        Self::open_verified_target(connector, None, hint)
    }

    /// Opens an external monitor `/dev/i2c-N` bound to optional `connector`, `drm_device`, and `hint`.
    pub fn open_verified_target(
        connector: Option<&str>,
        drm_device: Option<&str>,
        hint: Option<&MonitorHint>,
    ) -> Result<Self, DdcError> {
        let drm_path = connector
            .and_then(|conn| find_drm_target_dir(Path::new("/sys/class/drm"), conn, drm_device));
        if connector.is_some() && drm_device.is_some() && drm_path.is_none() {
            return Err(DdcError::TargetMismatch(
                "Connector is unavailable on its expected DRM device".into(),
            ));
        }
        if drm_path.as_ref().is_some_and(|dir| {
            fs::read_to_string(dir.join("dpms"))
                .is_ok_and(|state| matches!(state.trim(), "Standby" | "Suspend" | "Off"))
        }) {
            return Err(DdcError::Io("Monitor is asleep (DPMS off)".into()));
        }

        let drm_bus = drm_path.as_deref().and_then(drm_bus_for_dir);
        let drm_edid = drm_path
            .as_deref()
            .and_then(drm_edid_bytes_for_dir)
            .and_then(|block| EdidSummary::from_bytes(&block));
        if let (Some(expected_hint), Some(sysfs_edid)) = (hint, drm_edid.as_ref()) {
            if !expected_hint.matches_edid(sysfs_edid) {
                return Err(DdcError::TargetMismatch(format!(
                    "DRM EDID on {} does not match expected monitor identity",
                    connector.unwrap_or("target")
                )));
            }
        }

        let now = Instant::now();
        if let Ok(mut cache) = I2C_CACHE.lock() {
            cache
                .unavailable
                .retain(|(_, _, since)| now.duration_since(*since) < Duration::from_secs(30));
            let conn_key = connector.map(str::to_string);
            if cache
                .unavailable
                .iter()
                .any(|(c, h, _)| *c == conn_key && h.as_ref() == hint)
            {
                return Err(DdcError::Io(
                    "DDC/CI recently unavailable on target connector".into(),
                ));
            }
            if let Some(entry) = cache.entries.iter().find(|entry| {
                let conn_ok = match connector {
                    Some(c) => entry
                        .connector
                        .as_deref()
                        .is_some_and(|ec| ec.eq_ignore_ascii_case(c)),
                    None => false,
                };
                let drm_ok = match (drm_device, entry.drm_device.as_deref()) {
                    (Some(exp), Some(act)) => exp == act,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                let bus_ok = drm_bus == Some(entry.bus);
                let hint_ok = match hint {
                    Some(h) => entry.hint.as_ref() == Some(h) || h.matches_edid(&entry.edid),
                    None => true,
                };
                conn_ok && drm_ok && bus_ok && hint_ok
            }) {
                let bus = entry.bus;
                let cached_edid = entry.edid.clone();
                drop(cache);
                let path = PathBuf::from(format!("/dev/i2c-{bus}"));
                if let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(&path) {
                    let live_edid = {
                        let _lock = acquire_i2c_lock(&file)?;
                        read_edid_over_i2c(file.as_raw_fd())
                    };
                    if cached_edid_valid(live_edid.as_ref(), &cached_edid, hint)
                        && drm_edid.as_ref().is_none_or(|de| {
                            live_edid.as_ref().is_some_and(|le| le.matches_strict(de))
                        })
                    {
                        let settle_ms = quirk_for_edid(&cached_edid)
                            .settle_ms
                            .unwrap_or(BASE_SETTLE_MS);
                        return Ok(Self {
                            connector: connector.map(str::to_string),
                            drm_path,
                            file,
                            bus,
                            edid: cached_edid,
                            settle_ms,
                            ops: std::sync::Arc::new(LinuxI2cRawOps),
                        });
                    }
                }
                if let Ok(mut cache) = I2C_CACHE.lock() {
                    cache.entries.retain(|e| e.bus != bus);
                }
            }
        }

        let probe_order: Vec<u8> = match drm_bus {
            // Never fall back to unrelated candidate buses when DRM already maps this connector.
            Some(bus) => vec![bus],
            None => candidate_i2c_buses(),
        };

        let has_serial = drm_edid
            .as_ref()
            .is_some_and(EdidSummary::has_distinguishing_serial)
            || hint.is_some_and(|id| !id.serial.is_empty() || id.serial_binary != 0);
        if drm_bus.is_none() && !has_serial {
            return Err(DdcError::AmbiguousTarget(
                "Cannot target an external monitor without DRM mapping or a unique EDID serial"
                    .into(),
            ));
        }

        let mut denied_path = None;
        let mut matched: Vec<Self> = Vec::new();
        for bus in probe_order {
            let path = PathBuf::from(format!("/dev/i2c-{bus}"));
            let file = match fs::OpenOptions::new().read(true).write(true).open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    denied_path.get_or_insert(path);
                    continue;
                }
                Err(_) => continue,
            };
            let Some(edid) = ({
                let _lock = acquire_i2c_lock(&file)?;
                read_edid_over_i2c(file.as_raw_fd())
            }) else {
                continue;
            };
            if let Some(h) = hint {
                if !h.matches_edid(&edid) {
                    continue;
                }
                if drm_bus.is_none()
                    && h.serial_binary != 0
                    && h.serial_binary != edid.serial_binary
                {
                    continue;
                }
            }
            if let Some(ref sysfs_edid) = drm_edid {
                if !sysfs_edid.matches_strict(&edid) {
                    continue;
                }
            }

            let quirk = quirk_for_edid(&edid);
            let probe_op = quirk.brightness_vcp.unwrap_or(VCP_BRIGHTNESS);
            let settle_ms = quirk.settle_ms.unwrap_or(BASE_SETTLE_MS);
            let mut transport = Self {
                connector: connector.map(str::to_string),
                drm_path: drm_path.clone(),
                file,
                bus,
                edid,
                settle_ms,
                ops: std::sync::Arc::new(LinuxI2cRawOps),
            };
            if transport.read_vcp_raw(probe_op).is_err() {
                continue;
            }
            matched.push(transport);
            if drm_bus.is_some() {
                break;
            }
        }

        if matched.len() > 1 {
            return Err(DdcError::AmbiguousTarget(
                "Multiple live monitors match EDID without DRM bus mapping; refusing ambiguous write".into(),
            ));
        }

        if let Some(transport) = matched.into_iter().next() {
            if let Ok(mut cache) = I2C_CACHE.lock() {
                cache.entries.retain(|e| e.bus != transport.bus);
                cache.entries.push(CachedBusEntry {
                    connector: connector.map(str::to_string),
                    drm_device: drm_device.map(str::to_string),
                    bus: transport.bus,
                    hint: hint.cloned(),
                    edid: transport.edid.clone(),
                });
                let conn_key = connector.map(str::to_string);
                cache
                    .unavailable
                    .retain(|(c, h, _)| *c != conn_key || h.as_ref() != hint);
            }
            return Ok(transport);
        }

        if drm_bus.is_none() || denied_path.is_none() {
            if let Ok(mut cache) = I2C_CACHE.lock() {
                let conn_key = connector.map(str::to_string);
                if !cache
                    .unavailable
                    .iter()
                    .any(|(c, h, _)| *c == conn_key && h.as_ref() == hint)
                {
                    cache
                        .unavailable
                        .push((conn_key, hint.cloned(), Instant::now()));
                }
            }
        }
        if let Some(p) = denied_path {
            Err(DdcError::PermissionDenied(p))
        } else if drm_bus.is_some() {
            Err(DdcError::TargetMismatch(format!(
                "Monitor mapped to I2C bus {} did not match verified EDID or respond to DDC/CI",
                drm_bus.unwrap_or_default()
            )))
        } else {
            Err(DdcError::Io(
                "No responsive DDC/CI monitor found matching verified identity".into(),
            ))
        }
    }

    /// Resolves candidate I2C bus selection cleanly from sysfs + live bus EDID map (testable offline).
    pub fn resolve_bus_for_target_with<F>(
        drm_bus: Option<u8>,
        drm_edid: Option<&EdidSummary>,
        candidate_buses: &[u8],
        hint: Option<&MonitorHint>,
        mut probe_bus_edid: F,
    ) -> Result<u8, DdcError>
    where
        F: FnMut(u8) -> Result<Option<EdidSummary>, DdcError>,
    {
        if let (Some(h), Some(de)) = (hint, drm_edid) {
            if !h.matches_edid(de) {
                return Err(DdcError::TargetMismatch(
                    "DRM EDID does not match expected monitor identity".into(),
                ));
            }
        }
        if let Some(bus) = drm_bus {
            let live = probe_bus_edid(bus)?.ok_or_else(|| {
                DdcError::TargetMismatch(format!(
                    "Could not read live EDID on mapped bus i2c-{bus}"
                ))
            })?;
            if let Some(h) = hint {
                if !h.matches_edid(&live) {
                    return Err(DdcError::TargetMismatch(format!(
                        "Live EDID on DRM bus i2c-{bus} did not match target monitor"
                    )));
                }
            }
            if let Some(de) = drm_edid {
                if !de.matches_strict(&live) {
                    return Err(DdcError::TargetMismatch(format!(
                        "Live EDID on DRM bus i2c-{bus} disagrees with DRM EDID"
                    )));
                }
            }
            return Ok(bus);
        }

        let Some(h) = hint else {
            return Err(DdcError::AmbiguousTarget(
                "Missing DRM mapping and EDID identity; refusing fallback bus scan".into(),
            ));
        };
        let mut matches = Vec::new();
        for &bus in candidate_buses {
            if let Ok(Some(live)) = probe_bus_edid(bus) {
                if h.matches_edid(&live) {
                    matches.push(bus);
                }
            }
        }
        match matches.as_slice() {
            [unique] => Ok(*unique),
            [] => Err(DdcError::Io(
                "No candidate I2C bus matched target monitor EDID".into(),
            )),
            _ => Err(DdcError::AmbiguousTarget(
                "Multiple I2C buses match EDID without DRM mapping; refusing ambiguous target"
                    .into(),
            )),
        }
    }

    pub fn bus(&self) -> u8 {
        self.bus
    }

    /// Clears the process-wide bus probe cache cleanly (useful on hotplug or tests).
    pub fn clear_cache() {
        if let Ok(mut cache) = I2C_CACHE.lock() {
            cache.entries.clear();
            cache.unavailable.clear();
        }
    }
}

impl DdcTransport for LinuxI2cTransport {
    fn read_vcp_raw(&mut self, opcode: u8) -> Result<VcpValue, DdcError> {
        let _lock = acquire_i2c_lock(&self.file)?;
        let fd = self.file.as_raw_fd();
        self.ops.select_ddc_addr(fd)?;
        let packet = build_get_vcp_packet(opcode);
        let mut last_err = DdcError::InvalidFrame;

        for attempt in 0..4u64 {
            let wait_ms = self.settle_ms + attempt * 20;
            let written = self.ops.write_packet(fd, &packet);
            if written != packet.len() as isize {
                last_err = DdcError::Io("I2C DDC/CI request write short".into());
                std::thread::sleep(Duration::from_millis(wait_ms));
                continue;
            }
            std::thread::sleep(Duration::from_millis(wait_ms));

            // 16-byte buffer absorbs leading double-0x6E quirk + alignment shift cleanly.
            let mut reply = [0u8; 16];
            let n = self.ops.read_reply(fd, &mut reply);
            if n < 3 {
                last_err = DdcError::Io("I2C DDC/CI reply read short".into());
                std::thread::sleep(Duration::from_millis(wait_ms));
                continue;
            }
            match parse_vcp_reply(&reply[..n as usize], opcode) {
                Ok(v) => return Ok(v),
                Err(DdcError::Unsupported(rc)) => return Err(DdcError::Unsupported(rc)),
                Err(err) => {
                    last_err = err;
                    std::thread::sleep(Duration::from_millis(wait_ms + 10));
                }
            }
        }
        Err(last_err)
    }

    fn write_vcp_raw(&mut self, opcode: u8, value: u16) -> Result<(), DdcError> {
        let _lock = acquire_i2c_lock(&self.file)?;
        if self.drm_path.as_ref().is_some_and(|dir| {
            fs::read_to_string(dir.join("status")).is_ok_and(|value| value.trim() == "disconnected")
                || drm_bus_for_dir(dir).is_some_and(|bus| bus != self.bus)
                || !dir.exists()
        }) {
            return Err(DdcError::TargetMismatch(
                "DRM attachment changed before native DDC/CI access".into(),
            ));
        }
        let fd = self.file.as_raw_fd();
        // Recheck native EDID identity on this exact fd under the same flock protecting the VCP write.
        let Some(live_edid) = self.ops.read_edid(fd) else {
            return Err(DdcError::TargetMismatch(
                "Could not verify monitor EDID on I2C fd before writing VCP".into(),
            ));
        };
        if !live_edid.matches_strict(&self.edid) {
            if let Ok(mut cache) = I2C_CACHE.lock() {
                let bus = self.bus;
                let conn = self.connector.clone();
                cache
                    .entries
                    .retain(|e| e.bus != bus && e.connector != conn);
            }
            return Err(DdcError::TargetMismatch(format!(
                "Monitor identity changed on i2c-{} before VCP 0x{opcode:02X} write",
                self.bus
            )));
        }

        self.ops.select_ddc_addr(fd)?;
        let packet = build_set_vcp_packet(opcode, value);
        for attempt in 0..3u64 {
            let n = self.ops.write_packet(fd, &packet);
            if n == packet.len() as isize {
                std::thread::sleep(Duration::from_millis((self.settle_ms + 10).max(60)));
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(40 + attempt * 20));
        }
        Err(DdcError::Io("Failed to write DDC/CI VCP packet".into()))
    }

    fn read_capabilities_raw(&mut self) -> Result<String, DdcError> {
        let _lock = acquire_i2c_lock(&self.file)?;
        let fd = self.file.as_raw_fd();
        self.ops.select_ddc_addr(fd)?;
        let settle = self.settle_ms;
        let ops = &self.ops;
        read_capabilities_with(|offset| {
            let packet = build_capabilities_request(offset);
            let mut last_err = DdcError::InvalidFrame;
            for attempt in 0..4u64 {
                let wait_ms = settle + attempt * 20;
                let written = ops.write_packet(fd, &packet);
                if written != packet.len() as isize {
                    last_err = DdcError::Io("I2C capabilities request short".into());
                    std::thread::sleep(Duration::from_millis(wait_ms));
                    continue;
                }
                std::thread::sleep(Duration::from_millis(wait_ms));

                let mut reply = [0u8; 64];
                let n = ops.read_reply(fd, &mut reply);
                if n < 3 {
                    last_err = DdcError::Io("I2C capabilities reply short".into());
                    std::thread::sleep(Duration::from_millis(wait_ms));
                    continue;
                }
                match parse_capabilities_reply(&reply[..n as usize]) {
                    Ok((resp_offset, data)) if resp_offset == offset => {
                        return Ok((resp_offset, data.to_vec()));
                    }
                    Ok(_) => last_err = DdcError::InvalidFrame,
                    Err(e) => last_err = e,
                }
                std::thread::sleep(Duration::from_millis(wait_ms));
            }
            Err(last_err)
        })
    }

    fn edid(&self) -> Option<&EdidSummary> {
        Some(&self.edid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct SpyOps {
        live_edid: Arc<Mutex<Option<EdidSummary>>>,
        writes: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl I2cRawOps for SpyOps {
        fn read_edid(&self, _fd: RawFd) -> Option<EdidSummary> {
            self.live_edid.lock().unwrap().clone()
        }

        fn select_ddc_addr(&self, _fd: RawFd) -> Result<(), DdcError> {
            Ok(())
        }

        fn write_packet(&self, _fd: RawFd, packet: &[u8]) -> isize {
            self.writes.lock().unwrap().push(packet.to_vec());
            packet.len() as isize
        }

        fn read_reply(&self, _fd: RawFd, _reply: &mut [u8]) -> isize {
            0
        }
    }

    #[test]
    fn write_vcp_rechecks_edid_under_lock_and_aborts_with_zero_writes_on_swap() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let expected = EdidSummary {
            vendor: "DEL".into(),
            product_code: 0x41d9,
            serial_binary: 11111,
            model: "U2723QE".into(),
            serial: "".into(),
        };
        let swapped = EdidSummary {
            serial_binary: 22222,
            ..expected.clone()
        };
        let live_edid = Arc::new(Mutex::new(Some(expected.clone())));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut transport = LinuxI2cTransport {
            connector: Some("DP-1".into()),
            file: tmp.reopen().unwrap(),
            bus: 5,
            edid: expected,
            settle_ms: 0,
            drm_path: None,
            ops: Arc::new(SpyOps {
                live_edid: Arc::clone(&live_edid),
                writes: Arc::clone(&writes),
            }),
        };

        // Simulate hotplug swap on the same bus before write runs.
        *live_edid.lock().unwrap() = Some(swapped);
        let err = transport.write_vcp_raw(0x10, 50).unwrap_err();
        assert!(matches!(err, DdcError::TargetMismatch(_)));
        assert!(writes.lock().unwrap().is_empty());
    }
}
