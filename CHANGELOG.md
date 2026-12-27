# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **Cooling modes:** Cool, Quiet and Fast set the operating mode, fans and power limits together, and turning a mode off returns the earlier settings. Quiet and Fast use the laptop's own modes. Cool sets a 25 W limit and is offered only on the FA507NU, the one model with recorded load tests ([#59](https://github.com/nishantharkut/zervelith/issues/59)).
- **Keep My Cooling Settings** (off by default): after sleep, a charger or operating mode change, or a restart of `asusd`, Zervelith checks your fan curve and power limits and puts back what was dropped. It also rewrites a CPU limit that measured power shows is being ignored. If another app sets different fans or limits, Zervelith leaves them alone and asks which to keep.
- **Laptop's Own Curve** can be used as a custom curve. `asusd` needs a custom curve before it allows power limits, and until now that meant a loud one. It is refused where the laptop's own curve stops below 50%, as in the Quiet and Balanced modes of the FA507NU.

### Changed
- The window is drawn on the CPU instead of loading the graphics driver, and release builds are optimized for size. In the demo on an FA507NU, memory went from about 118 MB to 30 MB, and the program file from 37 MB to 22 MB.
- The `.deb` recommends `libxkbcommon-x11-0`. Without it, Zervelith cannot start on an X11 desktop.
- CPU power limits are reported as accepted by `asusd` until measured power confirms them. The Cooling tab now shows whether a limit is confirmed, not being followed, or cannot be measured.
- Package power is readable without root on AMD APUs.
- Fan presets are no longer described as calibrated. None has a recorded test on any board yet, so the Cooling tab shows "Not tested on this model" and applying one needs a confirmation.
- A hidden window reads only the CPU temperature every 3 seconds while the CPU is cool, and samples fully again from 75 C. Background monitoring can be turned off in Desktop Settings.
- The Cooling tab offers **Repair Cooling** when `asusd` and the kernel disagree about the fans, or when only one fan has a custom curve on. It returns to automatic cooling or restores the saved curve, and removes custom power limits if needed.
- Restoring firmware fan curves and then choosing a preset no longer replaces your saved curve with the factory one.
- Experimental, off by default, and tested only on an FA507NU: active fan curves can be edited while CPU power limits stay on. It needs `asusd` 6.3.8 or newer and is turned on in Desktop Settings. Switching to automatic cooling then removes the limits after a confirmation.

## [0.3.1] - 2026-12-27

### Fixed
- **Responsive fan preset no longer climbs towards 100%:** Each use of the preset compared your saved curve with a hotter point on the preset, so repeated use raised the fan speed until it reached full speed at every temperature. It now compares both at the same temperature, and using it again changes nothing. This affected v0.2.0 and v0.3.0.
- **If your fans are already too loud:** Updating does not lower a curve that has already climbed. For each affected profile, open Cooling, restore Default CPU Power Tuning if custom power limits are on, choose **Restore Firmware Curves**, then apply **Responsive Preset** again. This replaces any custom curve and power limits you had set for that profile, so note them down first.

### Changed
- **Unified `zervelith` Identity:** Renamed workspace crates (`crates/zervelith`, `crates/zervelith-core`), primary binary (`zervelith`), desktop entry (`zervelith.desktop`), AppStream component (`io.github.nishantharkut.Zervelith`), icon (`zervelith.svg`), session D-Bus service (`io.github.nishantharkut.Zervelith`), AUR `PKGBUILD` (`pkgname=zervelith` with bundled udev/modules-load rules), and Debian packaging (`replaces`/`conflicts` on `tuf-gui`).
- **Automatic Config & Autostart Migration:** Automatically migrates saved preferences from legacy `~/.config/tuf-helper/config.json` to `~/.config/zervelith/config.json` and replaces managed legacy login autostart entries seamlessly.
- Added [`docs/ROADMAP.md`](docs/ROADMAP.md) tracking planned `v0.3.1`, `v0.4.0`, and longer-term enhancements.

## [0.3.0] - 2026-12-07

