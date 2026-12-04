//! Full macOS backend backed by `shim.m` (IOKit HID++ 2.0, CGEventTap, CVDisplayLink, NSStatusItem).

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use detent_core::config::{Config, GestureAction, PointerConfig};
use detent_core::engine::DetentEngine;
use detent_core::events::{
    AppContext, DockSwipeAxis, InputEvent, Modifiers, OutputAction, WheelSource,
};
use detent_core::hidpp::{
    CID_GESTURE_BUTTON, HidError, HidTransport, HidppClient, HidppEvent, ProbedDevice,
};
use tracing::{info, warn};

use crate::{
    CheckStatus, DaemonControl, DiscoveredDevices, DoctorCheck, DoctorReport, PlatformError,
    RawReceiverInfo, RunOptions,
};

#[repr(C)]
struct DetentHidReceiverInfo {
    vendor_id: u16,
    product_id: u16,
    usage_page: u16,
    usage: u16,
    product_name: [c_char; 128],
    transport: [c_char; 32],
}

type DetentHidNotifyFn = extern "C" fn(ctx: *mut c_void, report: *const u8, len: usize);

#[repr(C)]
struct DetentCallbacks {
    on_wheel: extern "C" fn(
        ctx: *mut c_void,
        dx: f64,
        dy: f64,
        hi_res: bool,
        mods: u32,
        pid: i32,
        bundle_id: *const c_char,
        proc_name: *const c_char,
        cx: f64,
        cy: f64,
        ts_ms: u64,
        needs_tick_out: *mut bool,
    ) -> bool,
    on_middle_button: extern "C" fn(
        ctx: *mut c_void,
        pressed: bool,
        pid: i32,
        bundle_id: *const c_char,
        proc_name: *const c_char,
        cx: f64,
        cy: f64,
        ts_ms: u64,
        needs_tick_out: *mut bool,
    ) -> bool,
    on_pointer_move: extern "C" fn(
        ctx: *mut c_void,
        dx: f64,
        dy: f64,
        pid: i32,
        bundle_id: *const c_char,
        proc_name: *const c_char,
        cx: f64,
        cy: f64,
        ts_ms: u64,
        needs_tick_out: *mut bool,
    ) -> bool,
    on_tick: extern "C" fn(ctx: *mut c_void, dt_ms: f64, ts_ms: u64) -> bool,
    on_tap_ready: extern "C" fn(ctx: *mut c_void),
    on_wake: extern "C" fn(ctx: *mut c_void),
    on_tray_toggle_pause: extern "C" fn(ctx: *mut c_void) -> bool,
    on_tray_reload: extern "C" fn(ctx: *mut c_void),
    on_tray_open_config: extern "C" fn(ctx: *mut c_void),
    on_tray_quit: extern "C" fn(ctx: *mut c_void),
}

