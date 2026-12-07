# `ddcci-linux`

Direct Linux `/dev/i2c-*` DDC/CI, 128-byte EDID, DRM connector lookup, and VESA MCCS `0xF3` monitor library with an optional `ddcutil` CLI fallback behind a unified transport trait.

- **Zero desktop or GPU lock-in:** Resolves `/sys/class/drm/card*-*/ddc` symlinks, avoids probing suspended (`D3cold`) GPUs, and skips disconnected phantom connectors.
- **Real-world firmware quirks:** Handles LG unspaced `0xF3` capability tokens, ASUS unparenthesized model fields, double-`0x6E` VCP reply headers, adaptive settle backoff, and advisory `flock(LOCK_EX)` bus locking.
- **EEPROM write safety:** Read-before-write deduplication lives once in `MccsMonitor<T: DdcTransport>` for both direct `/dev/i2c-*` and `ddcutil`.

Dual-licensed under `MIT OR Apache-2.0`.