### Added
- **Standalone `ddcci-linux` Library Crate (`crates/ddcci-linux`, `MIT OR Apache-2.0`):** Extracted reusable VESA DDC/CI transport, 128-byte EDID parser, MCCS `0xF3` capability parser, quirks database, `flock(LOCK_EX)` bus serialization, shared `MccsMonitor` deduplication, `ddcutil` CLI fallback, and typed `DdcAccessStatus` diagnostics.
- **Cross-Compositor & Standard Linux Backends (`tuf-core::display` & `tuf-core::platform`):** Added KDE Plasma (`kscreen-doctor`), wlroots (`hyprctl`, `swaymsg`, `wlr-randr`), X11 (`xrandr`), read-only DRM/sysfs topology discovery, `systemd-logind` session brightness (`SetBrightness`), `org.freedesktop.UPower.PowerProfiles` / `net.hadess.PowerProfiles` profile fallback, and broader `hwmon` support (`zenpower`, `coretemp`, `thinkpad`, `dell_smm`, `nct*`/`it87*`).
- **Linked Brightness, Floor Calibration, CLI, Demo Mode & Diagnostics (`tuf-gui`):** Added linked laptop + external brightness toggle/slider, per-monitor minimum DDC floor (`0–80%`) calibration persisted in `config.json`, `--list-displays`, `--diagnose` (with automatic `$HOME`/user/host/serial redaction), `--demo` isolated in-memory UI preview with simulated dual monitors, `--step-laptop-brightness`, `--set-monitor-input`, adaptive tray submenus, and non-blocking slider coalescing in `HardwareQueue`.
- **Modular Adaptive Slint Views (`crates/tuf-gui/ui/tabs/*.slint`):** Split main tabs cleanly and dynamically hide Aura lighting, Charge Threshold / Battery Condition, and GNOME-only wording when running on non-ASUS hardware, desktops without batteries, or non-Mutter compositors, alongside inline DDC permission banners and a disconnected external monitor card.
- **Multi-Distro Packaging & Udev Assets:** Shipped `packaging/60-ddcci-linux-i2c.rules`, `packaging/modules-ddcci.conf`, and `packaging/aur/PKGBUILD`; updated `.deb` packaging to install udev/modules-load rules and relax `ddcutil` to `Recommends`.

### Changed
- Renamed the application and GitHub repository to Zervelith. Existing executable, desktop, configuration, and D-Bus identifiers remain compatible.
- **Proper Reverse-DNS D-Bus & Tray ID:** Migrated session D-Bus service name from `local.TufHelper` to `io.github.nishantharkut.TufHelper` (`/io/github/nishantharkut/TufHelper`) and gated Mutter D-Bus signal listeners on Mutter availability.
- **Documentation Cleanup:** Rewrote `README.md` with compositor/hardware compatibility matrices and removed internal micro-benchmark comparisons.

### Fixed
- Guard custom fan curves with high-temperature minimum duties, revalidate display targets, and report pending compositor confirmation and partial linked-brightness changes accurately.
- Preserve preferences across failed saves, reconcile charger state, restore desktop activation and autostart, and reject release artifacts built from a commit that does not match the release tag.
- **DDC/CI Firmware & Dual-Monitor Quirks (`ddcci-linux`):** Fixed LG concatenated `0xF3` capability tokens and ASUS unparenthesized model strings, double-`0x6E` / shifted `0x02` reply parsing, Intel `xe` GPU bus detection, D3cold suspended dGPU wakeup avoidance, connected-over-phantom DRM connector resolution, and dual-monitor differentiation via binary EDID product/serial fields.

## [0.2.0] - 2026-11-25

### Added
- **CLI & Shortcut Actions (`--toggle`, `--cycle-profile`, `--step-monitor-brightness <DELTA>`):** Added session D-Bus shortcut actions with direct `tuf-core` fallback when no instance is active.
- **Reactive D-Bus Signal Pipeline (`signals.rs`):** Subscribes to `asusd`, `UPower`, Mutter, and Portal settings signals with debouncing and exponential backoff reconnect.
- **Yaru Light Theme & Portal Sync:** Added Yaru Light tokens paired with `org.freedesktop.appearance` `color-scheme` sync and manual session override preservation.
- **One-Shot 100% Charge, AC/Battery Automation & Extended Armoury Limits:** Added `OneShotFullCharge`, AC/Battery platform automation, `auto_refresh`, `SPPT`/`FPPT`/Dynamic Boost limits, and interactive 8-point CPU/GPU fan curve editing.
- **Multi-Monitor & VESA MCCS `0xF3` Capabilities:** Added multi-monitor selection, chunked `0xF3` capability parsing, `VCP 0x60` input switching with 4s guard, and `VCP 0x86` scaling.
- **Packaging & Release Workflows:** Added `[package.metadata.deb]`, AppStream metainfo, CI checks, and release workflows.

### Fixed
- Surfacing errors when hidden (`--minimized`) opens and refreshes the window cleanly, and fast `Poll` refreshes preserve DDC cache only when connector EDIDs match.

## [0.1.0] - 2026-11-25

### Added
- Initial Rust + Slint release featuring dual-display brightness/refresh control, VESA DDC/CI calibration, `asusd` firmware tuning, dGPU-safe sysfs telemetry, tray icon, and XDG autostart.
