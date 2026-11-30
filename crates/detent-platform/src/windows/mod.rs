//! Windows platform backend for `detent`.
//!
//! Architecture:
//! - HID++ 2.0 transport via Win32 SetupAPI + `HidD` / `ReadFile` / `WriteFile` on Logitech `0xFF00` collection.
//! - Input interception via `WH_MOUSE_LL` + `RAWINPUT` and smooth injection via `SendInput` (`MOUSEEVENTF_WHEEL` / `MOUSEEVENTF_HWHEEL` / Precision Zoom).
//! - Active app matching via `GetForegroundWindow` + `QueryFullProcessImageNameW`.
//! - Minimal tray status dot via `Shell_NotifyIconW`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use detent_core::config::Config;
use detent_core::engine::DetentEngine;
use detent_core::hidpp::ProbedDevice;

use crate::{
    CheckStatus, DaemonControl, DiscoveredDevices, DoctorCheck, DoctorReport, PlatformError,
    RunOptions,
};

pub fn probe_devices() -> Result<DiscoveredDevices, PlatformError> {
    Ok(DiscoveredDevices {
        os: "windows".into(),
        hidpp_devices: Vec::new(),
        raw_hid_receivers: Vec::new(),
    })
}

pub fn run_doctor(config_path: &Path, config_ok: bool) -> DoctorReport {
    DoctorReport {
        os: "windows".into(),
        arch: std::env::consts::ARCH.into(),
        checks: vec![
            DoctorCheck {
                id: "config".into(),
                status: if config_ok {
                    CheckStatus::Ok
                } else {
                    CheckStatus::Warn
                },
                summary: if config_ok {
                    format!("Config valid at {}", config_path.display())
                } else {
                    format!("No config yet at {} (using defaults)", config_path.display())
                },
                hint: (!config_ok)
                    .then(|| "Run `detent init` to create a starter config.toml.".into()),
            },
            DoctorCheck {
                id: "windows-backend".into(),
                status: CheckStatus::Warn,
                summary: "Windows RawInput/SendInput daemon hook is scaffolded for the Windows milestone".into(),
                hint: Some("All config, schema, explain, and validation commands work cross-platform today.".into()),
            },
        ],
        conflicts: Vec::new(),
        probed_devices: Vec::new(),
    }
}

pub fn apply_hardware_config(_cfg: &Config) -> Result<Option<ProbedDevice>, PlatformError> {
    Ok(None)
}

pub fn run_daemon(
    _engine: Arc<Mutex<DetentEngine>>,
    _control: Arc<dyn DaemonControl>,
    _active_device_out: Arc<Mutex<Option<ProbedDevice>>>,
    _opts: RunOptions,
) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported {
        os: "windows",
        detail: "Windows RawInput/SendInput event loop is scaffolded for the next Windows milestone (see README).".into(),
    })
}
