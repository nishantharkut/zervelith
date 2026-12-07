use std::fs::{self, File};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::edid::{
    cached_edid_valid, candidate_i2c_buses, drm_bus_for_connector, drm_connector_dpms_on,
    read_edid_over_i2c, EdidSummary, MonitorHint,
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

/// Direct Linux `/dev/i2c-N` DDC/CI transport with cross-process `flock`, DRM lookup, and adaptive delays.
pub struct LinuxI2cTransport {
    file: File,
    bus: u8,
    edid: EdidSummary,
    settle_ms: u64,
}

impl LinuxI2cTransport {
    /// Opens the matching external monitor `/dev/i2c-N` device via DRM symlink or safe active GPU probing.
    pub fn open_target(connector: Option<&str>, hint: Option<&MonitorHint>) -> Result<Self, DdcError> {
        if let Some(conn) = connector {
            if !drm_connector_dpms_on(conn) {
                return Err(DdcError::Io("Monitor is asleep (DPMS off)".into()));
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
                return Err(DdcError::Io("DDC/CI recently unavailable on target connector".into()));
            }
            if let Some(entry) = cache.entries.iter().find(|entry| {
                let conn_ok = connector.is_none_or(|c| {
                    entry
                        .connector
                        .as_deref()
                        .is_none_or(|ec| ec.eq_ignore_ascii_case(c))
                });
                let hint_ok = match hint {
                    Some(h) => entry.hint.as_ref() == Some(h) || h.matches_edid(&entry.edid),
                    None => true,
                };
                conn_ok && hint_ok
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
                    if cached_edid_valid(live_edid.as_ref(), &cached_edid, hint) {
                        let settle_ms = quirk_for_edid(&cached_edid)
                            .settle_ms
                            .unwrap_or(BASE_SETTLE_MS);
                        return Ok(Self {
                            file,
                            bus,
                            edid: cached_edid,
                            settle_ms,
                        });
                    }
                }
                if let Ok(mut cache) = I2C_CACHE.lock() {
                    cache.entries.retain(|e| e.bus != bus);
                }
            }
        }

        let mut buses = Vec::new();
        if let Some(conn) = connector {
            if let Some(drm_bus) = drm_bus_for_connector(conn) {
                buses.push(drm_bus);
            }
        }
        for bus in candidate_i2c_buses() {
            if !buses.contains(&bus) {
                buses.push(bus);
            }
        }

        let mut denied_path = None;
        for bus in buses {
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
            }

            let quirk = quirk_for_edid(&edid);
            let probe_op = quirk.brightness_vcp.unwrap_or(VCP_BRIGHTNESS);
            let settle_ms = quirk.settle_ms.unwrap_or(BASE_SETTLE_MS);
            let mut transport = Self {
                file,
                bus,
                edid: edid.clone(),
                settle_ms,
            };
            if transport.read_vcp_raw(probe_op).is_err() {
                continue;
            }

            if let Ok(mut cache) = I2C_CACHE.lock() {
                cache.entries.retain(|e| e.bus != bus);
                cache.entries.push(CachedBusEntry {
                    connector: connector.map(str::to_string),
                    bus,
                    hint: hint.cloned(),
                    edid,
                });
                let conn_key = connector.map(str::to_string);
                cache
                    .unavailable
                    .retain(|(c, h, _)| *c != conn_key || h.as_ref() != hint);
            }
            return Ok(transport);
        }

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
        if let Some(p) = denied_path {
            Err(DdcError::PermissionDenied(p))
        } else {
            Err(DdcError::Io("No responsive DDC/CI monitor found on GPU I2C buses".into()))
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
        unsafe {
            if libc::ioctl(fd, I2C_SLAVE, DDC_ADDR) < 0 {
                return Err(DdcError::Io("Failed to select DDC/CI I2C address 0x37".into()));
            }
        }
        let packet = build_get_vcp_packet(opcode);
        let mut last_err = DdcError::InvalidFrame;

        for attempt in 0..4u64 {
            let wait_ms = self.settle_ms + attempt * 20;
            let written = unsafe {
                libc::write(fd, packet.as_ptr() as *const libc::c_void, packet.len())
            };
            if written != packet.len() as isize {
                last_err = DdcError::Io("I2C DDC/CI request write short".into());
                std::thread::sleep(Duration::from_millis(wait_ms));
                continue;
            }
            std::thread::sleep(Duration::from_millis(wait_ms));

            // 16-byte buffer absorbs leading double-0x6E quirk + alignment shift cleanly.
            let mut reply = [0u8; 16];
            let n = unsafe {
                libc::read(fd, reply.as_mut_ptr() as *mut libc::c_void, reply.len())
            };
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
        let fd = self.file.as_raw_fd();
        unsafe {
            if libc::ioctl(fd, I2C_SLAVE, DDC_ADDR) < 0 {
                return Err(DdcError::Io("Failed to select DDC/CI I2C address 0x37".into()));
            }
        }
        let packet = build_set_vcp_packet(opcode, value);
        for attempt in 0..3u64 {
            let n = unsafe {
                libc::write(fd, packet.as_ptr() as *const libc::c_void, packet.len())
            };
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
        unsafe {
            if libc::ioctl(fd, I2C_SLAVE, DDC_ADDR) < 0 {
                return Err(DdcError::Io("Failed to select DDC/CI I2C address 0x37".into()));
            }
        }
        let settle = self.settle_ms;
        read_capabilities_with(|offset| {
            let packet = build_capabilities_request(offset);
            let mut last_err = DdcError::InvalidFrame;
            for attempt in 0..4u64 {
                let wait_ms = settle + attempt * 20;
                let written = unsafe {
                    libc::write(fd, packet.as_ptr() as *const libc::c_void, packet.len())
                };
                if written != packet.len() as isize {
                    last_err = DdcError::Io("I2C capabilities request short".into());
                    std::thread::sleep(Duration::from_millis(wait_ms));
                    continue;
                }
                std::thread::sleep(Duration::from_millis(wait_ms));

                let mut reply = [0u8; 64];
                let n = unsafe {
                    libc::read(fd, reply.as_mut_ptr() as *mut libc::c_void, reply.len())
                };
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
