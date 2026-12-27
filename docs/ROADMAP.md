# Roadmap & Planned Enhancements

This roadmap captures planned improvements for upcoming **Zervelith** patch and feature updates, ordered by practical impact for daily-driver Linux display and hardware users.

---

## Next Patches (`v0.3.x`) — Distribution, Packaging & Quirks

- **AUR publication:** Update `pkgver` / `sha256sums` in [`packaging/aur/PKGBUILD`](../packaging/aur/PKGBUILD) to match the next release tag (including bundled `udev` and `modules-load.d` rules) and publish `zervelith` to the Arch User Repository.
- **Fedora & Nix packaging:** Add `.rpm` / COPR packaging spec and a `flake.nix` for NixOS users.
- **`ddcci-linux` standalone crate readiness:** Evaluate renaming `crates/ddcci-linux` (e.g., to `ddcci-i2c` or `mccs-linux`) prior to independent `crates.io` publication so it does not collide in searches with the out-of-tree `ddcci-driver-linux` kernel module.
- **Expanded monitor quirk table:** Grow [`crates/ddcci-linux/src/quirk.rs`](../crates/ddcci-linux/src/quirk.rs) across real-world Dell, LG, Samsung, ASUS, BenQ, and USB-C/MST dock reports collected from `zervelith --diagnose`.

---

## Next Feature Update (`v0.4.0`) — Daily-Driver Display & Workflow Parity

- **Time-of-day brightness schedules:** Sunrise/sunset and idle brightness curves synchronized across built-in laptop panels and external DDC/CI monitors while respecting per-monitor minimum hardware floors.
- **Optional sub-floor dimming fallback:** Software gamma/compositor dimming option below a panel's hardware DDC floor for dark rooms where `0%` hardware backlight remains too bright.
- **Desktop shortcut & OSD registration:** One-click desktop keybinding setup (or guided integration) across GNOME, KDE Plasma 6, Hyprland, and Sway so hardware brightness and profile keys work without manually entering CLI arguments.
- **Multi-monitor layout & modern display toggles:** Expand [`zervelith-core::display`](../crates/zervelith-core/src/display/mod.rs) topology actions to support drag-and-drop `(x, y)` display positioning, fractional scaling sliders, VRR toggle, and HDR toggle where supported by Mutter, KScreen, and wlroots.

---

## Longer-Term Exploration (`v0.5+`) — Deeper Ecosystem & Hardware

- **Per-application / game profiles:** Optional rule engine to switch refresh rate, performance profile, or monitor color preset cleanly when specific applications or fullscreen games launch.
- **Extended ASUS ROG hardware:** Evaluate AniMe Matrix and Slash Lighting controls on compatible laptops (outside current `v0.3.x` scope).
- **Three-fan ASUS laptops and models without custom fan curves:** Write and verify all three fans as one set, and allow power limits where the model has no custom curves at all. Needs an owner of such a laptop to confirm it.
- **Cooling modes on more models:** Cool needs recorded load tests for each model. A guided tuning test must be started by the user, be easy to cancel, and stop at a safe temperature.
- **Quieter hand-edited fan curves:** Needs recorded temperature, power and fan-speed tests first. Until then, edited curves keep the 88% rule, and the laptop's own curve is the quiet choice.
- **Non-ASUS fan & platform tuning:** Explore safe opt-in fan/EC integration beyond `asusd` (`thinkpad`, Legion, generic `hwmon` PWM hubs, or `supergfxctl` coordination) while keeping Zervelith's rootless design and safety invariants intact.
