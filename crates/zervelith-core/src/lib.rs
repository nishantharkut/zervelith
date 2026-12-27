pub mod battery;
pub mod board;
pub mod cooling_keeper;
pub mod dbus;
pub mod display;
pub mod graphics;
pub mod hwmon;
pub mod models;
pub mod monitoring;
pub mod platform;
pub mod power_limits;
pub mod thermal_diagnostics;

pub use battery::BatteryScanner;
pub use board::{preset_tested_on, read_board_name, BOARD_NAME_PATH};
pub use cooling_keeper::{
    same_points, tested_cool_settings, ActiveMode, BeforeMode, CoolingKeeper, CoolingMode, CoolingObservation,
    CoolingSettings, CoolingStore, KeeperDecision, RestoreReason,
};
pub use dbus::{
    is_responsive_fan_curve, kernel_fan_modes, match_named_fan_preset, AsusDbusClient, AuraStatus,
    FanPresetKind, KeyboardState,
};
pub use ddcci_linux;
pub use hwmon::HwmonScanner;
pub use models::*;
pub use monitoring::{next_pace, scans_processes, Pace};
pub use platform::{PowerProfilesClient, SystemCapabilities};
pub use power_limits::{
    CpuPowerLimits, PowerLimitContext, PowerLimitMonitor, PowerLimitState, PowerSample,
};
pub use thermal_diagnostics::{
    evaluate_fan_verification_state, format_asusd_layer_status, format_kernel_layer_status,
    now_unix_ms, CpuUsageSampler, DiagnosticsStore, FanOperationRecord, FanVerificationState,
    PackagePowerSampler, ThermalHistorySample, ThermalIncident, ThermalIncidentTracker,
    TopProcessCpu, TopProcessSampler, UserCurveBackupStore,
};
