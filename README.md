<div align="center">
  <img src="assets/zervelith.svg" alt="Zervelith emblem" width="72" height="72" />
  <h1>Zervelith</h1>
  <p>
    <strong>Linux Display &amp; Hardware Control Center</strong><br />
    Native Rust &amp; Slint app for Wayland/X11 brightness, VESA DDC/CI monitor calibration, power profiles, and thermal controls
  </p>
  <p>
    <a href="https://github.com/nishantharkut/zervelith/actions/workflows/ci.yml"><img src="https://github.com/nishantharkut/zervelith/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="https://github.com/nishantharkut/zervelith/releases"><img src="https://img.shields.io/github/v/release/nishantharkut/zervelith?display_name=tag&amp;style=flat&amp;labelColor=1c1c1c&amp;color=E95420" alt="Latest Release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-2b2b2b?style=flat&amp;labelColor=1c1c1c" alt="License: GPL-3.0-or-later" /></a>
    <img src="https://img.shields.io/badge/Rust%20%2B%20Slint-1.18-2b2b2b?style=flat&amp;labelColor=1c1c1c" alt="Rust and Slint" />
  </p>
  <p>
    <a href="https://nishantharkut.github.io/zervelith/">Website &amp; Interactive Demo</a> &middot;
    <a href="#interface-overview">Overview</a> &middot;
    <a href="#screenshots">Screenshots</a> &middot;
    <a href="#compatibility">Compatibility</a> &middot;
    <a href="#architecture">Architecture</a> &middot;
    <a href="#installation">Install</a> &middot;
    <a href="#standalone-rust-library-ddcci-linux">ddcci-linux</a> &middot;
    <a href="docs/DISPLAY_AND_DDCCI.md">DDC/CI Guide</a> &middot;
    <a href="docs/ROADMAP.md">Roadmap</a>
  </p>
</div>

---

## Interface Overview

<table>
  <tr>
    <td align="center" valign="middle" width="36%">
      <img src="docs/media/zervelith-tour.webp" alt="Zervelith Dark and Light UI tour" width="280" />
    </td>
    <td valign="middle" width="64%">
      <p><strong>Single-window control center with adaptive hardware discovery and Yaru Dark/Light theme sync:</strong></p>
      <ul>
        <li><strong>Internal + External Displays:</strong> Independent or linked brightness sliders, per-monitor minimum hardware floor calibration, refresh-rate switching, AC/Battery auto-refresh, and orientation across Wayland and X11.</li>
        <li><strong>External Monitor Calibration (DDC/CI):</strong> Brightness, contrast, dynamic color presets, per-channel RGB gain, guarded two-step input switching and standby, scaling mode, and monitor audio (with PipeWire fallback) via <code>ddcci-linux</code>.</li>
        <li><strong>Power, Cooling &amp; Telemetry:</strong> Profiles via <code>UPower.PowerProfiles</code> or <code>asusd</code>, live CPU/GPU thermal &amp; fan charts without waking a <code>D3cold</code> NVIDIA dGPU, plus interactive 8-point fan curves, power targets (<code>SPL</code>/<code>SPPT</code>/<code>FPPT</code>), GPU MUX switching, Aura RGB, and charge limits.</li>
        <li><strong>Tray, CLI &amp; Shortcuts:</strong> Run <code>--minimized</code> in the tray, bind <code>--toggle</code>, <code>--cycle-profile</code>, <code>--step-monitor-brightness</code>, <code>--step-laptop-brightness</code>, <code>--set-monitor-input</code>, preview offline with <code>--demo</code>, or inspect <code>--list-displays</code> and <code>--diagnose</code>.</li>
      </ul>
    </td>
  </tr>
</table>

Custom fan curves must reach at least 88% duty by 80°C and 100% duty by 88°C. The application checks the active profile, fan layout, daemon readback, and exposed kernel modes before reporting a change. These checks do not measure the actual cooling response, which depends on the laptop and firmware.

### Screenshots

<table>
  <tr>
    <td align="center" width="25%">
      <a href="docs/media/overview.png"><img src="docs/media/overview.png" alt="Overview tab" width="100%" /></a><br />
      <sub><strong>Overview (Dark)</strong></sub>
    </td>
    <td align="center" width="25%">
      <a href="docs/media/cooling.png"><img src="docs/media/cooling.png" alt="Cooling and 8-point fan curve editor" width="100%" /></a><br />
      <sub><strong>Cooling &amp; 8-Pt Curves</strong></sub>
    </td>
    <td align="center" width="25%">
      <a href="docs/media/display-controls.png"><img src="docs/media/display-controls.png" alt="Display and DDC/CI controls tab" width="100%" /></a><br />
      <sub><strong>Multi-Display DDC/CI</strong></sub>
    </td>
    <td align="center" width="25%">
      <a href="docs/media/battery-light.png"><img src="docs/media/battery-light.png" alt="Battery and automation in Light theme" width="100%" /></a><br />
      <sub><strong>Battery (Yaru Light)</strong></sub>
    </td>
  </tr>
