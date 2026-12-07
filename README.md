<div align="center">
  <img src="assets/tuf-helper.svg" alt="Zervelith emblem" width="68" height="68" />
  <h1>Zervelith</h1>
  <p>
    <strong>Linux Display &amp; Hardware Control Center</strong><br />
    Unified brightness, refresh rate, and DDC/CI external monitor calibration across Wayland &amp; X11, plus power &amp; thermal controls
  </p>
  <p>
    <a href="https://github.com/nishantharkut/zervelith/actions/workflows/ci.yml"><img src="https://github.com/nishantharkut/zervelith/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="https://github.com/nishantharkut/zervelith/releases"><img src="https://img.shields.io/github/v/release/nishantharkut/zervelith?display_name=tag&amp;style=flat&amp;labelColor=1c1c1c&amp;color=E95420" alt="Latest Release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-2b2b2b?style=flat&amp;labelColor=1c1c1c" alt="License: GPL-3.0-or-later" /></a>
  </p>
</div>

Zervelith, previously called TUF-Helper, controls laptop screens, DDC/CI monitors, and supported ASUS hardware from one Rust and Slint app. Controls appear according to your monitor, desktop session, and hardware capabilities. The features below describe the current source. Use `tuf-gui --help` to check the options on your installed release.

## What You Can Control

- **Internal + External Displays:** Independent or linked brightness sliders, per-monitor minimum hardware floor calibration, refresh-rate switching, AC/Battery auto-refresh, and orientation.
- **External Monitor Calibration (DDC/CI):** Brightness, contrast, dynamic color presets, per-channel RGB gain, guarded input source switching and standby (two-step 4s confirm), scaling mode, and monitor speaker volume (with PipeWire fallback).
- **Power, Cooling & Telemetry:** Performance profiles (`Quiet` / `Balanced` / `Performance`) via `UPower.PowerProfiles` or `asusd`, live CPU/GPU thermal & fan charts without waking a suspended NVIDIA dGPU, plus ASUS 8-point fan curves, wattage targets (`SPL`/`SPPT`/`FPPT`), GPU MUX switching, keyboard Aura RGB, and battery charge limits.
- **CLI & Compositor Shortcuts:** Run `--minimized` in the system tray, bind `--toggle`, `--cycle-profile`, `--step-monitor-brightness +10`, `--step-laptop-brightness +10`, `--set-monitor-input 0x11`, or inspect `--list-displays` and `--diagnose`.

Custom fan curves must reach at least 88% duty by 80°C and 100% duty by 88°C. The application checks the active profile, fan layout, daemon readback, and exposed kernel modes before reporting a change. These checks do not measure the actual cooling response, which depends on the laptop and firmware.

<details>
<summary>Screenshots (Overview, Cooling, Multi-Display DDC/CI, Light Mode)</summary>
<br />
<table>
  <tr>
    <td align="center" width="25%"><a href="docs/media/overview.png"><img src="docs/media/overview.png" alt="Overview tab" width="100%" /></a><br /><sub><strong>Overview</strong></sub></td>
    <td align="center" width="25%"><a href="docs/media/cooling.png"><img src="docs/media/cooling.png" alt="Cooling tab" width="100%" /></a><br /><sub><strong>Cooling</strong></sub></td>
    <td align="center" width="25%"><a href="docs/media/display-controls.png"><img src="docs/media/display-controls.png" alt="Display controls" width="100%" /></a><br /><sub><strong>Display &amp; DDC/CI</strong></sub></td>
    <td align="center" width="25%"><a href="docs/media/battery-light.png"><img src="docs/media/battery-light.png" alt="Light theme" width="100%" /></a><br /><sub><strong>Light Theme</strong></sub></td>
  </tr>
</table>
</details>

---

## Compatibility

### Desktops & Compositors

This table lists the available backends. Hardware, display servers, and drivers can expose different controls. The automated tests exercise isolated services and display fixtures. Real-device coverage varies by configuration.

| Environment | Topology / Refresh / Rotation | Internal Backlight | External DDC/CI |
| --- | --- | --- | --- |
| **GNOME (Wayland)** | Mutter D-Bus | Mutter D-Bus / `logind` | Native `/dev/i2c-*` + `ddcutil` fallback |
| **KDE Plasma 6** | `kscreen-doctor` | `systemd-logind` sysfs | Native `/dev/i2c-*` + `ddcutil` fallback |
| **Hyprland / Sway / wlroots** | `hyprctl` / `swaymsg` / `wlr-randr` | `systemd-logind` sysfs | Native `/dev/i2c-*` + `ddcutil` fallback |
| **X11 (XFCE / i3 / MATE)** | `xrandr` | `systemd-logind` sysfs | Native `/dev/i2c-*` + `ddcutil` fallback |
| **Headless / Minimal DRM** | `/sys/class/drm` EDID (read-only) | `systemd-logind` sysfs | Native `/dev/i2c-*` + `ddcutil` fallback |