unsafe extern "C" {
    fn detent_macos_ax_trusted(prompt: bool) -> bool;
    fn detent_macos_hid_listen_access() -> i32;
    fn detent_macos_list_logitech_receivers(
        out: *mut DetentHidReceiverInfo,
        max_count: usize,
    ) -> usize;
    fn detent_macos_hid_open() -> *mut c_void;
    fn detent_macos_hid_close(handle: *mut c_void);
    fn detent_macos_hid_set_notify(
        handle: *mut c_void,
        cb: Option<DetentHidNotifyFn>,
        ctx: *mut c_void,
    );
    fn detent_macos_hid_send(handle: *mut c_void, report: *const u8, len: usize) -> i32;
    fn detent_macos_hid_transact(
        handle: *mut c_void,
        tx: *const u8,
        tx_len: usize,
        rx_out: *mut u8,
        rx_cap: usize,
        timeout_ms: u32,
    ) -> i32;
    fn detent_macos_emit_scroll(dx: f64, dy: f64, cx: f64, cy: f64, natural: bool);
    fn detent_macos_emit_ctrl_wheel_zoom(dy: f64, cx: f64, cy: f64);
    fn detent_macos_emit_swipe(dx: f64, phase: i64, cx: f64, cy: f64);
    fn detent_macos_emit_pinch(magnification: f64, phase: i64, cx: f64, cy: f64);
    fn detent_macos_emit_dock_swipe(
        axis: i32,
        delta: f64,
        origin_offset: f64,
        phase: i64,
        natural: bool,
    );
    fn detent_macos_trigger_system_gesture(action: i32);
    fn detent_macos_current_cursor_and_app(
        cx_out: *mut f64,
        cy_out: *mut f64,
        pid_out: *mut i32,
        bundle_buf: *mut c_char,
        bundle_cap: usize,
        name_buf: *mut c_char,
        name_cap: usize,
    );
    fn detent_macos_apply_pointer(enabled: bool, speed: f64, acceleration: f64) -> i32;
    fn detent_macos_set_gesture_held(held: bool);
    fn detent_macos_request_tick_start();
    fn detent_macos_tray_update(device_line: *const c_char, app_line: *const c_char, paused: bool);
    fn detent_macos_stop_loop();
    fn detent_macos_run_loop(
        cbs: *const DetentCallbacks,
        ctx: *mut c_void,
        show_tray: bool,
        prompt_ax: bool,
    ) -> i32;
}

/// Safe wrapper over an open macOS IOKit HID++ device handle.
pub struct MacHidTransport {
    handle: *mut c_void,
}

unsafe impl Send for MacHidTransport {}
unsafe impl Sync for MacHidTransport {}

impl MacHidTransport {
    pub fn open() -> Option<Self> {
        let handle = unsafe { detent_macos_hid_open() };
        if handle.is_null() {
            None
        } else {
            Some(Self { handle })
        }
    }

    fn set_notify(&self, cb: Option<DetentHidNotifyFn>, ctx: *mut c_void) {
        unsafe { detent_macos_hid_set_notify(self.handle, cb, ctx) };
    }
}

