use crate::edid::EdidSummary;

/// Known monitor-specific DDC/CI firmware overrides derived from Linux / Twinkle Tray / ddcutil compatibility tables.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MonitorQuirk {
    pub brightness_vcp: Option<u8>,
    pub settle_ms: Option<u64>,
    pub min_ddc_floor: Option<u16>,
    pub skip_reapply: bool,
}

/// Looks up conservative hardware quirk overrides keyed by PNP manufacturer + product code (e.g. `DEL41D9`).
pub fn quirk_for_edid(edid: &EdidSummary) -> MonitorQuirk {
    match edid.pnp_product_id().as_str() {
        // Non-standard brightness register mappings known in desktop monitor quirk tables.
        "FUS087C" => MonitorQuirk {
            brightness_vcp: Some(0x6b),
            ..Default::default()
        },
        "FUS06AB" => MonitorQuirk {
            brightness_vcp: Some(0x13),
            ..Default::default()
        },
        "SPT0ACD" => MonitorQuirk {
            brightness_vcp: Some(0x10),
            ..Default::default()
        },
        // Firmware that flickers/resets cleanly only when idle reapply is skipped.
        "DEL41D9" => MonitorQuirk {
            skip_reapply: true,
            ..Default::default()
        },
        _ => MonitorQuirk::default(),
    }
}
