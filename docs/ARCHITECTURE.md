# Architecture

Zervelith is organized into three workspace crates isolating Linux DDC/CI hardware protocol handling, compositor/platform abstraction, and the desktop Slint UI:

```mermaid
graph TD
    subgraph zervelith ["zervelith (GPL-3.0-or-later)"]
        SLINT["Slint UI (app.slint · quick-panel.slint · components.slint · tabs/*.slint)"]
        MAIN["main.rs (io.github.nishantharkut.Zervelith D-Bus · CLI)"]
        TRAY["tray.rs (ksni StatusNotifierItem)"]
        DIAG["diagnose.rs (privacy-redacted --diagnose)"]
        CTRL["controls.rs (CLI · config.json · min-floor calibration · validation)"]
        SIG["signals.rs (D-Bus listeners · Portal ThemeSync · Debounce)"]
        WORKER["hardware.rs (HardwareQueue · Slider Coalescing · Fallback)"]
        TELEM["telemetry.rs (120s rolling SVG History)"]
        SLINT <--> WORKER
        SLINT <--> TELEM
        MAIN --> WORKER
        MAIN --> SIG
        MAIN --> TELEM
        MAIN --> TRAY
        MAIN --> DIAG
        MAIN --> CTRL
        SIG --> WORKER
        SIG --> SLINT
    end

    subgraph zervelith-core ["zervelith-core (GPL-3.0-or-later)"]
        ASUS["dbus::asus_client (AsusDbusClient)"]
        PLAT["platform (UPower.PowerProfiles · SystemCapabilities)"]
        DISP["display (Mutter · KScreen · wlroots · X11 · DRM · logind · wpctl)"]
        HWMON["hwmon (AMD · Intel · ThinkPad · Dell · Super-I/O · ASUS)"]
        BAT["battery (BatteryScanner)"]
        DRM["graphics (NvidiaRuntime)"]
    end

    subgraph ddcci-linux ["ddcci-linux (MIT OR Apache-2.0)"]
        I2C["i2c (/dev/i2c-* + flock(LOCK_EX) + D3cold skip)"]
        EDID["edid (DRM connector binding + 128B EDID parse)"]
        MCCS["mccs (0xF3 capabilities + quirks + MccsMonitor)"]
        DCLI["ddcutil (CLI fallback)"]
        DDIAG["diagnostics (DdcAccessStatus)"]
    end

    WORKER --> ASUS
    WORKER --> PLAT
    WORKER --> DISP
    DISP --> I2C
    DISP --> EDID
    DISP --> MCCS
    DISP --> DCLI
    DISP --> DDIAG
    TELEM --> HWMON
    TELEM --> BAT
    TELEM --> DRM
```

---

## Concurrency, `HardwareQueue` & Reactive Signals

`zervelith` coordinates UI rendering, hardware writes, sensor polling, and reactive D-Bus listeners across dedicated contexts (`crates/zervelith/src/`):

1. **Main UI Thread (Slint / winit):**
   - Renders `AppWindow` with modular views (`tabs/{system,cooling,display,lighting,battery}.slint` and `quick-panel.slint`), hosts the `io.github.nishantharkut.Zervelith` session D-Bus service (`/io/github/nishantharkut/Zervelith` exporting `Show`, `Toggle`, `CycleProfile`, `StepMonitorBrightness(i32)`, `StepLaptopBrightness(i32)`, and `SetMonitorInput(u16)`), and manages the `ksni` SNI system tray (`ZervelithTray` with adaptive capability visibility).
   - Uses draft properties so slider drags remain smooth while hardware writes commit cleanly on release (`released(v)`).
   - Runs two `slint::Timer`s. A `1 s` timer records whether the window is shown (visible and not minimized) and, if it is, requests a sensor sample from `zervelith-sensors` over `sync_channel(1)`. A `5 s` timer requests a fallback fast poll (`request_poll()`) while the window is shown or automatic refresh is enabled.

