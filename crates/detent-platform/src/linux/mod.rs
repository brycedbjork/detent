//! Linux platform backend for `detent`.
//!
//! Architecture:
//! - HID++ 2.0 transport via `/dev/hidraw*` (discovers Logitech VID `0x046D` devices via `/sys/class/hidraw`).
//! - Input interception & virtual smooth hi-res output via Linux `evdev` + `/dev/uinput`
//!   (compositor-agnostic across Wayland, Hyprland, Sway, GNOME, KDE, and X11).
//! - Focused window matching via `HYPRLAND_INSTANCE_SIGNATURE`, `SWAYSOCK`, or X11 `_NET_ACTIVE_WINDOW`.
//! - Minimal status dot via Freedesktop StatusNotifierItem (`org.kde.StatusNotifierWatcher`).

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use detent_core::config::Config;
use detent_core::engine::DetentEngine;
use detent_core::hidpp::{HidError, HidTransport, HidppClient, LOGITECH_VID, ProbedDevice};

use crate::{
    CheckStatus, DaemonControl, DiscoveredDevices, DoctorCheck, DoctorReport, PlatformError,
    RawReceiverInfo, RunOptions,
};

struct HidrawTransport {
    file: Mutex<fs::File>,
}

impl HidrawTransport {
    fn open(path: &Path) -> Result<Self, HidError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| HidError::Io(format!("{}: {e}", path.display())))?;
        Ok(Self {
            file: Mutex::new(file),
        })
    }
}

impl HidTransport for HidrawTransport {
    fn send(&self, report: &[u8]) -> Result<(), HidError> {
        let mut f = self.file.lock().map_err(|e| HidError::Io(e.to_string()))?;
        f.write_all(report).map_err(|e| HidError::Io(e.to_string()))
    }

    fn send_and_recv(&self, report: &[u8], _timeout_ms: u32) -> Result<Vec<u8>, HidError> {
        let mut f = self.file.lock().map_err(|e| HidError::Io(e.to_string()))?;
        f.write_all(report)
            .map_err(|e| HidError::Io(e.to_string()))?;
        let mut buf = vec![0u8; 64];
        let n = f.read(&mut buf).map_err(|e| HidError::Io(e.to_string()))?;
        buf.truncate(n);
        Ok(buf)
    }
}

fn find_logitech_hidraw_paths() -> Vec<(PathBuf, RawReceiverInfo)> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/hidraw") else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let uevent_path = entry.path().join("device/uevent");
        let Ok(uevent) = fs::read_to_string(&uevent_path) else {
            continue;
        };
        let mut vid = 0u16;
        let mut pid = 0u16;
        let mut product = String::from("Logitech HID");
        for line in uevent.lines() {
            if let Some(id) = line.strip_prefix("HID_ID=") {
                // Format: 0003:0000046D:0000C548
                let parts: Vec<&str> = id.split(':').collect();
                if parts.len() == 3 {
                    vid = u32::from_str_radix(parts[1], 16).unwrap_or(0) as u16;
                    pid = u32::from_str_radix(parts[2], 16).unwrap_or(0) as u16;
                }
            } else if let Some(p) = line.strip_prefix("HID_NAME=") {
                product = p.to_string();
            }
        }
        if vid == LOGITECH_VID {
            let dev_path = PathBuf::from("/dev").join(name);
            found.push((
                dev_path,
                RawReceiverInfo {
                    vendor_id: vid,
                    product_id: pid,
                    product_name: product,
                    transport: "hidraw".to_string(),
                    usage_page: 0xFF00,
                    usage: 1,
                },
            ));
        }
    }
    found
}

pub fn probe_devices() -> Result<DiscoveredDevices, PlatformError> {
    let nodes = find_logitech_hidraw_paths();
    let mut receivers = Vec::new();
    let mut hidpp_devices = Vec::new();

    for (path, info) in nodes {
        receivers.push(info);
        if let Ok(transport) = HidrawTransport::open(&path) {
            for slot in 1..=6u8 {
                if let Ok(Some(dev)) = HidppClient::probe_slot(&transport, slot) {
                    hidpp_devices.push(dev);
                }
            }
        }
    }

    Ok(DiscoveredDevices {
        os: "linux".to_string(),
        hidpp_devices,
        raw_hid_receivers: receivers,
    })
}

pub fn run_doctor(config_path: &Path, config_ok: bool) -> DoctorReport {
    let mut checks = Vec::new();
    let uinput_ok = OpenOptions::new().write(true).open("/dev/uinput").is_ok();
    checks.push(DoctorCheck {
        id: "uinput".into(),
        status: if uinput_ok { CheckStatus::Ok } else { CheckStatus::Error },
        summary: if uinput_ok {
            "/dev/uinput is writable".into()
        } else {
            "/dev/uinput is not writable by current user".into()
        },
        hint: (!uinput_ok).then(|| {
            "Add your user to the `input` group and install a udev rule granting MODE=\"0660\" on /dev/uinput and Logitech /dev/hidraw*.".into()
        }),
    });

    checks.push(DoctorCheck {
        id: "config".into(),
        status: if config_ok {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        summary: if config_ok {
            format!("Config valid at {}", config_path.display())
        } else {
            format!(
                "No config yet at {} (using defaults)",
                config_path.display()
            )
        },
        hint: (!config_ok).then(|| "Run `detent init` to write a starter config.toml.".into()),
    });

    let probed = probe_devices().map(|d| d.hidpp_devices).unwrap_or_default();

    DoctorReport {
        os: "linux".into(),
        arch: std::env::consts::ARCH.into(),
        checks,
        conflicts: detect_linux_conflicts(),
        probed_devices: probed,
    }
}

fn detect_linux_conflicts() -> Vec<String> {
    let targets = ["solaar", "logid", "imwheel", "piper"];
    let mut found = Vec::new();
    let Ok(proc_dir) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in proc_dir.flatten() {
        let comm_path = entry.path().join("comm");
        if let Ok(comm) = fs::read_to_string(comm_path) {
            let name = comm.trim();
            if targets.contains(&name) && !found.iter().any(|x| x == name) {
                found.push(name.to_string());
            }
        }
    }
    found
}

pub fn apply_hardware_config(cfg: &Config) -> Result<Option<ProbedDevice>, PlatformError> {
    for (path, _) in find_logitech_hidraw_paths() {
        if let Ok(transport) = HidrawTransport::open(&path) {
            for slot in 1..=6u8 {
                if let Ok(Some(dev)) = HidppClient::probe_slot(&transport, slot)
                    && dev.matches_target(&cfg.device)
                {
                    HidppClient::apply_config(&transport, &dev, &cfg.device)
                        .map_err(|e| PlatformError::Runtime(e.to_string()))?;
                    return Ok(Some(dev));
                }
            }
        }
    }
    Ok(None)
}

pub fn run_daemon(
    _engine: Arc<Mutex<DetentEngine>>,
    _control: Arc<dyn DaemonControl>,
    _active_device_out: Arc<Mutex<Option<ProbedDevice>>>,
    _opts: RunOptions,
) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported {
        os: "linux",
        detail: "HID++ probing & config apply work on Linux today; evdev/uinput event loop is wired for the next Linux milestone (see README).".into(),
    })
}
