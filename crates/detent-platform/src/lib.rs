//! Cross-platform OS abstraction layer for `detent`.
//!
//! Each target OS implements the same hardware probing, doctor diagnostics,
//! input interception, native event injection, and minimal tray indicator traits.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use detent_core::config::{Config, WheelMode};
use detent_core::engine::DetentEngine;
use detent_core::hidpp::ProbedDevice;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "windows")]
pub mod windows;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("platform error: {0}")]
    Runtime(String),
    #[error("feature not yet implemented on {os}: {detail}")]
    Unsupported { os: &'static str, detail: String },
}

/// Severity of a single `detent doctor` check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warn,
    Error,
}

/// One diagnostic check surfaced by `detent doctor --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub id: String,
    pub status: CheckStatus,
    pub summary: String,
    pub hint: Option<String>,
}

/// Full environment health report produced for agents and users.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub os: String,
    pub arch: String,
    pub checks: Vec<DoctorCheck>,
    pub conflicts: Vec<String>,
    pub probed_devices: Vec<ProbedDevice>,
}

/// Summary of a discovered HID interface or HID++ wireless device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredDevices {
    pub os: String,
    pub hidpp_devices: Vec<ProbedDevice>,
    pub raw_hid_receivers: Vec<RawReceiverInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawReceiverInfo {
    pub vendor_id: u16,
    pub product_id: u16,
    pub product_name: String,
    pub transport: String,
    pub usage_page: u16,
    pub usage: u16,
}

/// Callbacks that the minimal OS tray icon can invoke on the daemon.
pub trait DaemonControl: Send + Sync {
    fn toggle_pause(&self) -> bool;
    fn reload_config(&self) -> Result<(), String>;
    fn set_clutch(&self, mode: WheelMode) -> Result<(), String>;
    fn config_dir(&self) -> PathBuf;
    fn request_quit(&self);
}

/// Options for running the platform daemon loop.
pub struct RunOptions {
    pub show_tray: bool,
    pub dry_run: bool,
    pub prompt_permissions: bool,
}

/// Returns the canonical current OS identifier (`macos`, `linux`, `windows`).
pub fn current_os_name() -> &'static str {
    std::env::consts::OS
}

/// Probe connected Logitech HID++ 2.0 receivers and devices on the current OS.
pub fn probe_devices() -> Result<DiscoveredDevices, PlatformError> {
    #[cfg(target_os = "macos")]
    {
        macos::probe_devices()
    }
    #[cfg(target_os = "linux")]
    {
        linux::probe_devices()
    }
    #[cfg(target_os = "windows")]
    {
        windows::probe_devices()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(PlatformError::Unsupported {
            os: std::env::consts::OS,
            detail: "HID probing not implemented".to_string(),
        })
    }
}

/// Run OS-specific diagnostics (permissions, HID receivers, conflicting mouse daemons).
pub fn run_doctor(config_path: &std::path::Path, config_ok: bool) -> DoctorReport {
    #[cfg(target_os = "macos")]
    {
        macos::run_doctor(config_path, config_ok)
    }
    #[cfg(target_os = "linux")]
    {
        linux::run_doctor(config_path, config_ok)
    }
    #[cfg(target_os = "windows")]
    {
        windows::run_doctor(config_path, config_ok)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        DoctorReport {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            checks: vec![DoctorCheck {
                id: "platform".into(),
                status: CheckStatus::Warn,
                summary: format!(
                    "Unsupported OS: {} (config valid: {config_ok}, path: {})",
                    std::env::consts::OS,
                    config_path.display()
                ),
                hint: None,
            }],
            conflicts: vec![],
            probed_devices: vec![],
        }
    }
}

/// Apply settings the platform layer owns outside the engine after a live config reload
/// (macOS pointer speed/acceleration). A no-op where the engine already reads them per event.
pub fn apply_live_config(cfg: &Config) {
    #[cfg(target_os = "macos")]
    {
        macos::apply_live_config(cfg)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
    }
}

/// Whether this process's daemon receives mouse events yet, where the OS can withhold them
/// (macOS, until Accessibility is granted). `None` where it can't.
pub fn input_active() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        Some(macos::input_active())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Apply device HID++ clutch/hi-res/divert configuration immediately (e.g. from `detent clutch`).
pub fn apply_hardware_config(cfg: &Config) -> Result<Option<ProbedDevice>, PlatformError> {
    #[cfg(target_os = "macos")]
    {
        macos::apply_hardware_config(cfg)
    }
    #[cfg(target_os = "linux")]
    {
        linux::apply_hardware_config(cfg)
    }
    #[cfg(target_os = "windows")]
    {
        windows::apply_hardware_config(cfg)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = cfg;
        Ok(None)
    }
}

/// Start the OS event tap, HID++ wake watcher, display-synced frame pump, and optional tiny tray icon.
/// Blocks the main thread until `control.request_quit()` or OS termination.
pub fn run_daemon(
    engine: Arc<Mutex<DetentEngine>>,
    control: Arc<dyn DaemonControl>,
    active_device_out: Arc<Mutex<Option<ProbedDevice>>>,
    opts: RunOptions,
) -> Result<(), PlatformError> {
    #[cfg(target_os = "macos")]
    {
        macos::run_daemon(engine, control, active_device_out, opts)
    }
    #[cfg(target_os = "linux")]
    {
        linux::run_daemon(engine, control, active_device_out, opts)
    }
    #[cfg(target_os = "windows")]
    {
        windows::run_daemon(engine, control, active_device_out, opts)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (engine, control, active_device_out, opts);
        Err(PlatformError::Unsupported {
            os: std::env::consts::OS,
            detail: "daemon runtime not implemented".to_string(),
        })
    }
}
