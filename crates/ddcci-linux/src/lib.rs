pub mod command;
pub mod ddcutil;
pub mod diagnostics;
pub mod edid;
pub mod i2c;
pub mod mccs;
pub mod quirk;
pub mod transport;

pub use ddcutil::{
    ddcutil_version, has_ddcutil, parse_ddcutil_version, supports_combined_bus_and_edid,
    DdcutilCliTransport, DdcutilCommandOutput, DdcutilCommandRunner,
};
pub use diagnostics::{diagnose_connector_in, DdcAccessStatus};
pub use edid::{
    cached_edid_valid, candidate_i2c_buses, candidate_i2c_buses_in, connector_matches_drm,
    drm_bus_for_connector, drm_bus_for_connector_in, drm_card_for_connector,
    drm_card_for_connector_in, drm_connector_dpms_on, drm_connector_dpms_on_in,
    drm_edid_bytes_for_connector, drm_edid_bytes_for_connector_in, drm_edid_for_connector,
    drm_edid_for_connector_in, find_drm_connector_dir_in, EdidSummary, MonitorHint,
};
pub use i2c::LinuxI2cTransport;
pub use mccs::{
    mccs_color_preset_name, mccs_input_source_name, mccs_scaling_mode_name,
    parse_mccs_capabilities, MonitorCapabilities, VCP_AUDIO_MUTE, VCP_AUDIO_VOLUME, VCP_BRIGHTNESS,
    VCP_COLOR_PRESET, VCP_CONTRAST, VCP_GAIN_B, VCP_GAIN_G, VCP_GAIN_R, VCP_INPUT_SOURCE,
    VCP_POWER_MODE, VCP_SCALING_MODE,
};
pub use quirk::{quirk_for_edid, MonitorQuirk};
pub use transport::{
    build_capabilities_request, build_get_vcp_packet, build_set_vcp_packet, normalize_ddc_frame,
    parse_capabilities_reply, parse_vcp_reply, percent_to_raw, raw_to_percent,
    read_capabilities_with, DdcError, DdcTransport, MccsMonitor, RgbBatchOutcome, RgbChannel,
    VcpValue,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    struct MockTransport {
        vcp: HashMap<u8, VcpValue>,
        unsupported: Vec<u8>,
        writes: Vec<(u8, u16)>,
        caps: String,
        edid: Option<EdidSummary>,
    }

    impl DdcTransport for MockTransport {
        fn read_vcp_raw(&mut self, opcode: u8) -> Result<VcpValue, DdcError> {
            if self.unsupported.contains(&opcode) {
                return Err(DdcError::Unsupported(0x01));
            }
            self.vcp.get(&opcode).copied().ok_or(DdcError::NullMessage)
        }

        fn write_vcp_raw(&mut self, opcode: u8, value: u16) -> Result<(), DdcError> {
            self.writes.push((opcode, value));
            let max = self.vcp.get(&opcode).map(|v| v.max).unwrap_or(100);
            self.vcp.insert(
                opcode,
                VcpValue {
                    max,
                    current: value,
                },
            );
            Ok(())
        }

        fn read_capabilities_raw(&mut self) -> Result<String, DdcError> {
            Ok(self.caps.clone())
        }

        fn edid(&self) -> Option<&EdidSummary> {
            self.edid.as_ref()
        }
    }

    #[test]
    fn lg_concatenated_and_asus_unparenthesized_capabilities_parse_cleanly() {
        let lg = "(prot(monitor)type(LED)model(25UM65)cmds(01 02 03 0C E3 F3)\
                  vcp(0203(10 00)0405080B0C101214(05 07 08 0B) 16181A5260(3033 04)D6(01 04))\
                  mswhql(1)mccs_ver(2.1))";
        let parsed = parse_mccs_capabilities(lg);
        assert_eq!(parsed.model_name.as_deref(), Some("25UM65"));
        assert!(parsed.supported_vcp.contains(&0x10));
        assert!(parsed.supported_vcp.contains(&0x12));
        assert!(parsed.supported_vcp.contains(&0x14));
        assert!(parsed.supported_vcp.contains(&0x60));
        assert!(parsed.supported_vcp.contains(&0xd6));
        assert_eq!(
            parsed
                .color_presets
                .iter()
                .map(|(c, _)| *c)
                .collect::<Vec<_>>(),
            vec![0x05, 0x07, 0x08, 0x0b]
        );
        assert_eq!(
            parsed
                .input_sources
                .iter()
                .map(|(c, _)| *c)
                .collect::<Vec<_>>(),
            vec![0x30, 0x33, 0x04]
        );

        let asus = "(prot(monitor) type(LCD)model LCDPB287 cmds(01 02 03 F3) vcp(10 12))";
        let asus_parsed = parse_mccs_capabilities(asus);
        assert_eq!(asus_parsed.model_name.as_deref(), Some("LCDPB287"));
        assert!(!asus_parsed.partial_or_missing_caps);
        assert!(asus_parsed.supported_vcp.contains(&0x10));
    }

    #[test]
    fn double_0x6e_and_shifted_vcp_replies_decode_cleanly() {
        let payload = [0x6e, 0x88, 0x02, 0x00, 0x10, 0x00, 0x00, 0x64, 0x00, 0x4b];
        let chk = payload.iter().fold(0x50u8, |acc, &b| acc ^ b);
        let mut doubled = vec![0x99, 0x6e, 0x6e];
        doubled.extend_from_slice(&payload[1..]);
        doubled.push(chk);
        let parsed = parse_vcp_reply(&doubled, 0x10).unwrap();
        assert_eq!(
            parsed,
            VcpValue {
                max: 100,
                current: 75
            }
        );
    }

    #[test]
    fn candidate_i2c_buses_skips_suspended_d3cold_gpu_and_includes_intel_xe() {
        let tmp = tempfile::tempdir().unwrap();
        let drm = tmp.path().join("drm");
        let i2c = tmp.path().join("i2c-dev");

        // Suspended NVIDIA GPU with disconnected connectors -> must be skipped to preserve D3cold!
        std::fs::create_dir_all(drm.join("card2/device/power")).unwrap();
        std::fs::write(drm.join("card2/device/power/runtime_status"), "suspended").unwrap();
        std::fs::create_dir_all(drm.join("card2-DP-1")).unwrap();
        std::fs::write(drm.join("card2-DP-1/status"), "disconnected").unwrap();

        std::fs::create_dir_all(i2c.join("i2c-1/device/drm/card2")).unwrap();
        std::fs::write(i2c.join("i2c-1/name"), "NVIDIA i2c adapter 1 at 1:00.0").unwrap();

        // Active Intel Xe adapter -> must be discovered!
        std::fs::create_dir_all(i2c.join("i2c-4/device")).unwrap();
        std::fs::write(i2c.join("i2c-4/name"), "xe gmbus dpb").unwrap();

        let buses = candidate_i2c_buses_in(&i2c, &drm);
        assert_eq!(buses, vec![4]);
    }

    #[test]
    fn drm_connector_lookup_prefers_connected_over_disconnected_phantom() {
        let tmp = tempfile::tempdir().unwrap();
        let drm = tmp.path();

        // Phantom card1 disconnected connector comes earlier lexicographically.
        std::fs::create_dir_all(drm.join("card1-DP-1")).unwrap();
        std::fs::write(drm.join("card1-DP-1/status"), "disconnected").unwrap();
        std::fs::write(drm.join("card1-DP-1/enabled"), "disabled").unwrap();

        // Live card0 connected connector.
        std::fs::create_dir_all(drm.join("card0-DP-1")).unwrap();
        std::fs::write(drm.join("card0-DP-1/status"), "connected").unwrap();
        std::fs::write(drm.join("card0-DP-1/enabled"), "enabled").unwrap();

        let dir = find_drm_connector_dir_in(drm, "DP-1").unwrap();
        assert!(dir.ends_with("card0-DP-1"));
    }

    #[test]
    fn identical_dual_monitors_distinguish_by_binary_serial_without_ascii_descriptor() {
        let mut base = [0u8; 128];
        base[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        base[8..10].copy_from_slice(&0x10acu16.to_be_bytes()); // DEL
        base[10..12].copy_from_slice(&0x41d9u16.to_le_bytes());

        let mut left = base;
        left[12..16].copy_from_slice(&11111u32.to_le_bytes());
        let mut right = base;
        right[12..16].copy_from_slice(&22222u32.to_le_bytes());

        let e1 = EdidSummary::from_bytes(&left).unwrap();
        let e2 = EdidSummary::from_bytes(&right).unwrap();
        assert_ne!(e1, e2);
        assert!(!e1.matches_semantic(&e2));
        assert_eq!(e1.pnp_product_id(), "DEL41D9");
        assert!(quirk_for_edid(&e1).skip_reapply);
    }

    #[test]
    fn shared_monitor_eeprom_dedup_and_guarded_vcp_enforce_safety() {
        let mock = MockTransport {
            vcp: HashMap::from([(
                0x10,
                VcpValue {
                    max: 100,
                    current: 60,
                },
            )]),
            unsupported: vec![0xD6],
            writes: Vec::new(),
            caps: "(vcp(10 12))".into(),
            edid: None,
        };
        let mut mon = MccsMonitor::new(mock);
        // Matches current value 60 -> zero EEPROM write.
        mon.set_brightness(60, false).unwrap();
        assert!(mon.transport().writes.is_empty());
        // Differs -> writes once.
        mon.set_brightness(75, false).unwrap();
        assert_eq!(mon.transport().writes, vec![(0x10, 75)]);
        // Input 0x60 omitted from capabilities -> blocked cleanly.
        let caps = mon.read_capabilities().unwrap();
        assert_eq!(
            mon.set_input_source(Some(&caps), 0x11),
            Err(DdcError::FeatureUnsupported(0x60))
        );
    }

    #[test]
    fn diagnostics_distinguishes_eacces_vs_kernel_module_vs_asleep() {
        let tmp = tempfile::tempdir().unwrap();
        let drm = tmp.path().join("drm");
        let i2c = tmp.path().join("i2c");
        let dev = tmp.path().join("dev");
        std::fs::create_dir_all(&drm).unwrap();
        std::fs::create_dir_all(&i2c).unwrap();
        std::fs::create_dir_all(&dev).unwrap();

        assert_eq!(
            diagnose_connector_in(&drm, &i2c, &dev, Some("HDMI-1")),
            DdcAccessStatus::KernelModuleMissing
        );

        std::fs::create_dir_all(i2c.join("i2c-5")).unwrap();
        std::fs::write(i2c.join("i2c-5/name"), "amdgpu dm").unwrap();
        std::fs::write(dev.join("i2c-5"), "").unwrap();
        std::fs::set_permissions(dev.join("i2c-5"), std::fs::Permissions::from_mode(0o000))
            .unwrap();

        let status = diagnose_connector_in(&drm, &i2c, &dev, Some("HDMI-1"));
        let _ = std::fs::set_permissions(dev.join("i2c-5"), std::fs::Permissions::from_mode(0o600));
        // Root UID bypasses mode 000, normal UID gets PermissionDenied cleanly.
        if unsafe { libc::geteuid() } != 0 {
            assert!(matches!(status, DdcAccessStatus::PermissionDenied { .. }));
        }
    }

    fn make_test_edid(serial_binary: u32) -> ([u8; 128], EdidSummary) {
        let mut raw = [0u8; 128];
        raw[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        raw[8..10].copy_from_slice(&0x10acu16.to_be_bytes()); // DEL
        raw[10..12].copy_from_slice(&0x41d9u16.to_le_bytes());
        raw[12..16].copy_from_slice(&serial_binary.to_le_bytes());
        let edid = EdidSummary::from_bytes(&raw).unwrap();
        (raw, edid)
    }

    #[test]
    fn i2c_target_resolution_blocks_wrong_bus_and_ambiguous_missing_drm_mapping() {
        let (_, left) = make_test_edid(11111);
        let (_, right) = make_test_edid(22222);
        let left_hint = MonitorHint::from_edid(&left);

        // Wrong DRM bus pointing to `right` must NOT fall back to `bus 6` even though `bus 6` has `left`.
        let err = LinuxI2cTransport::resolve_bus_for_target_with(
            Some(5),
            Some(&left),
            &[5, 6],
            Some(&left_hint),
            |bus| {
                Ok(match bus {
                    5 => Some(right.clone()),
                    6 => Some(left.clone()),
                    _ => None,
                })
            },
        )
        .unwrap_err();
        assert!(matches!(err, DdcError::TargetMismatch(_)));

        // Missing DRM mapping recovers cleanly when ONE candidate bus matches uniquely.
        let bus = LinuxI2cTransport::resolve_bus_for_target_with(
            None,
            None,
            &[5, 6],
            Some(&left_hint),
            |b| {
                Ok(match b {
                    5 => Some(right.clone()),
                    6 => Some(left.clone()),
                    _ => None,
                })
            },
        )
        .unwrap();
        assert_eq!(bus, 6);

        // Indistinguishable monitors (both match hint) without DRM mapping refuse with AmbiguousTarget.
        let (_, clone_a) = make_test_edid(0);
        let clone_hint = MonitorHint::from_edid(&clone_a);
        let err = LinuxI2cTransport::resolve_bus_for_target_with(
            None,
            None,
            &[5, 6],
            Some(&clone_hint),
            |b| match b {
                5 | 6 => Ok(Some(clone_a.clone())),
                _ => Ok(None),
            },
        )
        .unwrap_err();
        assert!(matches!(err, DdcError::AmbiguousTarget(_)));
    }

    #[derive(Debug)]
    struct MockDdcutilRunner {
        calls: std::sync::Mutex<Vec<Vec<String>>>,
        setvcp_succeeds: bool,
        getvcp_response: std::sync::Mutex<Result<String, DdcError>>,
    }

    impl DdcutilCommandRunner for MockDdcutilRunner {
        fn run(&self, args: &[String]) -> Result<DdcutilCommandOutput, DdcError> {
            self.calls.lock().unwrap().push(args.to_vec());
            if args.iter().any(|a| a == "getvcp") {
                return match &*self.getvcp_response.lock().unwrap() {
                    Ok(stdout) => Ok(DdcutilCommandOutput {
                        success: true,
                        stdout: stdout.clone(),
                        stderr: String::new(),
                    }),
                    Err(e) => Err(e.clone()),
                };
            }
            Ok(DdcutilCommandOutput {
                success: self.setvcp_succeeds,
                stdout: String::new(),
                stderr: if self.setvcp_succeeds {
                    String::new()
                } else {
                    "write error".into()
                },
            })
        }
    }

    #[test]
    fn ddcutil_refuses_unverified_writes_old_versions_and_verifies_readback_independent_of_exit() {
        assert_eq!(parse_ddcutil_version("ddcutil 2.2.5\n"), Some((2, 2, 5)));
        assert!(supports_combined_bus_and_edid((2, 2, 0)));
        assert!(!supports_combined_bus_and_edid((2, 1, 4)));

        let (raw_edid, edid) = make_test_edid(12345);
        let runner = std::sync::Arc::new(MockDdcutilRunner {
            calls: Default::default(),
            setvcp_succeeds: true,
            getvcp_response: std::sync::Mutex::new(Ok("VCP 10 C 40 100\n".into())),
        });

        // 1. Unverified bus (`new(...)` without DRM verification): zero `setvcp` calls allowed!
        let mut unverified = DdcutilCliTransport::new(
            Some(5),
            Some(MonitorHint::from_edid(&edid)),
            Some(edid.clone()),
        )
        .with_runner(runner.clone(), Some((2, 2, 5)));
        assert!(unverified.write_vcp_raw(0x10, 80).is_err());
        assert!(runner
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|args| !args.contains(&"setvcp".to_string())));

        // 2. Older ddcutil (< 2.2.0) even with verified bus/EDID cannot combine selectors on setvcp.
        let mut old_ver = DdcutilCliTransport::verified(5, edid.clone(), raw_edid)
            .with_runner(runner.clone(), Some((2, 1, 4)));
        assert!(old_ver.write_vcp_raw(0x10, 80).is_err());
        assert!(runner
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|args| !args.contains(&"setvcp".to_string())));

        // 3. Verified + 2.2.5 passes BOTH --bus and 256-char --edid, AND catches bad getvcp even if setvcp exited 0!
        let mut verified = DdcutilCliTransport::verified(5, edid, raw_edid)
            .with_runner(runner.clone(), Some((2, 2, 5)));
        let err = verified.write_vcp_raw(0x10, 80).unwrap_err();
        assert!(matches!(err, DdcError::VerificationFailed(_)));
        let recorded = runner.calls.lock().unwrap();
        assert!(recorded.iter().any(|args| {
            args.contains(&"setvcp".to_string())
                && args.contains(&"--bus".to_string())
                && args.contains(&"--edid".to_string())
        }));
    }

    #[test]
    fn ddcutil_never_writes_after_its_drm_attachment_moves() {
        let root = tempfile::tempdir().unwrap();
        let (edid_bytes, edid) = make_test_edid(12345);
        for (card, bus) in [("card0", "i2c-3"), ("card1", "i2c-5")] {
            let dir = root.path().join(format!("{card}-DP-1"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("status"), "connected").unwrap();
            std::fs::write(dir.join("enabled"), "enabled").unwrap();
            std::fs::write(dir.join("edid"), edid_bytes).unwrap();
            std::os::unix::fs::symlink(bus, dir.join("ddc")).unwrap();
        }
        let hint = MonitorHint::from_edid(&edid);
        assert!(
            DdcutilCliTransport::from_drm_connector_in(root.path(), "DP-1", Some(&hint)).is_err()
        );
        let runner = std::sync::Arc::new(MockDdcutilRunner {
            calls: Default::default(),
            setvcp_succeeds: true,
            getvcp_response: std::sync::Mutex::new(Ok("VCP 10 C 80 100\n".into())),
        });
        let mut transport = DdcutilCliTransport::from_drm_target_in(
            root.path(),
            "DP-1",
            Some("card1"),
            Some(&hint),
        )
        .unwrap()
        .with_runner(runner.clone(), Some((2, 2, 5)));
        assert_eq!(transport.bus, Some(5));
        std::fs::write(root.path().join("card1-DP-1/status"), "disconnected").unwrap();
        assert!(matches!(
            transport.write_vcp_raw(0x10, 80),
            Err(DdcError::TargetMismatch(_))
        ));
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    struct MismatchedReadbackTransport {
        fail_readback_after_write: bool,
        wrote_once: bool,
        writes: usize,
    }

    impl DdcTransport for MismatchedReadbackTransport {
        fn read_vcp_raw(&mut self, _opcode: u8) -> Result<VcpValue, DdcError> {
            if self.wrote_once {
                if self.fail_readback_after_write {
                    return Err(DdcError::Timeout);
                }
                return Ok(VcpValue {
                    max: 100,
                    current: 30,
                });
            }
            Ok(VcpValue {
                max: 100,
                current: 50,
            })
        }

        fn write_vcp_raw(&mut self, _opcode: u8, _value: u16) -> Result<(), DdcError> {
            self.wrote_once = true;
            self.writes += 1;
            Ok(())
        }

        fn read_capabilities_raw(&mut self) -> Result<String, DdcError> {
            Ok(String::new())
        }

        fn edid(&self) -> Option<&EdidSummary> {
            None
        }
    }

    #[test]
    fn brightness_verification_fails_on_unreadable_or_mismatched_readback_and_enforces_single_rgb_channel(
    ) {
        let t_fail = MismatchedReadbackTransport {
            fail_readback_after_write: true,
            wrote_once: false,
            writes: 0,
        };
        let mut mon = MccsMonitor::new(t_fail);
        assert!(matches!(
            mon.set_brightness(80, true),
            Err(DdcError::VerificationFailed(_))
        ));

        let t_wrong = MismatchedReadbackTransport {
            fail_readback_after_write: false,
            wrote_once: false,
            writes: 0,
        };
        let mut mon = MccsMonitor::new(t_wrong);
        assert!(matches!(
            mon.set_brightness(80, true),
            Err(DdcError::VerificationFailed(_))
        ));
        assert_eq!(mon.transport().writes, 2);

        // Single-channel RGB writes ONLY User preset (if needed) + requested channel, not all 3.
        let mock = MockTransport {
            vcp: HashMap::from([
                (
                    VCP_COLOR_PRESET,
                    VcpValue {
                        max: 0,
                        current: 0x05,
                    },
                ),
                (
                    VCP_GAIN_R,
                    VcpValue {
                        max: 100,
                        current: 100,
                    },
                ),
                (
                    VCP_GAIN_G,
                    VcpValue {
                        max: 100,
                        current: 100,
                    },
                ),
                (
                    VCP_GAIN_B,
                    VcpValue {
                        max: 100,
                        current: 100,
                    },
                ),
            ]),
            unsupported: vec![VCP_GAIN_G],
            writes: Vec::new(),
            caps: "(vcp(14(05 0B) 16 18 1A 60(11 1B) D6(01 05)))".into(),
            edid: None,
        };
        let mut rgb_mon = MccsMonitor::new(mock);
        let switched = rgb_mon.set_rgb_channel_gain(RgbChannel::Red, 85).unwrap();
        assert!(switched);
        assert_eq!(
            rgb_mon.transport().writes,
            vec![(VCP_COLOR_PRESET, 0x0b), (VCP_GAIN_R, 85)]
        );

        // Multi-channel partial failure reports both applied and failed channels.
        let report = rgb_mon
            .set_rgb_gains_partial(&[
                (RgbChannel::Red, 90),
                (RgbChannel::Green, 80),
                (RgbChannel::Blue, 75),
            ])
            .unwrap();
        assert_eq!(report.applied, vec![("Red", 90), ("Blue", 75)]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "Green");

        // Advertised input/power validation rejects unsupported values before writing.
        let caps = rgb_mon.read_capabilities().unwrap();
        assert_eq!(
            rgb_mon.set_input_source(Some(&caps), 0x0f),
            Err(DdcError::FeatureUnsupported(0x60))
        );
        assert_eq!(
            rgb_mon.set_standby(Some(&caps)),
            Err(DdcError::FeatureUnsupported(0xd6))
        );
    }
}