2. **Hardware Worker & `HardwareQueue` (`hardware.rs`):**
   - `HardwareQueue` (`Arc<(Mutex<QueueState>, Condvar)>`) separates queued commands (`actions: VecDeque<QueuedAction>`, max `16`) from coalesced `Fast` (`Poll`) and `Full` refresh requests.
   - **Slider Coalescing:** Rapid non-blocking slider changes (`BuiltinBrightness`, `LinkedBrightness`, `DisplayBrightness`, `DisplayContrast`, `DisplayRgb`, `DisplayVolume`) coalesce to the latest value per connector target in-place while preserving ordering and blocking `execute_blocking` replies.
   - **`Poll` (`RefreshKind::Fast`) vs `Full` (`RefreshKind::Full`):** `Full` runs `DisplayClient::snapshot(true)` across compositor topology, `/dev/i2c-*` DDC/CI registers, `0xF3` capabilities, `DdcAccessStatus` diagnostics, and PipeWire audio; `Poll` skips slow I2C and preserves cached monitor state only while connector + EDID match.
   - **Adaptive Hardware Fallback:** When `asusd` is absent, `Snapshot::read_with_fallback`, `Action::Profile`, and `Action::CycleProfile` seamlessly operate via `zervelith_core::platform::PowerProfilesClient` (`org.freedesktop.UPower.PowerProfiles` / `net.hadess.PowerProfiles`).
   - **Linked Brightness & Floor Calibration (`controls.rs`):** Persisted in `${XDG_CONFIG_HOME:-$HOME/.config}/zervelith/config.json` (with automatic migration from legacy `~/.config/tuf-helper/config.json` and `auto_refresh`), scaling normalized `0–100%` sliders linearly above per-monitor hardware floor offsets (`0–80%`).

3. **Reactive D-Bus Signal Listeners (`signals.rs`):**
   - `signals::spawn` starts event listeners with exponential backoff (`500 ms` to `10 s`) and `180 ms` burst debouncing (`500 ms` max cap):
     - `zervelith-sig-asus`: `/xyz/ljones` `PropertiesChanged`
     - `zervelith-sig-upower`: `/org/freedesktop/UPower` `PropertiesChanged` (`power = true`)
     - `zervelith-sig-ppd`: `/org/freedesktop/UPower/PowerProfiles` (or `/net/hadess/PowerProfiles`) `PropertiesChanged`
     - `zervelith-sig-mutter` & `zervelith-sig-backlight`: spawned only when `org.gnome.Mutter.DisplayConfig` is active on the session bus
     - `zervelith-sig-portal`: `org.freedesktop.portal.Settings.SettingChanged` for automatic Dark/Light portal sync (preserving in-session manual theme toggles via `ThemeSync`)

4. **Sensor Telemetry Worker (`telemetry.rs`):**
   - Reads `hwmon` (`k10temp`, `zenpower`, `coretemp`, `amdgpu`, `asus`, `thinkpad`, `dell_smm`, `nct*`/`it87*`), `power_supply`, and `/sys/class/drm` without waking a D3cold NVIDIA dGPU, hiding desktop battery controls when `BatteryScanner` reports no battery.
   - **Window shown:** one full sample per request (`1 s`). Battery, AC and NVIDIA state are read every fifth sample. Processes are scanned every fifth sample and when an incident starts.
   - **Window hidden and cool:** the thread sets its own pace and reads only the CPU temperature every `3 s`. It scans no processes, reads no other sensor and writes no history.
   - **Window hidden and warm:** a reading of `75 C` or more, or an open incident, brings back full samples every `1 s`. Processes are scanned only while one of those two holds. The slow pace returns after `30 s` below `70 C` with no open incident. The rule is `next_pace` in `zervelith-core/src/monitoring.rs`.
   - **Limits of the slow pace:** an incident can be noticed up to `3 s` late, and a shorter spike above `90 C` can be missed. Pre-incident samples from a cool stretch hold the temperature and the last known profile and limits only. The fan and iGPU chart lines have gaps for that stretch.
   - **After a stretch without full samples:** the CPU usage, RAPL power and process samplers start again and get `500 ms` before the first figure, so nothing is averaged over the gap. The power limit monitor is given no samples while the CPU is cool, so after more than `10 s` it discards its earlier verdict and evidence.
   - **Background Monitoring** (Desktop Settings, on by default): when off, nothing is read while the window is hidden and no new incident is recorded. An incident already open is still followed until it ends.

