# Multi-Display & VESA DDC/CI Guide

Zervelith separates **compositor display topology & built-in panel control** (`zervelith_core::display`) from the standalone **`ddcci-linux`** (`MIT OR Apache-2.0`) monitor I2C/MCCS crate so Linux multi-monitor setups work reliably across desktop environments without proprietary vendor tools.

---

## Compositor & Built-In Panel Backends

`DisplayClient` (`crates/zervelith-core/src/display/`) selects the active compositor backend cleanly in priority order:

| Priority | Backend | Mechanisms Used | Refresh / Rotation |
| --- | --- | --- | --- |
| 1 | `MutterBackend` | `org.gnome.Mutter.DisplayConfig` (`GetCurrentState`, `ApplyMonitorsConfig`, `SetBacklight`) | Requires an available mode or transform and confirmation in GNOME. Mirrored layouts restrict per-display changes. |
| 2 | `KScreenBackend` | `kscreen-doctor -j` JSON discovery & output configuration | Depends on the output and reported mode or rotation support. |
| 3 | `WlrootsBackend` | `hyprctl -j`, `swaymsg -t get_outputs`, or `wlr-randr --json` | Compositor-dependent |
| 4 | `XrandrBackend` | `xrandr --query` / `xrandr --verbose` (with sysfs EDID fallback) | Supported |
| 5 | `DrmFallbackBackend` | `/sys/class/drm` connected connectors & EDID | Read-only topology (`supports_refresh_switch = false`) |

Built-in laptop backlight writes use Mutter when it exposes writable controls for the panel. The fallback uses `systemd-logind` via `org.freedesktop.login1.Session.SetBrightness` when the kernel exposes a usable backlight and the desktop session can control it. Compositor fixtures cover discovery and request construction. Actual modes, dock connections, and backlight devices vary by machine.

---

## Standalone `ddcci-linux` Architecture

External monitor controls live in [`crates/ddcci-linux`](../crates/ddcci-linux):

1. **Connector-First DRM Binding & Phantom Filtering:**
   - Resolves connector names (`HDMI-1` -> `HDMI-A-1`, `DVI-N` -> `DVI-D/I/A-N`) to `/sys/class/drm/card*-<suffix>/ddc` symlinks, explicitly skipping disconnected phantom ports when active and inactive connectors share suffixes.
   - Scans only DRM GPU `/dev/i2c-*` adapters, skipping laptops' internal panels (`eDP`, `LVDS`), motherboard SMBus/EC controllers, and **suspended (`D3cold`) PCIe discrete GPUs** (`amdgpu`, `nvidia`, `i915`, `xe`, `nouveau`, `radeon` supported).
2. **128-Byte EDID Matching & Dual-Monitor Differentiation (`edid.rs`):**
   - Verifies live `0x50` I2C EDID bytes (`vendor`, `product_code`, `serial_binary`, `model`, `serial`) against compositor/DRM connector hints so two identical monitors on adjacent ports stay cleanly distinguished even when only binary header serials exist.
3. **Per-Bus Cross-Process `flock(LOCK_EX)` Locking & Quirk Handling (`i2c.rs`, `quirk.rs`):**
   - Acquires `flock(LOCK_EX)` on each `/dev/i2c-*` file descriptor around multi-step writes (`sleep` + retry) to avoid bus collisions with background tools (`ddcutil`, Plasma PowerDevil).
   - Handles real monitor firmware quirks: double `0x6E` leading bytes / shifted `0x02` frames, LG concatenated unparenthesized `0xF3` tokens, and ASUS/BenQ unparenthesized model strings.
4. **EEPROM Write Deduplication & Guarded VCPs (`MccsMonitor<T: DdcTransport>`):**
   - Both direct `/dev/i2c-*` and optional `ddcutil` CLI fallback share one deduplicated `MccsMonitor` state machine: every `set_vcp` checks `get_vcp` first and skips unchanged writes to preserve monitor NVRAM lifetime.
   - `VCP 0x60` (Input Source) and `VCP 0xD6` (DPMS Standby) require opt-in safety checks and 4-second two-step confirmation in the UI (`display.slint`).
   - Supports **Linked Brightness** across laptop + all external monitors and per-monitor **Minimum Hardware Floor** (`0–80%`) calibration (`config.json`).

---

## Setup for Non-Root DDC/CI Access

1. **Check `zervelith --diagnose` or the in-app banner:** If DDC/CI reports `PermissionDenied` or `KernelModuleMissing`, `ddcci-linux` surfaces exact remediation instructions cleanly.
2. **Enable `i2c-dev` + session `uaccess` rule:**
   - The `v0.3.0` Debian package installs `/usr/lib/udev/rules.d/60-ddcci-linux-i2c.rules` and `/usr/lib/modules-load.d/ddcci-linux.conf` automatically.
   - For Arch (`packaging/aur/PKGBUILD`), portable tarball, or manual source installs:
     ```sh
     sudo modprobe i2c-dev
     sudo cp packaging/60-ddcci-linux-i2c.rules /etc/udev/rules.d/
     sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=i2c-dev
     ```
   - In portable archives carrying the rule, its path is `./60-ddcci-linux-i2c.rules` from the extracted directory.
3. **Monitor OSD Check:** Ensure **DDC/CI** is enabled inside the monitor's physical OSD settings (and note some Daisy-Chain / cheap Type-C MST hubs drop I2C aux transactions).