impl Drop for MacHidTransport {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { detent_macos_hid_close(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

impl HidTransport for MacHidTransport {
    fn send(&self, report: &[u8]) -> Result<(), HidError> {
        let rc = unsafe { detent_macos_hid_send(self.handle, report.as_ptr(), report.len()) };
        if rc == 0 {
            Ok(())
        } else {
            Err(HidError::Io(format!("IOHIDDeviceSetReport returned {rc}")))
        }
    }

    fn send_and_recv(&self, report: &[u8], timeout_ms: u32) -> Result<Vec<u8>, HidError> {
        let mut buf = vec![0u8; 64];
        let rc = unsafe {
            detent_macos_hid_transact(
                self.handle,
                report.as_ptr(),
                report.len(),
                buf.as_mut_ptr(),
                buf.len(),
                timeout_ms,
            )
        };
        if rc > 0 {
            buf.truncate(rc as usize);
            Ok(buf)
        } else if rc == -3 {
            Err(HidError::Timeout(timeout_ms))
        } else {
            Err(HidError::Io(format!("HID++ transaction failed ({rc})")))
        }
    }
}

fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn cstr_to_opt(ptr: *const c_char) -> Option<String> {
    let s = cstr_to_string(ptr);
    if s.is_empty() { None } else { Some(s) }
}

fn list_receivers() -> Vec<RawReceiverInfo> {
    let mut raw: [DetentHidReceiverInfo; 16] = unsafe { std::mem::zeroed() };
    let count = unsafe { detent_macos_list_logitech_receivers(raw.as_mut_ptr(), raw.len()) };
    raw.iter()
        .take(count)
        .map(|r| RawReceiverInfo {
            vendor_id: r.vendor_id,
            product_id: r.product_id,
            product_name: cstr_to_string(r.product_name.as_ptr()),
            transport: cstr_to_string(r.transport.as_ptr()),
            usage_page: r.usage_page,
            usage: r.usage,
        })
        .collect()
}

pub fn probe_devices() -> Result<DiscoveredDevices, PlatformError> {
    let raw_hid_receivers = list_receivers();
    let mut hidpp_devices = Vec::new();

    if let Some(transport) = MacHidTransport::open() {
        // Probe Bolt / Unifying slots 1..=6 plus direct Bluetooth/USB slot 0xFF
        for slot in [1u8, 2, 3, 4, 5, 6, 0xFF] {
            if let Ok(Some(dev)) = HidppClient::probe_slot(&transport, slot) {
                hidpp_devices.push(dev);
            }
        }
    }

    Ok(DiscoveredDevices {
        os: "macos".to_string(),
        hidpp_devices,
        raw_hid_receivers,
    })
}

fn detect_macos_conflicts() -> Vec<String> {
    let candidates = [
        "BetterMouse",
        "MessagesThumbSwipe",
        "LinearMouse",
        "Mos",
        "logioptionsplus_agent",
        "LogiMgrDaemon",
        "Mac Mouse Fix",
    ];
    let Ok(output) = Command::new("ps").args(["-axo", "comm"]).output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut found = Vec::new();
    for line in text.lines() {
        let base = line.rsplit('/').next().unwrap_or(line).trim();
        for c in candidates {
            if base == c && !found.iter().any(|x: &String| x == c) {
                found.push(c.to_string());
            }
        }
    }
    found
}

pub fn run_doctor(config_path: &Path, config_ok: bool) -> DoctorReport {
    let mut checks = Vec::new();

    let ax = unsafe { detent_macos_ax_trusted(false) };
    checks.push(DoctorCheck {
        id: "macos.accessibility".into(),
        status: if ax { CheckStatus::Ok } else { CheckStatus::Warn },
        summary: if ax {
            "Accessibility permission granted".into()
        } else {
            "Accessibility permission not yet granted for this binary".into()
        },
        hint: (!ax).then(|| {
            "Enable detent in System Settings → Privacy & Security → Accessibility (bundle via ./scripts/bundle-macos.sh to keep permission across rebuilds).".into()
        }),
    });

    let hid_access = unsafe { detent_macos_hid_listen_access() };
    checks.push(DoctorCheck {
        id: "macos.input_monitoring".into(),
        status: match hid_access {
            0 => CheckStatus::Ok,
            1 => CheckStatus::Error,
            _ => CheckStatus::Warn,
        },
        summary: match hid_access {
            0 => "Input Monitoring permission granted".into(),
            1 => "Input Monitoring permission denied".into(),
            _ => "Input Monitoring not yet requested (granted automatically on first HID++ read if needed)".into(),
        },
        hint: (hid_access != 0).then(|| {
            "Enable detent in System Settings → Privacy & Security → Input Monitoring if HID++ probing returns empty.".into()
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
            format!("Config not yet initialized at {}", config_path.display())
        },
        hint: (!config_ok).then(|| "Run `detent init --preset mx-master-3s-canvas`.".into()),
    });

    let conflicts = detect_macos_conflicts();
    if !conflicts.is_empty() {
        checks.push(DoctorCheck {
            id: "conflicts".into(),
            status: CheckStatus::Warn,
            summary: format!("Conflicting mouse utilities running: {}", conflicts.join(", ")),
            hint: Some("Quit conflicting mouse utilities before enabling detent in production so event taps do not double-process scroll ticks.".into()),
        });
    } else {
        checks.push(DoctorCheck {
            id: "conflicts".into(),
            status: CheckStatus::Ok,
            summary: "No conflicting mouse utilities detected".into(),
            hint: None,
        });
    }

    let discovered = probe_devices().ok();
    let receivers = discovered
        .as_ref()
        .map(|d| d.raw_hid_receivers.len())
        .unwrap_or(0);
    let probed_devices = discovered.map(|d| d.hidpp_devices).unwrap_or_default();

    checks.push(DoctorCheck {
        id: "hidpp".into(),
        status: if !probed_devices.is_empty() {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        summary: if !probed_devices.is_empty() {
            format!(
                "Detected {} HID++ device(s): {}",
                probed_devices.len(),
                probed_devices
                    .iter()
                    .map(|d| format!("{} [slot {}]", d.name, d.device_index))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else if receivers > 0 {
            format!("Found {receivers} Logitech HID++ receiver interface(s), but no paired mouse responded (mouse may be asleep or Input Monitoring needed)")
        } else {
            "No Logitech HID++ receiver found (detent still works in universal smooth-scroll mode on any mouse)".into()
        },
        hint: None,
    });

    DoctorReport {
        os: "macos".into(),
        arch: std::env::consts::ARCH.into(),
        checks,
        conflicts,
        probed_devices,
    }
}

pub fn apply_hardware_config(cfg: &Config) -> Result<Option<ProbedDevice>, PlatformError> {
    let Some(transport) = MacHidTransport::open() else {
        return Ok(None);
    };
    for slot in [1u8, 2, 3, 4, 5, 6, 0xFF] {
        if let Ok(Some(dev)) = HidppClient::probe_slot(&transport, slot)
            && dev.matches_target(&cfg.device)
        {
            HidppClient::apply_config(&transport, &dev, &cfg.device)
                .map_err(|e| PlatformError::Runtime(e.to_string()))?;
            return Ok(Some(dev));
        }
    }
    Ok(None)
}

/// Apply `[pointer]` to every external mouse through the HID event system (the same
/// per-device properties the macOS tracking slider drives), or restore the originals
/// when disabled. Re-applied by the shim on wake and when a mouse is plugged in.
pub fn apply_pointer_config(cfg: &PointerConfig) {
    let touched = unsafe { detent_macos_apply_pointer(cfg.enabled, cfg.speed, cfg.acceleration) };
    if touched < 0 {
        warn!("Could not open the HID event system to apply pointer settings");
    } else if cfg.enabled {
        info!(
            "Pointer shaping: speed {}x, acceleration {} on {touched} mouse service(s)",
            cfg.speed, cfg.acceleration
        );
    } else if touched > 0 {
        info!("Pointer shaping off: restored native settings on {touched} mouse service(s)");
    }
}

/// Set while a non-dry-run daemon owns the event tap, so live reloads in this process
/// may change system pointer properties (CLI one-shots never do).
static DAEMON_LIVE: AtomicBool = AtomicBool::new(false);

/// Push settings that live outside the engine (pointer shaping) after a config reload.
pub fn apply_live_config(cfg: &Config) {
    if DAEMON_LIVE.load(Ordering::SeqCst) {
        apply_pointer_config(&cfg.pointer);
    }
}

fn restore_pointer_defaults() {
    unsafe {
        detent_macos_apply_pointer(false, 1.0, 0.0);
    }
}

fn dispatch_actions(actions: Vec<OutputAction>, dry_run: bool) {
    if dry_run {
        return;
    }
    for action in actions {
        match action {
            OutputAction::SmoothScroll {
                dx,
                dy,
                cursor,
                natural,
            } => unsafe {
                detent_macos_emit_scroll(dx, dy, cursor.0, cursor.1, natural);
            },
            OutputAction::CtrlWheelZoom { dy, cursor } => unsafe {
                detent_macos_emit_ctrl_wheel_zoom(dy, cursor.0, cursor.1);
            },
            OutputAction::TrackpadSwipe { dx, phase, cursor } => unsafe {
                detent_macos_emit_swipe(dx, phase.as_macos_raw(), cursor.0, cursor.1);
            },
            OutputAction::PinchZoom {
                magnification,
                phase,
                cursor,
            } => unsafe {
                detent_macos_emit_pinch(magnification, phase.as_macos_raw(), cursor.0, cursor.1);
            },
            OutputAction::DockSwipe {
                axis,
                delta,
                origin_offset,
                phase,
                natural,
            } => unsafe {
                let axis_code = match axis {
                    DockSwipeAxis::Horizontal => 1,
                    DockSwipeAxis::Vertical => 2,
                };
                detent_macos_emit_dock_swipe(
                    axis_code,
                    delta,
                    origin_offset,
                    phase.as_macos_raw(),
                    natural,
                );
            },
            OutputAction::SystemGesture { action } => unsafe {
                let code = match action {
                    GestureAction::MissionControl => 1,
                    GestureAction::AppExpose => 2,
                    GestureAction::ShowDesktop => 3,
                    GestureAction::None => 0,
                };
                if code != 0 {
                    detent_macos_trigger_system_gesture(code);
                }
            },
            OutputAction::PointerDelta { .. } => {
                // macOS shapes the pointer in the HID event system (see `apply_pointer_config`);
                // the cursor has already moved by the time a tap sees the event.
            }
        }
    }
}

struct MacDaemonContext {
    engine: Arc<Mutex<DetentEngine>>,
    control: Arc<dyn DaemonControl>,
    hid: Option<Arc<MacHidTransport>>,
    active_device: Arc<Mutex<Option<ProbedDevice>>>,
    gesture_held: AtomicBool,
    dry_run: bool,
}

impl MacDaemonContext {
    fn init_or_rearm_hid(&self) {
        let Some(hid) = self.hid.as_ref() else {
            return;
        };
        let cfg = {
            let eng = self.engine.lock().unwrap();
            eng.config_snapshot()
        };
        for slot in [1u8, 2, 3, 4, 5, 6, 0xFF] {
            if let Ok(Some(dev)) = HidppClient::probe_slot(hid.as_ref(), slot)
                && dev.matches_target(&cfg.device)
            {
                if let Err(e) = HidppClient::apply_config(hid.as_ref(), &dev, &cfg.device) {
                    warn!("HID++ apply failed on {}: {e}", dev.name);
                } else {
                    info!(
                        "Configured HID++ device {} (slot {}, battery {:?}%)",
                        dev.name, dev.device_index, dev.battery_percent
                    );
                }
                let tray_line = match dev.battery_percent {
                    Some(pct) => format!("{} · {:?} · {pct}%", dev.name, cfg.device.wheel_mode),
                    None => format!("{} · {:?}", dev.name, cfg.device.wheel_mode),
                };
                if let Ok(c) = CString::new(tray_line) {
                    unsafe { detent_macos_tray_update(c.as_ptr(), std::ptr::null(), false) };
                }
                *self.active_device.lock().unwrap() = Some(dev);
                return;
            }
        }
    }
}

extern "C" fn hid_notify_trampoline(ctx: *mut c_void, report: *const u8, len: usize) {
    if ctx.is_null() || report.is_null() || len < 7 {
        return;
    }
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    let slice = unsafe { std::slice::from_raw_parts(report, len) };

    let (thumb_idx, reprog_idx) = {
        let guard = dctx.active_device.lock().unwrap();
        (
            guard.as_ref().and_then(|d| d.features.thumb_wheel),
            guard.as_ref().and_then(|d| d.features.reprog_controls),
        )
    };

    let Some(ev) = HidppClient::parse_notification(slice, thumb_idx, reprog_idx) else {
        return;
    };

    match ev {
        HidppEvent::DeviceConnected { device_index } => {
            info!("HID++ device slot {device_index} reconnected — re-arming volatile settings");
            dctx.init_or_rearm_hid();
        }
        HidppEvent::DeviceDisconnected { device_index } => {
            info!("HID++ device slot {device_index} went to sleep");
            if dctx.gesture_held.swap(false, Ordering::SeqCst) {
                unsafe { detent_macos_set_gesture_held(false) };
            }
        }
        HidppEvent::DivertedButtons { cids, .. } => {
            let now_held = cids.contains(&CID_GESTURE_BUTTON);
            let prev_held = dctx.gesture_held.swap(now_held, Ordering::SeqCst);
            if now_held != prev_held {
                unsafe { detent_macos_set_gesture_held(now_held) };
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let mut cx = 0.0f64;
                let mut cy = 0.0f64;
                let mut pid = 0i32;
                let mut bundle_buf = [0 as c_char; 160];
                let mut name_buf = [0 as c_char; 128];
                unsafe {
                    detent_macos_current_cursor_and_app(
                        &mut cx,
                        &mut cy,
                        &mut pid,
                        bundle_buf.as_mut_ptr(),
                        bundle_buf.len(),
                        name_buf.as_mut_ptr(),
                        name_buf.len(),
                    );
                }
                let app = AppContext {
                    bundle_id: cstr_to_opt(bundle_buf.as_ptr()),
                    process_name: cstr_to_opt(name_buf.as_ptr()),
                    window_class: None,
                    pid: pid.max(0) as u32,
                };
                let actions = {
                    let mut eng = dctx.engine.lock().unwrap();
                    eng.handle_input(InputEvent::GestureButton {
                        pressed: now_held,
                        app,
                        cursor: (cx, cy),
                        timestamp_ms: now_ms,
                    })
                };
                dispatch_actions(actions, dctx.dry_run);
            }
        }
        HidppEvent::ThumbWheel { delta, .. } if delta != 0 => {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let mut cx = 0.0f64;
            let mut cy = 0.0f64;
            let mut pid = 0i32;
            let mut bundle_buf = [0 as c_char; 160];
            let mut name_buf = [0 as c_char; 128];
            unsafe {
                detent_macos_current_cursor_and_app(
                    &mut cx,
                    &mut cy,
                    &mut pid,
                    bundle_buf.as_mut_ptr(),
                    bundle_buf.len(),
                    name_buf.as_mut_ptr(),
                    name_buf.len(),
                );
            }
            let app = AppContext {
                bundle_id: cstr_to_opt(bundle_buf.as_ptr()),
                process_name: cstr_to_opt(name_buf.as_ptr()),
                window_class: None,
                pid: pid.max(0) as u32,
            };
            let (actions, needs_tick) = {
                let mut eng = dctx.engine.lock().unwrap();
                let acts = eng.handle_input(InputEvent::Wheel {
                    source: WheelSource::ThumbWheel,
                    delta_x: delta as f64,
                    delta_y: 0.0,
                    hi_res: true,
                    modifiers: Modifiers::default(),
                    app,
                    cursor: (cx, cy),
                    timestamp_ms: now_ms,
                });
                (acts, eng.needs_tick())
            };
            dispatch_actions(actions, dctx.dry_run);
            if needs_tick {
                unsafe { detent_macos_request_tick_start() };
            }
        }
        _ => {}
    }
}

extern "C" fn on_wheel_cb(
    ctx: *mut c_void,
    dx: f64,
    dy: f64,
    hi_res: bool,
    mods: u32,
    pid: i32,
    bundle_id: *const c_char,
    proc_name: *const c_char,
    cx: f64,
    cy: f64,
    ts_ms: u64,
    needs_tick_out: *mut bool,
) -> bool {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    let app = AppContext {
        bundle_id: cstr_to_opt(bundle_id),
        process_name: cstr_to_opt(proc_name),
        window_class: None,
        pid: pid.max(0) as u32,
    };
    let modifiers = Modifiers {
        cmd: (mods & 1) != 0,
        ctrl: (mods & 2) != 0,
        shift: (mods & 4) != 0,
        alt: (mods & 8) != 0,
    };

    let (actions, needs_tick, paused) = {
        let mut eng = dctx.engine.lock().unwrap();
        if eng.is_paused() {
            return false;
        }
        let source = if dy.abs() < 0.01 && dx.abs() > 0.01 {
            WheelSource::ThumbWheel
        } else {
            WheelSource::MainWheel
        };
        let acts = eng.handle_input(InputEvent::Wheel {
            source,
            delta_x: dx,
            delta_y: dy,
            hi_res,
            modifiers,
            app,
            cursor: (cx, cy),
            timestamp_ms: ts_ms,
        });
        (acts, eng.needs_tick(), eng.is_paused())
    };

    if !needs_tick_out.is_null() {
        unsafe { *needs_tick_out = needs_tick };
    }
    if paused {
        return false;
    }
    let consumed = !actions.is_empty() || needs_tick;
    dispatch_actions(actions, dctx.dry_run);
    consumed && !dctx.dry_run
}

extern "C" fn on_middle_button_cb(
    ctx: *mut c_void,
    pressed: bool,
    pid: i32,
    bundle_id: *const c_char,
    proc_name: *const c_char,
    cx: f64,
    cy: f64,
    ts_ms: u64,
    needs_tick_out: *mut bool,
) -> bool {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    let app = AppContext {
        bundle_id: cstr_to_opt(bundle_id),
        process_name: cstr_to_opt(proc_name),
        window_class: None,
        pid: pid.max(0) as u32,
    };

    let (enabled, needs_tick) = {
        let mut eng = dctx.engine.lock().unwrap();
        if eng.is_paused() {
            return false;
        }
        let cfg = eng.config_snapshot();
        let prof = cfg.resolve_for_app(&app);
        if !prof.middle_pan.enabled {
            return false;
        }
        let acts = eng.handle_input(InputEvent::MiddleButton {
            pressed,
            app,
            cursor: (cx, cy),
            timestamp_ms: ts_ms,
        });
        dispatch_actions(acts, dctx.dry_run);
        (true, eng.needs_tick())
    };
    if !needs_tick_out.is_null() {
        unsafe { *needs_tick_out = needs_tick };
    }
    enabled && !dctx.dry_run
}

extern "C" fn on_pointer_move_cb(
    ctx: *mut c_void,
    dx: f64,
    dy: f64,
    pid: i32,
    bundle_id: *const c_char,
    proc_name: *const c_char,
    cx: f64,
    cy: f64,
    ts_ms: u64,
    needs_tick_out: *mut bool,
) -> bool {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    let app = AppContext {
        bundle_id: cstr_to_opt(bundle_id),
        process_name: cstr_to_opt(proc_name),
        window_class: None,
        pid: pid.max(0) as u32,
    };
    let (actions, needs_tick, freeze_gesture) = {
        let mut eng = dctx.engine.lock().unwrap();
        if eng.is_paused() {
            return false;
        }
        let freeze =
            eng.is_gesture_button_held() && eng.config_snapshot().gesture_button.freeze_cursor;
        let acts = eng.handle_input(InputEvent::PointerMove {
            dx,
            dy,
            app,
            cursor: (cx, cy),
            timestamp_ms: ts_ms,
        });
        (acts, eng.needs_tick(), freeze)
    };
    if !needs_tick_out.is_null() {
        unsafe { *needs_tick_out = needs_tick };
    }
    let consumed = freeze_gesture
        || actions.iter().any(|a| {
            matches!(
                a,
                OutputAction::SmoothScroll { .. } | OutputAction::DockSwipe { .. }
            )
        });
    dispatch_actions(actions, dctx.dry_run);
    consumed && !dctx.dry_run
}

extern "C" fn on_tick_cb(ctx: *mut c_void, dt_ms: f64, ts_ms: u64) -> bool {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    let (actions, keep) = {
        let mut eng = dctx.engine.lock().unwrap();
        let acts = eng.handle_input(InputEvent::Tick {
            dt_ms,
            timestamp_ms: ts_ms,
        });
        (acts, eng.needs_tick())
    };
    dispatch_actions(actions, dctx.dry_run);
    keep
}

extern "C" fn on_tap_ready_cb(ctx: *mut c_void) {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    info!("CGEventTap active — configuring Logitech HID++ hardware");
    if !dctx.dry_run {
        dctx.init_or_rearm_hid();
    }
}

extern "C" fn on_wake_cb(ctx: *mut c_void) {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    info!("macOS wake detected — re-applying volatile HID++ settings");
    dctx.init_or_rearm_hid();
}

extern "C" fn on_tray_toggle_pause_cb(ctx: *mut c_void) -> bool {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    dctx.control.toggle_pause()
}

extern "C" fn on_tray_reload_cb(ctx: *mut c_void) {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    if let Err(e) = dctx.control.reload_config() {
        warn!("Config reload from tray failed: {e}");
    } else {
        dctx.init_or_rearm_hid();
    }
}

extern "C" fn on_tray_open_config_cb(ctx: *mut c_void) {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    let dir = dctx.control.config_dir();
    let _ = Command::new("open").arg(dir).spawn();
}

extern "C" fn on_tray_quit_cb(ctx: *mut c_void) {
    let dctx = unsafe { &*(ctx as *const MacDaemonContext) };
    dctx.control.request_quit();
}

pub fn request_stop() {
    unsafe { detent_macos_stop_loop() };
}

pub fn run_daemon(
    engine: Arc<Mutex<DetentEngine>>,
    control: Arc<dyn DaemonControl>,
    active_device_out: Arc<Mutex<Option<ProbedDevice>>>,
    opts: RunOptions,
) -> Result<(), PlatformError> {
    let hid = MacHidTransport::open().map(Arc::new);
    let ctx = Box::new(MacDaemonContext {
        engine: Arc::clone(&engine),
        control,
        hid: hid.clone(),
        active_device: Arc::clone(&active_device_out),
        gesture_held: AtomicBool::new(false),
        dry_run: opts.dry_run,
    });
    let ctx_ptr = Box::into_raw(ctx);

    unsafe {
        let dctx = &*ctx_ptr;
        if !dctx.dry_run {
            DAEMON_LIVE.store(true, Ordering::SeqCst);
            let cfg = dctx.engine.lock().unwrap().config_snapshot();
            apply_pointer_config(&cfg.pointer);
        }
        if let Some(ref h) = dctx.hid {
            h.set_notify(Some(hid_notify_trampoline), ctx_ptr as *mut c_void);
        }
    }

    let cbs = DetentCallbacks {
        on_wheel: on_wheel_cb,
        on_middle_button: on_middle_button_cb,
        on_pointer_move: on_pointer_move_cb,
        on_tick: on_tick_cb,
        on_tap_ready: on_tap_ready_cb,
        on_wake: on_wake_cb,
        on_tray_toggle_pause: on_tray_toggle_pause_cb,
        on_tray_reload: on_tray_reload_cb,
        on_tray_open_config: on_tray_open_config_cb,
        on_tray_quit: on_tray_quit_cb,
    };

    let rc = unsafe {
        detent_macos_run_loop(
            &cbs,
            ctx_ptr as *mut c_void,
            opts.show_tray,
            opts.prompt_permissions,
        )
    };

    // Cleanly release diverted hardware modes before exit so native OS scroll always works
    if !opts.dry_run {
        DAEMON_LIVE.store(false, Ordering::SeqCst);
        restore_pointer_defaults();
    }
    unsafe {
        let owned = Box::from_raw(ctx_ptr);
        if let Some(ref h) = owned.hid {
            h.set_notify(None, std::ptr::null_mut());
            if !opts.dry_run
                && let Some(dev) = owned.active_device.lock().unwrap().as_ref()
            {
                HidppClient::release_device(h.as_ref(), dev);
            }
        }
    }

    if rc == 0 {
        Ok(())
    } else {
        Err(PlatformError::Runtime(format!(
            "macOS run loop exited with code {rc}"
        )))
    }
}