---

## Hardware Contracts & Safety Invariants

- **Read on startup by default:** Opening Zervelith probes hardware without changing firmware profiles, fan curves, TDP limits, or monitor EEPROMs. Refresh automation can also run when the user has opted in.
- **Bounded `AsusArmoury` (`asus_client.rs`):** Enforces `MinValue >= 0`, clamping writes strictly to `MinValue..=MaxValue.min(DefaultValue)` with `confirmed(...)` readback verification. The readback is a stored value, so it only shows that `asusd` accepted a limit.
- **CPU Power Limit Check (`power_limits.rs`):** Only measured package power can confirm a limit. Power comes from an AMD APU's `amdgpu` `power1_input`, then RAPL when readable, and never from a discrete GPU. The app does not start a load to test a limit.
- **Fan Curve Staging and Recovery:** Checks the active profile, CPU tuning, fan layout, and BIOS automatic mode before staging edits. Then verifies daemon readback and the exposed hwmon modes. If staging or enablement fails, it attempts to restore BIOS automatic control where the profile still matches. These readings are software checks. Actual cooling response needs a hardware test.
- **Fan Edits With Power Limits On (experimental, off by default):** Power limits need manual fan mode, so an active pair is changed with `SetFanCurve` and `enabled = true` only. Nothing disables a curve or CPU Power Tuning on the way. It needs `asusd` 6.3.8, the first release that applies limits again after a curve write. Curves, kernel modes, profile, `EnablePptGroup` and the stored limits are read back, and a failure restores the previous curves the same way. Presets and the firmware reset stay locked. Tested only on an FA507NU.
- **Cooling Modes (`cooling.rs`):** Each mode switches the operating mode, waits for `asusd` to settle, and then applies curves and limits or returns to automatic cooling. The cooling of every profile a mode touches is saved first and restored when the mode ends. Cool needs recorded load tests for the exact board (`tested_cool_settings`).
- **Keep My Cooling Settings (`cooling_keeper.rs`, off by default):** `CoolingKeeper` only decides, and is tested without hardware. After a system event it waits 3 seconds, then compares the kept settings for that profile and power source with `asusd`, the kernel and the measured power. Dropped settings are restored, and power limits are always written again after an event, because the firmware can drop them while the stored values stay the same. A different active curve or limit is never overwritten. Restoring stops after three failures in a row, or five unprompted rewrites in ten minutes, until the next event.
- **Firmware Curve:** `use_firmware_curve` resets the profile through `asusd`, checks that the curve it reports reaches at least 50%, and enables the same points. Only a curve read back this way is exempt from the hot-end rule.
- **Cooling Repair:** Runs only on a click, when the layers disagree or one fan of a known CPU/GPU pair is enabled. It turns CPU Power Tuning off first, because power limits need manual fan mode, then disables custom curves. The profile watcher in `asusd` writes stored curves again shortly after a profile write, so repair waits (at most `2 s` per attempt, three attempts) for several matching reads. A saved curve is applied only after that, through the normal validated path. A profile change stops the repair.
- **Testing without hardware mutation:**
  - `crates/ddcci-linux`: mock I2C/VCP frame decoding, quirk parsing, EDID matching, suspended dGPU skipping, and diagnostic classification tests.
  - `crates/zervelith-core`: isolated private `dbus-daemon` tests, synthetic sysfs `hwmon`/`battery`/`backlight` fixtures, and compositor parser tests (Mutter, KScreen, Hyprland, Sway, `xrandr`, DRM).
  - `crates/zervelith`: queue coalescing, CLI parsing, redacted diagnostics, and headless `AppWindow` Slint UI tests across non-ASUS / no-battery / DDC-denied states.

## Release Identity

The release workflow resolves a tag to one commit before checkout, checks the Cargo version against the tag, and validates the Debian package version and packaged executable. `BUILD-INFO` records the commit, tag, and version. `SHA256SUMS` covers that record and the release archives. A manual dispatch builds artifacts by default. Publishing requires a matching existing tag and a separate job.