</table>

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

## Architecture

```mermaid
flowchart LR
    CLI["CLI & Shortcuts<br/>io.github.nishantharkut.Zervelith"] --> UI["Slint UI (zervelith)<br/>Yaru Dark / Light / System"]
    SIG["D-Bus Signals<br/>asusd · Mutter · UPower · Portal"] -->|"Debounced"| UI
    UI -->|"HardwareQueue"| HW["zervelith-hw Worker"]
    CLI -->|"execute_blocking"| HW
    UI -->|"1.5s visible tick"| SENS["zervelith-sensors Worker"]

    HW --> ASUS["zervelith-core: asusd / UPower<br/>Profiles · Curves · Aura"]
    HW --> DISP["zervelith-core: Display<br/>Mutter · KScreen · wlroots · X11 · logind"]
    DISP --> I2C["ddcci-linux (MIT/Apache-2.0)<br/>/dev/i2c-* + EDID + MCCS 0xF3 + ddcutil"]
    SENS --> SYSFS["Linux sysfs<br/>hwmon · power_supply · drm"]
```

For `HardwareQueue` coalescing, target-pinning invariants, Portal theme sync, and DDC/CI details, see [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) and [`docs/DISPLAY_AND_DDCCI.md`](docs/DISPLAY_AND_DDCCI.md), or explore the [interactive product site &amp; simulator](https://nishantharkut.github.io/zervelith/).

---

## Installation

> [!IMPORTANT]
> Native DDC/CI needs access to `/dev/i2c-*` through the `i2c-dev` kernel module and your session's udev permissions. The published `v0.3.0` `.deb` package installs the udev and `modules-load.d` rules automatically; for Arch (`packaging/aur/PKGBUILD`, `0.3.0`), portable tarball, or source installs, run the manual udev setup below if the app reports a permission issue (or install `ddcutil` as fallback).

### Debian / Ubuntu / Pop!\_OS / Linux Mint (`.deb`)

Download the `.deb` and `SHA256SUMS` from [GitHub Releases](https://github.com/nishantharkut/zervelith/releases):

```sh
sha256sum -c SHA256SUMS --ignore-missing
sudo apt install ./zervelith_*.deb   # Note: v0.3.0 release shipped tuf-gui_0.3.0-1_amd64.deb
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
./zervelith                          # Note: v0.3.0 tarball shipped ./tuf-gui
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

<details>
<summary>CLI shortcuts &amp; diagnostic commands</summary>

```sh
zervelith --minimized                   # Start hidden in the system tray
zervelith --toggle                      # Toggle main window visibility
zervelith --cycle-profile               # Cycle active performance profile
zervelith --step-monitor-brightness +10 # Adjust external monitor brightness (-100..=100)
zervelith --step-laptop-brightness +10  # Adjust built-in panel brightness (-100..=100)
zervelith --set-monitor-input 0x11      # Switch external monitor input (e.g. HDMI-1)
zervelith --list-displays               # List detected displays and DDC/CI status
zervelith --diagnose                    # Print privacy-redacted diagnostics
zervelith --demo                        # Launch interactive UI preview with simulated displays
```

</details>

---

## Standalone Rust Library: `ddcci-linux`

Building your own Linux display utility? The I2C/EDID/MCCS engine lives in [`crates/ddcci-linux`](crates/ddcci-linux) and is dual-licensed **`MIT OR Apache-2.0`** cleanly separate from this GPL application. It implements kernel DRM connector-to-EDID matching, suspended dGPU wakeup avoidance, per-bus `flock(LOCK_EX)` locking, MCCS capability string parsing, EEPROM write deduplication, and `ddcutil` fallback without pulling in any GUI dependencies.

---

## Troubleshooting & Contributing

Run `zervelith --diagnose` in a terminal to print a privacy-sanitized system and display compatibility report (`$HOME`, usernames, hostnames, and monitor serials are automatically redacted) before opening an issue or checking [`docs/DISPLAY_AND_DDCCI.md`](docs/DISPLAY_AND_DDCCI.md). Architecture, hardware safety tests, and upcoming enhancements are documented in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md), [`docs/ROADMAP.md`](docs/ROADMAP.md), and [`CONTRIBUTING.md`](CONTRIBUTING.md).

Licensed under [`GPL-3.0-or-later`](LICENSE) (UI/app workspace) and [`MIT OR Apache-2.0`](crates/ddcci-linux/Cargo.toml) (`crates/ddcci-linux`).
