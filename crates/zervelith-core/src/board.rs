//! Which laptop board this is, and whether a fan preset has been tested on it.

use std::fs;
use std::path::Path;

use crate::FanPresetKind;

/// Where Linux publishes the mainboard name, such as `FA507NU`.
pub const BOARD_NAME_PATH: &str = "/sys/class/dmi/id/board_name";

/// Reads the board name from `path`. A missing, unreadable or blank file gives `None`.
pub fn read_board_name(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let name = raw.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Returns whether `preset` has been tested on this board. An unknown board counts as untested.
pub fn preset_tested_on(preset: FanPresetKind, board_name: Option<&str>) -> bool {
    board_name.is_some_and(|name| preset.tested_boards().contains(&name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preset_is_tested_on_a_listed_board() {
        for preset in FanPresetKind::ALL {
            assert!(preset_tested_on(preset, Some("FA507NU")));
        }
    }

    #[test]
    fn a_different_board_is_untested() {
        for preset in FanPresetKind::ALL {
            for board in ["FA507NV", "FA507", "fa507nu", "GA402XV"] {
                assert!(!preset_tested_on(preset, Some(board)), "{board}");
            }
        }
    }

    #[test]
    fn a_missing_board_name_is_untested() {
        for preset in FanPresetKind::ALL {
            assert!(!preset_tested_on(preset, None));
        }
    }

    #[test]
    fn the_board_name_is_read_trimmed_and_blank_or_absent_is_none() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("board_name");
        assert_eq!(read_board_name(&path), None);
        fs::write(&path, "FA507NU\n").unwrap();
        assert_eq!(read_board_name(&path).as_deref(), Some("FA507NU"));
        fs::write(&path, " \n").unwrap();
        assert_eq!(read_board_name(&path), None);
    }

    /// The Cooling tab shows one "Tested on this model" label for the whole preset block.
    /// Give each preset its own label before letting their board lists differ.
    #[test]
    fn every_preset_lists_the_same_tested_boards() {
        for preset in FanPresetKind::ALL {
            assert_eq!(
                preset.tested_boards(),
                FanPresetKind::ALL[0].tested_boards()
            );
        }
    }
}