### Hardware Scope

| Machine Type | What Works |
| --- | --- |
| **External monitors with DDC/CI** | Brightness, contrast, color, input, standby, scaling, and audio where the monitor exposes each feature. Refresh and rotation use the compositor. |
| **Laptop panels and standard Linux power services** | Backlight via Mutter or `logind`, available system power profiles, battery health, and telemetry from supported kernel sensors. |
| **ASUS models supported by `asusd`** | Per-profile fan editing on a verified CPU/GPU fan pair and hardware-dependent power limits, GPU mode switching, Aura RGB, panel overdrive, and charge limits. |

If you use [G-Helper](https://github.com/seerge/g-helper) on Windows, the closest controls are the Cooling editor for the active ASUS profile, System for available power and GPU settings, and desktop shortcuts bound to Zervelith's CLI. ASUS firmware or `asusd` determine which controls your model provides. Zervelith covers display and laptop controls within this scope. Firmware updates, GPU clock tuning and undervolting, AniMe Matrix, and Slash Lighting are outside it.

---

## Installation

> [!IMPORTANT]
> Native DDC/CI needs access to `/dev/i2c-*` through the `i2c-dev` kernel module and your session's udev permissions. The current packaging source includes a udev rule in the Debian package. For source or portable installs, use the manual setup below if the app reports a permission issue. The published 0.2 package and the Arch recipe pinned to 0.2 use `ddcutil`.

### Debian / Ubuntu / Pop!\_OS / Linux Mint (`.deb`)

Download the `.deb` and `SHA256SUMS` from [GitHub Releases](https://github.com/nishantharkut/zervelith/releases):

```sh
sha256sum -c SHA256SUMS --ignore-missing
sudo apt install ./tuf-gui_*.deb
```

### Arch Linux (AUR `PKGBUILD`)

```sh
git clone https://github.com/nishantharkut/zervelith.git
cd zervelith/packaging/aur && makepkg -si
```

### Portable Tarball

The release workflow builds an x86-64 archive on Ubuntu 22.04. Download that archive and its `SHA256SUMS` from the same release. Substitute the archive's version and architecture in the commands below.

```sh
sha256sum -c SHA256SUMS --ignore-missing
tar -xzf zervelith-VERSION-linux-ARCH.tar.gz
cd zervelith-VERSION-linux-ARCH
./tuf-gui
```

The portable binary starts directly from the extracted directory. Use the package or the source installer for an app-grid entry. When provided, `BUILD-INFO` identifies the source commit for those artifacts.

Opening Zervelith again presents its existing window. X11 supports restoring a minimized window. On Wayland, the compositor decides whether the window may take focus and may instead ask you to select it.

### Build from Source

```sh
# Prerequisites (Debian/Ubuntu): build-essential pkg-config libfontconfig1-dev dbus
# Prerequisites (Fedora):        gcc-c++ pkgconf-pkg-config fontconfig-devel dbus
git clone https://github.com/nishantharkut/zervelith.git
cd zervelith
./scripts/install.sh
```

If the app reports a DDC/CI permission issue on a source install:

```sh
sudo modprobe i2c-dev
sudo cp packaging/60-ddcci-linux-i2c.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=i2c-dev
```

For a portable archive containing the rule, use `./60-ddcci-linux-i2c.rules` as the source path in the copy command.

---

## Standalone Rust Library: `ddcci-linux`

Building your own Linux display utility? The I2C/EDID/MCCS engine lives in [`crates/ddcci-linux`](crates/ddcci-linux) and is dual-licensed **`MIT OR Apache-2.0`** cleanly separate from this GPL application. It implements kernel DRM connector-to-EDID matching, suspended dGPU wakeup avoidance, per-bus `flock(LOCK_EX)` locking, MCCS capability string parsing, EEPROM write deduplication, and `ddcutil` fallback without pulling in any GUI dependencies.

---

## Troubleshooting & Contributing

Run `tuf-gui --diagnose` in a terminal to print a privacy-sanitized system and display compatibility report (`$HOME`, usernames, hostnames, and monitor serials are automatically redacted) before opening an issue or checking [`docs/DISPLAY_AND_DDCCI.md`](docs/DISPLAY_AND_DDCCI.md). Architecture and hardware safety tests are documented in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md).

Licensed under [`GPL-3.0-or-later`](LICENSE) (UI/app workspace) and [`MIT OR Apache-2.0`](crates/ddcci-linux/Cargo.toml) (`crates/ddcci-linux`).
