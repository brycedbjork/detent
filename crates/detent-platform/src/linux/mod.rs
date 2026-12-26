//! Linux platform backend for `detent`.
//!
//! Full production architecture (compositor-agnostic across Hyprland/Omarchy, Sway, GNOME, KDE, X11):
//! - HID++ 2.0 transport via `/dev/hidraw*` (filters Logitech VID `0x046D` report descriptors for
//!   `0xFF00` Bolt/Unifying or `0xFF43` Bluetooth vendor pages, with `poll(2)` timeouts, async
//!   notification thread for `0x2150` thumb wheel, `0x1B04` gesture button, and `0x41` wake/reconnect).
//! - Input interception & 120Hz smooth hi-res output via Linux `evdev` (`EVIOCGRAB` on physical mice
//!   only — never laptop touchpads or keyboards) + virtual `/dev/uinput` mouse (`REL_WHEEL_HI_RES`,
//!   `REL_HWHEEL_HI_RES`, `REL_WHEEL`, `REL_HWHEEL`, buttons, and `KEY_LEFTCTRL` for smooth zoom).
//! - Passive read-only keyboard modifier monitoring (`Ctrl`, `Shift`, `Alt`, `Super`) without grabbing.
//! - Hyprland IPC socket (`.socket.sock`) for live focused window class (`[[apps]]` matching) and
//!   workspace/scratchpad gesture button dispatches.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use detent_core::config::{Config, GestureAction};
use detent_core::engine::DetentEngine;
use detent_core::events::{
    AppContext, DockSwipeAxis, GesturePhase, InputEvent, Modifiers, OutputAction, WheelSource,
};
use detent_core::hidpp::{
    HidError, HidTransport, HidppClient, HidppEvent, LOGITECH_VID, ProbedDevice,
};
use tracing::{info, warn};

use crate::{
    CheckStatus, DaemonControl, DiscoveredDevices, DoctorCheck, DoctorReport, PlatformError,
    RawReceiverInfo, RunOptions,
};

// ============================================================================
// Linux Kernel evdev / uinput ABI Constants
// ============================================================================

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const SYN_REPORT: u16 = 0x00;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;
const BTN_FORWARD: u16 = 0x115;
const BTN_BACK: u16 = 0x116;
const BTN_TASK: u16 = 0x117;

const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_RIGHTSHIFT: u16 = 54;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_RIGHTALT: u16 = 100;
const KEY_LEFTMETA: u16 = 125;
const KEY_RIGHTMETA: u16 = 126;

const ABS_MT_POSITION_X: usize = 0x35;

const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;

const BUS_VIRTUAL: u16 = 0x06;
const VIRTUAL_DEVICE_NAME: &str = "detent virtual mouse";

// Modifier state bitmask shared across keyboard watcher, evdev loop, and uinput emitter
const MOD_LCTRL: u8 = 1 << 0;
const MOD_RCTRL: u8 = 1 << 1;
const MOD_LSHIFT: u8 = 1 << 2;
const MOD_RSHIFT: u8 = 1 << 3;
const MOD_LALT: u8 = 1 << 4;
const MOD_RALT: u8 = 1 << 5;
const MOD_LMETA: u8 = 1 << 6;
const MOD_RMETA: u8 = 1 << 7;

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEventRaw {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [libc::c_char; 80],
    ff_effects_max: u32,
}

static STOP_FLAG: AtomicBool = AtomicBool::new(false);
static HIDPP_HIRES_ARMED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_FLAG.store(true, Ordering::SeqCst);
}

pub fn request_stop() {
    STOP_FLAG.store(true, Ordering::SeqCst);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ============================================================================
// HID++ 2.0 Transport over Linux /dev/hidraw*
// ============================================================================

fn descriptor_has_hidpp_page(desc: &[u8]) -> Option<u16> {
    // HID Report Descriptor Usage Page (2-byte item 0x06, lo, hi)
    for win in desc.windows(3) {
        if win[0] == 0x06 && win[2] == 0xFF && (win[1] == 0x00 || win[1] == 0x43) {
            return Some(u16::from_le_bytes([win[1], win[2]]));
        }
    }
    None
}

fn find_logitech_hidraw_paths() -> Vec<(PathBuf, RawReceiverInfo)> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/hidraw") else {
        return found;
    };
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|e| e.file_name());

    for entry in items {
        let name = entry.file_name();
        let dev_dir = entry.path().join("device");
        let Ok(uevent) = fs::read_to_string(dev_dir.join("uevent")) else {
            continue;
        };
        let mut vid = 0u16;
        let mut pid = 0u16;
        let mut product = String::from("Logitech HID");
        for line in uevent.lines() {
            if let Some(id) = line.strip_prefix("HID_ID=") {
                let parts: Vec<&str> = id.split(':').collect();
                if parts.len() == 3 {
                    vid = u32::from_str_radix(parts[1], 16).unwrap_or(0) as u16;
                    pid = u32::from_str_radix(parts[2], 16).unwrap_or(0) as u16;
                }
            } else if let Some(p) = line.strip_prefix("HID_NAME=") {
                product = p.to_string();
            }
        }
        if vid != LOGITECH_VID {
            continue;
        }

        // Only match actual HID++ vendor interfaces (0xFF00 Bolt/Unifying or 0xFF43 Bluetooth)
        let usage_page = fs::read(dev_dir.join("report_descriptor"))
            .ok()
            .and_then(|bytes| descriptor_has_hidpp_page(&bytes));
        let Some(page) = usage_page else {
            continue;
        };

        let dev_path = PathBuf::from("/dev").join(name);
        found.push((
            dev_path,
            RawReceiverInfo {
                vendor_id: vid,
                product_id: pid,
                product_name: product,
                transport: "hidraw".to_string(),
                usage_page: page,
                usage: 1,
            },
        ));
    }
    found
}

fn open_nonblocking_rw(path: &Path) -> Result<OwnedFd, HidError> {
    let c_path = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|e| HidError::Io(e.to_string()))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(HidError::Io(format!("{}: {err}", path.display())));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn write_all_fd(fd: RawFd, data: &[u8]) -> Result<(), HidError> {
    let mut written = 0;
    while written < data.len() {
        let rc = unsafe {
            libc::write(
                fd,
                data[written..].as_ptr() as *const libc::c_void,
                data.len() - written,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(HidError::Io(err.to_string()));
        }
        written += rc as usize;
    }
    Ok(())
}

fn read_fd_with_timeout(fd: RawFd, buf: &mut [u8], timeout_ms: i32) -> Result<usize, HidError> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        return Err(HidError::Io(err.to_string()));
    }
    if rc == 0 {
        return Err(HidError::Timeout(timeout_ms.max(0) as u32));
    }
    if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
        return Err(HidError::Io("hidraw device disconnected".into()));
    }
    let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if n < 0 {
        let err = std::io::Error::last_os_error();
        return Err(HidError::Io(err.to_string()));
    }
    Ok(n as usize)
}

fn matches_hidpp_reply(report: &[u8], expect_dev: u8, expect_feat: u8, expect_sw: u8) -> bool {
    if report.len() < 7 || (report[0] != 0x10 && report[0] != 0x11) {
        return false;
    }
    let dev = report[1];
    let feat = report[2];
    let sw = report[3] & 0x0F;
    let is_err = feat == 0xFF || feat == 0x8F;
    let is_bolt_reg = expect_dev == 0xFF
        && (expect_feat == 0x80 || expect_feat == 0x81 || expect_feat == 0x83)
        && dev == 0xFF;
    if is_bolt_reg {
        feat == expect_feat || is_err
    } else {
        dev == expect_dev && ((feat == expect_feat && sw == expect_sw) || is_err)
    }
}

/// Simple synchronous hidraw transport for one-shot CLI commands (`devices`, `doctor`, `clutch`).
struct SyncHidrawTransport {
    fd: Mutex<OwnedFd>,
}

impl SyncHidrawTransport {
    fn open(path: &Path) -> Result<Self, HidError> {
        Ok(Self {
            fd: Mutex::new(open_nonblocking_rw(path)?),
        })
    }
}

impl HidTransport for SyncHidrawTransport {
    fn send(&self, report: &[u8]) -> Result<(), HidError> {
        let fd = self.fd.lock().map_err(|e| HidError::Io(e.to_string()))?;
        write_all_fd(fd.as_raw_fd(), report)
    }

    fn send_and_recv(&self, report: &[u8], timeout_ms: u32) -> Result<Vec<u8>, HidError> {
        if report.len() < 7 {
            return Err(HidError::Malformed);
        }
        let fd = self.fd.lock().map_err(|e| HidError::Io(e.to_string()))?;
        let raw = fd.as_raw_fd();

        // Drain any stale queued notifications before issuing request
        let mut drain = [0u8; 64];
        while unsafe { libc::read(raw, drain.as_mut_ptr() as *mut libc::c_void, drain.len()) } > 0 {
        }

        write_all_fd(raw, report)?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        let expect_dev = report[1];
        let expect_feat = report[2];
        let expect_sw = report[3] & 0x0F;

        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(HidError::Timeout(timeout_ms));
            }
            let mut buf = vec![0u8; 64];
            let n =
                read_fd_with_timeout(raw, &mut buf, rem.as_millis().min(i32::MAX as u128) as i32)?;
            buf.truncate(n);
            if matches_hidpp_reply(&buf, expect_dev, expect_feat, expect_sw) {
                return Ok(buf);
            }
        }
    }
}

/// Daemon-mode hidraw transport that pairs a continuous async notification reader thread with
/// synchronous HID++ request/reply transactions on the same device.
struct AsyncHidrawMailbox {
    waiting: bool,
    expect_dev: u8,
    expect_feat: u8,
    expect_sw: u8,
    reply: Option<Vec<u8>>,
}

struct AsyncHidrawTransport {
    fd: OwnedFd,
    tx_lock: Mutex<()>,
    mailbox: Mutex<AsyncHidrawMailbox>,
    cond: Condvar,
}

impl AsyncHidrawTransport {
    fn open(path: &Path) -> Result<Arc<Self>, HidError> {
        let fd = open_nonblocking_rw(path)?;
        Ok(Arc::new(Self {
            fd,
            tx_lock: Mutex::new(()),
            mailbox: Mutex::new(AsyncHidrawMailbox {
                waiting: false,
                expect_dev: 0,
                expect_feat: 0,
                expect_sw: 0,
                reply: None,
            }),
            cond: Condvar::new(),
        }))
    }

    fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Feed a packet read by the background reader thread; returns `true` if consumed as a reply.
    fn deliver_incoming(&self, packet: &[u8]) -> bool {
        let mut mb = self.mailbox.lock().unwrap();
        if mb.waiting && matches_hidpp_reply(packet, mb.expect_dev, mb.expect_feat, mb.expect_sw) {
            mb.reply = Some(packet.to_vec());
            mb.waiting = false;
            self.cond.notify_all();
            return true;
        }
        false
    }
}

impl HidTransport for AsyncHidrawTransport {
    fn send(&self, report: &[u8]) -> Result<(), HidError> {
        let _guard = self
            .tx_lock
            .lock()
            .map_err(|e| HidError::Io(e.to_string()))?;
        write_all_fd(self.fd.as_raw_fd(), report)
    }

    fn send_and_recv(&self, report: &[u8], timeout_ms: u32) -> Result<Vec<u8>, HidError> {
        if report.len() < 7 {
            return Err(HidError::Malformed);
        }
        let _guard = self
            .tx_lock
            .lock()
            .map_err(|e| HidError::Io(e.to_string()))?;
        {
            let mut mb = self.mailbox.lock().unwrap();
            mb.waiting = true;
            mb.expect_dev = report[1];
            mb.expect_feat = report[2];
            mb.expect_sw = report[3] & 0x0F;
            mb.reply = None;
        }
        if let Err(e) = write_all_fd(self.fd.as_raw_fd(), report) {
            let mut mb = self.mailbox.lock().unwrap();
            mb.waiting = false;
            return Err(e);
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        let mut mb = self.mailbox.lock().unwrap();
        while mb.reply.is_none() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                mb.waiting = false;
                return Err(HidError::Timeout(timeout_ms));
            }
            let (next, res) = self.cond.wait_timeout(mb, rem).unwrap();
            mb = next;
            if res.timed_out() && mb.reply.is_none() {
                mb.waiting = false;
                return Err(HidError::Timeout(timeout_ms));
            }
        }
        mb.waiting = false;
        mb.reply.take().ok_or(HidError::Timeout(timeout_ms))
    }
}

// ============================================================================
// Hyprland IPC (Active Window & Workspace Gestures)
// ============================================================================

struct HyprlandIpc {
    cached_app: Mutex<(Instant, AppContext)>,
}

impl HyprlandIpc {
    fn new() -> Self {
        Self {
            cached_app: Mutex::new((
                Instant::now() - Duration::from_secs(10),
                AppContext::default(),
            )),
        }
    }

    fn socket_path() -> Option<PathBuf> {
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let uid = unsafe { libc::geteuid() };
                PathBuf::from(format!("/run/user/{uid}"))
            });
        let hypr_dir = runtime_dir.join("hypr");
        if let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            && !sig.is_empty()
        {
            let p = hypr_dir.join(sig).join(".socket.sock");
            if p.exists() {
                return Some(p);
            }
        }
        // Auto-discover active Hyprland instance when launched under systemd --user
        let entries = fs::read_dir(&hypr_dir).ok()?;
        for entry in entries.flatten() {
            let p = entry.path().join(".socket.sock");
            if p.exists() {
                return Some(p);
            }
        }
        None
    }

    fn send_cmd(cmd: &str) -> Option<String> {
        let sock_path = Self::socket_path()?;
        let mut stream = UnixStream::connect(sock_path).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(80)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(80)));
        stream.write_all(cmd.as_bytes()).ok()?;
        let mut out = String::new();
        let _ = stream.read_to_string(&mut out);
        Some(out)
    }

    fn active_app(&self) -> AppContext {
        if let Ok(guard) = self.cached_app.lock()
            && guard.0.elapsed() < Duration::from_millis(150)
        {
            return guard.1.clone();
        }
        let fresh = Self::query_active_app().unwrap_or_default();
        if let Ok(mut guard) = self.cached_app.lock() {
            *guard = (Instant::now(), fresh.clone());
        }
        fresh
    }

    fn query_active_app() -> Option<AppContext> {
        let raw = Self::send_cmd("j/activewindow")?;
        let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let class = val
            .get("class")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let init_class = val
            .get("initialClass")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let pid = val.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        Some(AppContext {
            bundle_id: None,
            process_name: init_class.or_else(|| class.clone()),
            window_class: class,
            pid,
        })
    }

    fn dispatch(args: &str) {
        let _ = Self::send_cmd(&format!("dispatch {args}"));
    }
}

// ============================================================================
// Virtual /dev/uinput Mouse Device
// ============================================================================

struct VirtualMouse {
    fd: OwnedFd,
    v_hi_carry: f64,
    h_hi_carry: f64,
    v_detent_accum: i32,
    h_detent_accum: i32,
    zoom_hi_carry: f64,
    zoom_detent_accum: i32,
    dock_swipe_fired: bool,
}

impl VirtualMouse {
    fn create() -> Result<Self, PlatformError> {
        let c_path = std::ffi::CString::new("/dev/uinput").unwrap();
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::PermissionDenied(format!(
                "failed to open /dev/uinput: {err} (install udev rule 99-detent.rules)"
            )));
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let raw = owned.as_raw_fd();

        unsafe {
            ioctl_int(raw, UI_SET_EVBIT, EV_SYN as i32)?;
            ioctl_int(raw, UI_SET_EVBIT, EV_KEY as i32)?;
            ioctl_int(raw, UI_SET_EVBIT, EV_REL as i32)?;

            for btn in [
                BTN_LEFT,
                BTN_RIGHT,
                BTN_MIDDLE,
                BTN_SIDE,
                BTN_EXTRA,
                BTN_FORWARD,
                BTN_BACK,
                BTN_TASK,
                KEY_LEFTCTRL,
            ] {
                ioctl_int(raw, UI_SET_KEYBIT, btn as i32)?;
            }

            for rel in [
                REL_X,
                REL_Y,
                REL_WHEEL,
                REL_WHEEL_HI_RES,
                REL_HWHEEL,
                REL_HWHEEL_HI_RES,
            ] {
                ioctl_int(raw, UI_SET_RELBIT, rel as i32)?;
            }

            let mut setup: UinputSetup = zeroed();
            setup.id = InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x1209,
                product: 0xD747,
                version: 1,
            };
            for (i, b) in VIRTUAL_DEVICE_NAME.as_bytes().iter().enumerate() {
                if i + 1 < setup.name.len() {
                    setup.name[i] = *b as libc::c_char;
                }
            }
            if libc::ioctl(raw, UI_DEV_SETUP as _, &setup) < 0 {
                return Err(PlatformError::Runtime(format!(
                    "UI_DEV_SETUP failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            if libc::ioctl(raw, UI_DEV_CREATE as _) < 0 {
                return Err(PlatformError::Runtime(format!(
                    "UI_DEV_CREATE failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
        }

        // Brief settle so udev/libinput registers the virtual mouse before we grab hardware
        thread::sleep(Duration::from_millis(80));

        Ok(Self {
            fd: owned,
            v_hi_carry: 0.0,
            h_hi_carry: 0.0,
            v_detent_accum: 0,
            h_detent_accum: 0,
            zoom_hi_carry: 0.0,
            zoom_detent_accum: 0,
            dock_swipe_fired: false,
        })
    }

    fn write_events(&self, events: &[InputEventRaw]) {
        if events.is_empty() {
            return;
        }
        let ptr = events.as_ptr() as *const libc::c_void;
        let len = std::mem::size_of_val(events);
        let _ = unsafe { libc::write(self.fd.as_raw_fd(), ptr, len) };
    }

    fn raw_event(type_: u16, code: u16, value: i32) -> InputEventRaw {
        InputEventRaw {
            tv_sec: 0,
            tv_usec: 0,
            type_,
            code,
            value,
        }
    }

    fn emit_passthrough(&self, type_: u16, code: u16, value: i32) {
        self.write_events(&[
            Self::raw_event(type_, code, value),
            Self::raw_event(EV_SYN, SYN_REPORT, 0),
        ]);
    }

    fn emit_rel_xy(&self, dx: i32, dy: i32) {
        let mut batch = Vec::with_capacity(3);
        if dx != 0 {
            batch.push(Self::raw_event(EV_REL, REL_X, dx));
        }
        if dy != 0 {
            batch.push(Self::raw_event(EV_REL, REL_Y, dy));
        }
        if !batch.is_empty() {
            batch.push(Self::raw_event(EV_SYN, SYN_REPORT, 0));
            self.write_events(&batch);
        }
    }

    fn emit_smooth_scroll(&mut self, dx_px: f64, dy_px: f64) {
        let mut batch = Vec::with_capacity(5);

        // ~1.2 REL_WHEEL_HI_RES units per CSS pixel on Wayland/libinput (120 units ≈ 100px)
        if dy_px != 0.0 {
            if self.v_hi_carry != 0.0 && self.v_hi_carry.signum() != dy_px.signum() {
                self.v_hi_carry = 0.0;
                self.v_detent_accum = 0;
            }
            let total = self.v_hi_carry + dy_px * 1.2;
            let hi = total.round() as i32;
            self.v_hi_carry = total - hi as f64;
            if hi != 0 {
                batch.push(Self::raw_event(EV_REL, REL_WHEEL_HI_RES, hi));
                self.v_detent_accum += hi;
                let detents = self.v_detent_accum / 120;
                if detents != 0 {
                    self.v_detent_accum -= detents * 120;
                    batch.push(Self::raw_event(EV_REL, REL_WHEEL, detents));
                }
            }
        }

        if dx_px != 0.0 {
            // Linux libinput/Wayland REL_HWHEEL_HI_RES > 0 scrolls right (DOM deltaX > 0,
            // moving canvas left), opposite to macOS CGEvent PointDeltaAxis2 > 0.
            // Negating here keeps MiddlePan and ThumbWheel 1:1 with macOS in both X and Y.
            let linux_dx = -dx_px;
            if self.h_hi_carry != 0.0 && self.h_hi_carry.signum() != linux_dx.signum() {
                self.h_hi_carry = 0.0;
                self.h_detent_accum = 0;
            }
            let total = self.h_hi_carry + linux_dx * 1.2;
            let hi = total.round() as i32;
            self.h_hi_carry = total - hi as f64;
            if hi != 0 {
                batch.push(Self::raw_event(EV_REL, REL_HWHEEL_HI_RES, hi));
                self.h_detent_accum += hi;
                let detents = self.h_detent_accum / 120;
                if detents != 0 {
                    self.h_detent_accum -= detents * 120;
                    batch.push(Self::raw_event(EV_REL, REL_HWHEEL, detents));
                }
            }
        }

        if !batch.is_empty() {
            batch.push(Self::raw_event(EV_SYN, SYN_REPORT, 0));
            self.write_events(&batch);
        }
    }

    fn emit_ctrl_wheel_zoom(&mut self, dy_px: f64, phys_ctrl_held: bool) {
        if dy_px == 0.0 {
            return;
        }
        if self.zoom_hi_carry != 0.0 && self.zoom_hi_carry.signum() != dy_px.signum() {
            self.zoom_hi_carry = 0.0;
            self.zoom_detent_accum = 0;
        }
        let total = self.zoom_hi_carry + dy_px * 1.2;
        let hi = total.round() as i32;
        self.zoom_hi_carry = total - hi as f64;
        if hi == 0 {
            return;
        }

        let mut detents = 0;
        self.zoom_detent_accum += hi;
        let d = self.zoom_detent_accum / 120;
        if d != 0 {
            self.zoom_detent_accum -= d * 120;
            detents = d;
        }

        // Only synthesize KEY_LEFTCTRL if physical Ctrl is NOT already held (avoids releasing real Ctrl)
        if !phys_ctrl_held {
            self.write_events(&[
                Self::raw_event(EV_KEY, KEY_LEFTCTRL, 1),
                Self::raw_event(EV_SYN, SYN_REPORT, 0),
            ]);
        }

        let mut wheel_batch = Vec::with_capacity(3);
        wheel_batch.push(Self::raw_event(EV_REL, REL_WHEEL_HI_RES, hi));
        if detents != 0 {
            wheel_batch.push(Self::raw_event(EV_REL, REL_WHEEL, detents));
        }
        wheel_batch.push(Self::raw_event(EV_SYN, SYN_REPORT, 0));
        self.write_events(&wheel_batch);

        if !phys_ctrl_held {
            self.write_events(&[
                Self::raw_event(EV_KEY, KEY_LEFTCTRL, 0),
                Self::raw_event(EV_SYN, SYN_REPORT, 0),
            ]);
        }
    }

    fn dispatch_actions(
        &mut self,
        actions: Vec<OutputAction>,
        phys_ctrl_held: bool,
        dry_run: bool,
    ) {
        if dry_run {
            return;
        }
        for action in actions {
            match action {
                OutputAction::SmoothScroll { dx, dy, .. } => {
                    self.emit_smooth_scroll(dx, dy);
                }
                OutputAction::CtrlWheelZoom { dy, .. } => {
                    self.emit_ctrl_wheel_zoom(dy, phys_ctrl_held);
                }
                OutputAction::PinchZoom { magnification, .. } => {
                    let wheel_dy = 100.0 * (1.0 + magnification.clamp(-0.7, 2.0)).ln();
                    self.emit_ctrl_wheel_zoom(wheel_dy, phys_ctrl_held);
                }
                OutputAction::TrackpadSwipe { dx, .. } => {
                    self.emit_smooth_scroll(dx, 0.0);
                }
                OutputAction::SystemGesture { action } => match action {
                    GestureAction::MissionControl => HyprlandIpc::dispatch("workspace previous"),
                    GestureAction::AppExpose => HyprlandIpc::dispatch("togglespecialworkspace"),
                    GestureAction::ShowDesktop => HyprlandIpc::dispatch("togglespecialworkspace"),
                    GestureAction::None => {}
                },
                OutputAction::DockSwipe {
                    axis,
                    origin_offset,
                    phase,
                    natural,
                    ..
                } => {
                    if phase == GesturePhase::Began {
                        self.dock_swipe_fired = false;
                    }
                    if !self.dock_swipe_fired
                        && (origin_offset.abs() >= 0.055 || phase == GesturePhase::Ended)
                    {
                        if phase == GesturePhase::Cancelled || origin_offset.abs() < 0.02 {
                            self.dock_swipe_fired = false;
                            continue;
                        }
                        self.dock_swipe_fired = true;
                        let dir = if natural {
                            origin_offset
                        } else {
                            -origin_offset
                        };
                        match axis {
                            DockSwipeAxis::Horizontal => {
                                // Drag left (dir > 0) -> next workspace; drag right -> previous workspace
                                if dir > 0.0 {
                                    HyprlandIpc::dispatch("workspace e+1");
                                } else {
                                    HyprlandIpc::dispatch("workspace e-1");
                                }
                            }
                            DockSwipeAxis::Vertical => {
                                if dir < 0.0 {
                                    HyprlandIpc::dispatch("workspace previous");
                                } else {
                                    HyprlandIpc::dispatch("togglespecialworkspace");
                                }
                            }
                        }
                    }
                    if matches!(phase, GesturePhase::Ended | GesturePhase::Cancelled) {
                        self.dock_swipe_fired = false;
                    }
                }
                OutputAction::PointerDelta { dx, dy } => {
                    self.emit_rel_xy(dx.round() as i32, dy.round() as i32);
                }
            }
        }
    }
}

impl Drop for VirtualMouse {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::ioctl(self.fd.as_raw_fd(), UI_DEV_DESTROY as _);
        }
    }
}

unsafe fn ioctl_int(fd: RawFd, req: libc::c_ulong, val: i32) -> Result<(), PlatformError> {
    if unsafe { libc::ioctl(fd, req as _, val as libc::c_int) } < 0 {
        return Err(PlatformError::Runtime(format!(
            "ioctl 0x{req:x} failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

// ============================================================================
// evdev Discovery (Physical Mice vs Passive Keyboards)
// ============================================================================

fn parse_cap_bit(cap_text: &str, bit: usize) -> bool {
    let words: Vec<usize> = cap_text
        .split_whitespace()
        .filter_map(|w| usize::from_str_radix(w, 16).ok())
        .collect();
    let bits_per_word = usize::BITS as usize;
    let word_from_right = bit / bits_per_word;
    if word_from_right >= words.len() {
        return false;
    }
    let word = words[words.len() - 1 - word_from_right];
    ((word >> (bit % bits_per_word)) & 1) != 0
}

#[derive(Debug, Clone)]
struct EvdevNode {
    path: PathBuf,
    name: String,
    vendor: u16,
    hid_driver: Option<String>,
    is_mouse: bool,
    is_keyboard: bool,
}

fn read_evdev_hid_driver(dev_dir: &Path) -> Option<String> {
    // Walk up from /sys/class/input/eventN/device -> .../0003:046D:C548.xxxx/driver
    let resolved = fs::canonicalize(dev_dir).ok()?;
    for ancestor in resolved.ancestors().take(4) {
        let drv_link = ancestor.join("driver");
        if let Ok(target) = fs::read_link(&drv_link)
            && let Some(name) = target.file_name().and_then(|s| s.to_str())
            && (name.starts_with("hid-") || name.contains("hidpp") || name.contains("logitech"))
        {
            return Some(name.to_string());
        }
    }
    None
}

fn kernel_driver_handles_hires(driver: Option<&str>) -> bool {
    driver.is_some_and(|d| d.contains("hidpp"))
}

fn slot_matches_active_device(active: Option<&ProbedDevice>, device_index: u8) -> bool {
    active.is_some_and(|d| d.device_index == device_index)
}

fn should_ignore_other_slot_connect(
    active: Option<&ProbedDevice>,
    device_index: u8,
    hi_res_requested: bool,
    hi_res_armed: bool,
) -> bool {
    let Some(dev) = active else {
        return false;
    };
    if dev.device_index == device_index || !dev.awake {
        return false;
    }
    !hi_res_requested || dev.features.hires_wheel.is_none() || hi_res_armed
}

/// Normalize Linux evdev vertical wheel counts (`REL_WHEEL_HI_RES`, or `REL_WHEEL * 120`) into
/// `(engine_delta_y, hi_res, normalized_v120)`.
///
/// Under Linux `hid-logitech-hidpp` (`kernel_handles_hires = true`), 1 full detent = `120` and
/// each 8x hi-res micro-tick = `15`. Under `hid-generic` (e.g. Logi Bolt receivers without kernel
/// HID++ takeover), the kernel does not know HID++ `0x2121` 8x hi-res mode is active and reports
/// every 1/8th micro-tick as `120` (8x inflated). Dividing by 8 when `hidpp_hires_armed && !kernel_handles_hires`
/// makes both kernel drivers produce identical calibrated feel (~25px per full detent and ~3.1px
/// per 1/8th micro-tick at `base_speed = 0.35`, matching macOS `FixedPtDeltaAxis1`).
fn scale_linux_wheel_delta(
    pending_wheel_hi: i32,
    pending_wheel_lo: i32,
    hidpp_hires_armed: bool,
    kernel_handles_hires: bool,
) -> (f64, bool, f64) {
    let v_hi = if pending_wheel_hi != 0 {
        pending_wheel_hi
    } else {
        pending_wheel_lo * 120
    };
    if v_hi == 0 {
        return (0.0, false, 0.0);
    }
    let hid_generic_unscaled_hires = hidpp_hires_armed && !kernel_handles_hires;
    let normalized_v120 = if hid_generic_unscaled_hires {
        (v_hi as f64) / 8.0
    } else {
        v_hi as f64
    };
    let hi_res = kernel_handles_hires || hid_generic_unscaled_hires;
    (normalized_v120 / 7.5, hi_res, normalized_v120)
}

fn scan_evdev_nodes() -> Vec<EvdevNode> {
    let mut nodes = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return nodes;
    };
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|e| e.file_name());

    for entry in items {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        if !s.starts_with("event") {
            continue;
        }
        let dev_dir = entry.path().join("device");
        let name = fs::read_to_string(dev_dir.join("name"))
            .map(|x| x.trim().to_string())
            .unwrap_or_default();
        if name.is_empty() || name == VIRTUAL_DEVICE_NAME {
            continue;
        }
        let vendor = fs::read_to_string(dev_dir.join("id/vendor"))
            .ok()
            .and_then(|v| u16::from_str_radix(v.trim(), 16).ok())
            .unwrap_or(0);

        let caps = dev_dir.join("capabilities");
        let ev_cap = fs::read_to_string(caps.join("ev")).unwrap_or_default();
        let key_cap = fs::read_to_string(caps.join("key")).unwrap_or_default();
        let rel_cap = fs::read_to_string(caps.join("rel")).unwrap_or_default();
        let abs_cap = fs::read_to_string(caps.join("abs")).unwrap_or_default();

        let has_rel = parse_cap_bit(&ev_cap, EV_REL as usize);
        let has_key = parse_cap_bit(&ev_cap, EV_KEY as usize);
        let has_touchpad_mt = parse_cap_bit(&abs_cap, ABS_MT_POSITION_X);

        let is_mouse = has_rel
            && has_key
            && !has_touchpad_mt
            && parse_cap_bit(&rel_cap, REL_X as usize)
            && parse_cap_bit(&rel_cap, REL_Y as usize)
            && (parse_cap_bit(&rel_cap, REL_WHEEL as usize)
                || parse_cap_bit(&rel_cap, REL_WHEEL_HI_RES as usize))
            && parse_cap_bit(&key_cap, BTN_LEFT as usize);

        let is_keyboard = has_key && parse_cap_bit(&key_cap, KEY_LEFTCTRL as usize);

        if is_mouse || is_keyboard {
            let hid_driver = if is_mouse {
                read_evdev_hid_driver(&dev_dir)
            } else {
                None
            };
            nodes.push(EvdevNode {
                path: PathBuf::from("/dev/input").join(s),
                name,
                vendor,
                hid_driver,
                is_mouse,
                is_keyboard,
            });
        }
    }
    nodes
}

fn modifiers_from_bits(bits: u8) -> Modifiers {
    Modifiers {
        ctrl: (bits & (MOD_LCTRL | MOD_RCTRL)) != 0,
        shift: (bits & (MOD_LSHIFT | MOD_RSHIFT)) != 0,
        alt: (bits & (MOD_LALT | MOD_RALT)) != 0,
        cmd: (bits & (MOD_LMETA | MOD_RMETA)) != 0,
    }
}

fn update_mod_bit(state: &AtomicU8, code: u16, pressed: bool) {
    let bit = match code {
        KEY_LEFTCTRL => MOD_LCTRL,
        KEY_RIGHTCTRL => MOD_RCTRL,
        KEY_LEFTSHIFT => MOD_LSHIFT,
        KEY_RIGHTSHIFT => MOD_RSHIFT,
        KEY_LEFTALT => MOD_LALT,
        KEY_RIGHTALT => MOD_RALT,
        KEY_LEFTMETA => MOD_LMETA,
        KEY_RIGHTMETA => MOD_RMETA,
        _ => return,
    };
    if pressed {
        state.fetch_or(bit, Ordering::SeqCst);
    } else {
        state.fetch_and(!bit, Ordering::SeqCst);
    }
}

fn open_evdev_readonly(path: &Path) -> Option<OwnedFd> {
    let c_path = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

// ============================================================================
// Public Platform Entrypoints
// ============================================================================

pub fn probe_devices() -> Result<DiscoveredDevices, PlatformError> {
    let nodes = find_logitech_hidraw_paths();
    let mut receivers = Vec::new();
    let mut hidpp_devices = Vec::new();

    for (path, info) in nodes {
        receivers.push(info);
        if let Ok(transport) = SyncHidrawTransport::open(&path) {
            enable_bolt_notifications(&transport);
            for slot in [1u8, 2, 3, 4, 5, 6, 0xFF] {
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
        status: if uinput_ok {
            CheckStatus::Ok
        } else {
            CheckStatus::Error
        },
        summary: if uinput_ok {
            "/dev/uinput is writable".into()
        } else {
            "/dev/uinput is not writable by current user".into()
        },
        hint: (!uinput_ok).then(|| {
            "Install scripts/install-linux.sh (70-detent.rules udev rule + `input` group).".into()
        }),
    });

    let hid_nodes = find_logitech_hidraw_paths();
    let hid_writable = hid_nodes
        .iter()
        .any(|(p, _)| OpenOptions::new().read(true).write(true).open(p).is_ok());
    checks.push(DoctorCheck {
        id: "hidraw".into(),
        status: if hid_nodes.is_empty() {
            CheckStatus::Warn
        } else if hid_writable {
            CheckStatus::Ok
        } else {
            CheckStatus::Error
        },
        summary: if hid_nodes.is_empty() {
            "No Logitech HID++ hidraw interface found (universal evdev smooth scroll still works)"
                .into()
        } else if hid_writable {
            format!(
                "Logitech HID++ interface writable ({})",
                hid_nodes[0].0.display()
            )
        } else {
            format!(
                "Found Logitech HID++ interface at {}, but permission denied",
                hid_nodes[0].0.display()
            )
        },
        hint: (!hid_nodes.is_empty() && !hid_writable).then(|| {
            "Install 70-detent.rules with TAG+=\"uaccess\" for Logitech HID++ /dev/hidraw*.".into()
        }),
    });

    let ev_nodes = scan_evdev_nodes();
    let mice: Vec<_> = ev_nodes.iter().filter(|n| n.is_mouse).collect();
    let mouse_readable = mice.iter().any(|n| File::open(&n.path).is_ok());
    checks.push(DoctorCheck {
        id: "evdev".into(),
        status: if mice.is_empty() {
            CheckStatus::Warn
        } else if mouse_readable {
            CheckStatus::Ok
        } else {
            CheckStatus::Error
        },
        summary: if mice.is_empty() {
            "No physical mouse evdev node detected".into()
        } else if mouse_readable {
            format!(
                "Physical mouse readable: {} ({})",
                mice[0].name,
                mice[0].path.display()
            )
        } else {
            format!(
                "Found physical mouse {} ({}), but permission denied",
                mice[0].name,
                mice[0].path.display()
            )
        },
        hint: (!mice.is_empty() && !mouse_readable).then(|| {
            "Add user to `input` group and apply 70-detent.rules (`udevadm trigger`).".into()
        }),
    });

    checks.push(DoctorCheck {
        id: "compositor".into(),
        status: if HyprlandIpc::socket_path().is_some() {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        summary: if HyprlandIpc::socket_path().is_some() {
            "Hyprland IPC socket detected (per-app rules & workspace gestures active)".into()
        } else {
            "No Hyprland IPC socket detected (global smooth scroll & zoom still active)".into()
        },
        hint: None,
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
        hint: (!config_ok).then(|| "Run `detent init --preset mx-master-3s-canvas`.".into()),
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
    let targets = [
        "solaar",
        "logid",
        "imwheel",
        "piper",
        "input-remapper-service",
    ];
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
        if let Ok(transport) = SyncHidrawTransport::open(&path) {
            enable_bolt_notifications(&transport);
            for slot in [1u8, 2, 3, 4, 5, 6, 0xFF] {
                if let Ok(Some(dev)) = HidppClient::probe_slot(&transport, slot)
                    && dev.matches_target(&cfg.device)
                {
                    HidppClient::apply_config(&transport, &dev, &cfg.device)
                        .map_err(|e| PlatformError::Runtime(e.to_string()))?;
                    HIDPP_HIRES_ARMED.store(
                        cfg.device.hi_res_wheel && dev.features.hires_wheel.is_some(),
                        Ordering::SeqCst,
                    );
                    return Ok(Some(dev));
                }
            }
        }
    }
    Ok(None)
}

fn enable_bolt_notifications(transport: &dyn HidTransport) {
    // HID++ 1.0 SET_REGISTER 0x00: bit 0 (wireless notifications) | bit 3 (software present) = 0x09.
    // On Linux hid-generic, Logi Bolt receivers default to 0x00 and drop/silence slot 1..6 packets
    // until wireless notifications are enabled.
    let enable_pkt = [0x10u8, 0xFF, 0x80, 0x00, 0x00, 0x09, 0x00];
    let _ = transport.send_and_recv(&enable_pkt, 150);
}

fn init_hidpp_on_transport(
    transport: &AsyncHidrawTransport,
    engine: &Arc<Mutex<DetentEngine>>,
    active_device_out: &Arc<Mutex<Option<ProbedDevice>>>,
    dry_run: bool,
) {
    enable_bolt_notifications(transport);
    let cfg = engine.lock().unwrap().config_snapshot();
    for slot in [1u8, 2, 3, 4, 5, 6, 0xFF] {
        if let Ok(Some(dev)) = HidppClient::probe_slot(transport, slot)
            && dev.matches_target(&cfg.device)
        {
            if !dry_run && dev.awake {
                if let Err(e) = HidppClient::apply_config(transport, &dev, &cfg.device) {
                    warn!("HID++ apply failed on {}: {e}", dev.name);
                } else {
                    HIDPP_HIRES_ARMED.store(
                        cfg.device.hi_res_wheel && dev.features.hires_wheel.is_some(),
                        Ordering::SeqCst,
                    );
                    info!(
                        "Configured Linux HID++ device {} (slot {}, battery {:?}%, hires={:?}, thumb={:?}, reprog={:?})",
                        dev.name,
                        dev.device_index,
                        dev.battery_percent,
                        dev.features.hires_wheel,
                        dev.features.thumb_wheel,
                        dev.features.reprog_controls
                    );
                }
            }
            let mut guard = active_device_out.lock().unwrap();
            // Never clobber an already-awake feature table with an asleep probe
            if dev.awake || guard.as_ref().is_none_or(|prev| !prev.awake) {
                *guard = Some(dev);
            }
            return;
        }
    }
}

pub fn run_daemon(
    engine: Arc<Mutex<DetentEngine>>,
    _control: Arc<dyn DaemonControl>,
    active_device_out: Arc<Mutex<Option<ProbedDevice>>>,
    opts: RunOptions,
) -> Result<(), PlatformError> {
    STOP_FLAG.store(false, Ordering::SeqCst);
    HIDPP_HIRES_ARMED.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
    }

    let vmouse = Arc::new(Mutex::new(VirtualMouse::create()?));
    let hypr = Arc::new(HyprlandIpc::new());
    let mod_bits = Arc::new(AtomicU8::new(0));
    let tick_wake = Arc::new((Mutex::new(false), Condvar::new()));
    let hid_reprobe_req = Arc::new(AtomicBool::new(false));

    let wake_ticker = {
        let tw = Arc::clone(&tick_wake);
        move || {
            let (lock, cvar) = &*tw;
            if let Ok(mut flag) = lock.lock() {
                *flag = true;
                cvar.notify_one();
            }
        }
    };

    // 1. 120Hz smooth physics tick thread (sleeps at 0% CPU when idle)
    let tick_handle = {
        let engine = Arc::clone(&engine);
        let vmouse = Arc::clone(&vmouse);
        let mod_bits = Arc::clone(&mod_bits);
        let tw = Arc::clone(&tick_wake);
        let dry_run = opts.dry_run;
        thread::spawn(move || {
            let mut last = Instant::now();
            while !STOP_FLAG.load(Ordering::SeqCst) {
                let needs = engine.lock().unwrap().needs_tick();
                if !needs {
                    let (lock, cvar) = &*tw;
                    let mut flag = lock.lock().unwrap();
                    while !*flag && !STOP_FLAG.load(Ordering::SeqCst) {
                        let (next, _) =
                            cvar.wait_timeout(flag, Duration::from_millis(120)).unwrap();
                        flag = next;
                    }
                    *flag = false;
                    last = Instant::now();
                    continue;
                }

                thread::sleep(Duration::from_millis(8));
                if STOP_FLAG.load(Ordering::SeqCst) {
                    break;
                }
                let now_inst = Instant::now();
                let dt_ms = now_inst
                    .duration_since(last)
                    .as_secs_f64()
                    .mul_add(1000.0, 0.0)
                    .clamp(1.0, 50.0);
                last = now_inst;

                let actions = engine.lock().unwrap().handle_input(InputEvent::Tick {
                    dt_ms,
                    timestamp_ms: now_ms(),
                });
                if !actions.is_empty() {
                    let ctrl_held =
                        (mod_bits.load(Ordering::SeqCst) & (MOD_LCTRL | MOD_RCTRL)) != 0;
                    vmouse
                        .lock()
                        .unwrap()
                        .dispatch_actions(actions, ctrl_held, dry_run);
                }
            }
        })
    };

    // 2. Passive keyboard modifier watcher thread (never grabs keyboards)
    let kbd_handle = {
        let mod_bits = Arc::clone(&mod_bits);
        thread::spawn(move || {
            let mut fds: Vec<OwnedFd> = Vec::new();
            let mut last_scan = Instant::now() - Duration::from_secs(10);
            while !STOP_FLAG.load(Ordering::SeqCst) {
                if fds.is_empty() || last_scan.elapsed() > Duration::from_secs(5) {
                    let scanned: Vec<OwnedFd> = scan_evdev_nodes()
                        .into_iter()
                        .filter(|n| n.is_keyboard)
                        .filter_map(|n| open_evdev_readonly(&n.path))
                        .collect();
                    if !scanned.is_empty() {
                        fds = scanned;
                    }
                    last_scan = Instant::now();
                }
                if fds.is_empty() {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
                let mut pfds: Vec<libc::pollfd> = fds
                    .iter()
                    .map(|f| libc::pollfd {
                        fd: f.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    })
                    .collect();
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 80) };
                if rc <= 0 {
                    continue;
                }
                let mut broken = false;
                for pfd in &pfds {
                    if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        broken = true;
                        continue;
                    }
                    if (pfd.revents & libc::POLLIN) == 0 {
                        continue;
                    }
                    let mut ev: InputEventRaw = unsafe { zeroed() };
                    loop {
                        let n = unsafe {
                            libc::read(
                                pfd.fd,
                                (&mut ev as *mut InputEventRaw).cast(),
                                size_of::<InputEventRaw>(),
                            )
                        };
                        if n == size_of::<InputEventRaw>() as isize {
                            if ev.type_ == EV_KEY {
                                update_mod_bit(&mod_bits, ev.code, ev.value != 0);
                            }
                        } else {
                            break;
                        }
                    }
                }
                if broken {
                    fds.clear();
                    mod_bits.store(0, Ordering::SeqCst);
                }
            }
        })
    };

    // 3. HID++ 2.0 background thread (handles initial arm, hot-plug, wake reconnect, thumb wheel & gesture button)
    let hid_handle = {
        let engine = Arc::clone(&engine);
        let vmouse = Arc::clone(&vmouse);
        let hypr = Arc::clone(&hypr);
        let mod_bits = Arc::clone(&mod_bits);
        let active_device_out = Arc::clone(&active_device_out);
        let reprobe_req = Arc::clone(&hid_reprobe_req);
        let wake = wake_ticker.clone();
        let dry_run = opts.dry_run;
        thread::spawn(move || {
            let mut gesture_held = false;
            let mut last_reprobe = Instant::now() - Duration::from_secs(10);
            while !STOP_FLAG.load(Ordering::SeqCst) {
                let paths = find_logitech_hidraw_paths();
                let Some((hid_path, _)) = paths.into_iter().next() else {
                    thread::sleep(Duration::from_secs(2));
                    continue;
                };
                let Ok(transport) = AsyncHidrawTransport::open(&hid_path) else {
                    thread::sleep(Duration::from_secs(2));
                    continue;
                };
                info!("Opened Linux HID++ receiver at {}", hid_path.display());

                // Arm device from a helper thread so the reader loop below delivers replies immediately
                {
                    let t = Arc::clone(&transport);
                    let eng = Arc::clone(&engine);
                    let dev_out = Arc::clone(&active_device_out);
                    thread::spawn(move || {
                        init_hidpp_on_transport(&t, &eng, &dev_out, dry_run);
                    });
                }

                let mut buf = [0u8; 64];
                while !STOP_FLAG.load(Ordering::SeqCst) {
                    if reprobe_req.swap(false, Ordering::SeqCst)
                        && last_reprobe.elapsed() > Duration::from_secs(4)
                    {
                        last_reprobe = Instant::now();
                        let t = Arc::clone(&transport);
                        let eng = Arc::clone(&engine);
                        let dev_out = Arc::clone(&active_device_out);
                        thread::spawn(move || {
                            init_hidpp_on_transport(&t, &eng, &dev_out, dry_run);
                        });
                    }
                    match read_fd_with_timeout(transport.raw_fd(), &mut buf, 100) {
                        Ok(n) if n >= 7 => {
                            let pkt = &buf[..n];
                            if transport.deliver_incoming(pkt) {
                                continue;
                            }
                            let (thumb_idx, reprog_idx) = {
                                let guard = active_device_out.lock().unwrap();
                                (
                                    guard.as_ref().and_then(|d| d.features.thumb_wheel),
                                    guard.as_ref().and_then(|d| d.features.reprog_controls),
                                )
                            };
                            let Some(ev) =
                                HidppClient::parse_notification(pkt, thumb_idx, reprog_idx)
                            else {
                                continue;
                            };
                            match ev {
                                HidppEvent::DeviceConnected { device_index } => {
                                    let hi_res_requested = engine
                                        .lock()
                                        .unwrap()
                                        .config_snapshot()
                                        .device
                                        .hi_res_wheel;
                                    let ignore_other = {
                                        let guard = active_device_out.lock().unwrap();
                                        should_ignore_other_slot_connect(
                                            guard.as_ref(),
                                            device_index,
                                            hi_res_requested,
                                            HIDPP_HIRES_ARMED.load(Ordering::SeqCst),
                                        )
                                    };
                                    if ignore_other {
                                        continue;
                                    }
                                    info!(
                                        "HID++ device slot {device_index} reconnected — re-arming volatile settings"
                                    );
                                    let t = Arc::clone(&transport);
                                    let eng = Arc::clone(&engine);
                                    let dev_out = Arc::clone(&active_device_out);
                                    thread::spawn(move || {
                                        init_hidpp_on_transport(&t, &eng, &dev_out, dry_run);
                                    });
                                }
                                HidppEvent::DeviceDisconnected { device_index } => {
                                    let mut guard = active_device_out.lock().unwrap();
                                    if slot_matches_active_device(guard.as_ref(), device_index) {
                                        info!("HID++ device slot {device_index} went to sleep");
                                        HIDPP_HIRES_ARMED.store(false, Ordering::SeqCst);
                                        gesture_held = false;
                                        if let Some(dev) = guard.as_mut() {
                                            dev.awake = false;
                                        }
                                    }
                                }
                                HidppEvent::ThumbWheel { delta, .. } if delta != 0 => {
                                    let app = hypr.active_app();
                                    let mods = modifiers_from_bits(mod_bits.load(Ordering::SeqCst));
                                    let (actions, needs_tick) = {
                                        let mut eng = engine.lock().unwrap();
                                        let acts = eng.handle_input(InputEvent::Wheel {
                                            source: WheelSource::ThumbWheel,
                                            delta_x: delta as f64,
                                            delta_y: 0.0,
                                            hi_res: true,
                                            modifiers: mods,
                                            app,
                                            cursor: (0.0, 0.0),
                                            timestamp_ms: now_ms(),
                                        });
                                        (acts, eng.needs_tick())
                                    };
                                    if !actions.is_empty() {
                                        let ctrl_held = (mod_bits.load(Ordering::SeqCst)
                                            & (MOD_LCTRL | MOD_RCTRL))
                                            != 0;
                                        vmouse
                                            .lock()
                                            .unwrap()
                                            .dispatch_actions(actions, ctrl_held, dry_run);
                                    }
                                    if needs_tick {
                                        wake();
                                    }
                                }
                                HidppEvent::DivertedButtons { cids, .. } => {
                                    let now_held = detent_core::hidpp::gesture_held(
                                        &cids,
                                        &engine.lock().unwrap().config_snapshot().device,
                                    );
                                    if now_held != gesture_held {
                                        gesture_held = now_held;
                                        let app = hypr.active_app();
                                        let actions = {
                                            let mut eng = engine.lock().unwrap();
                                            eng.handle_input(InputEvent::GestureButton {
                                                pressed: now_held,
                                                app,
                                                cursor: (0.0, 0.0),
                                                timestamp_ms: now_ms(),
                                            })
                                        };
                                        if !actions.is_empty() {
                                            let ctrl_held = (mod_bits.load(Ordering::SeqCst)
                                                & (MOD_LCTRL | MOD_RCTRL))
                                                != 0;
                                            vmouse
                                                .lock()
                                                .unwrap()
                                                .dispatch_actions(actions, ctrl_held, dry_run);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        Ok(_) | Err(HidError::Timeout(_)) => {}
                        Err(e) => {
                            warn!("HID++ receiver disconnected ({e}); waiting for reconnect");
                            HIDPP_HIRES_ARMED.store(false, Ordering::SeqCst);
                            break;
                        }
                    }
                }

                // Release diverted HID++ hardware state cleanly on shutdown
                if STOP_FLAG.load(Ordering::SeqCst)
                    && !dry_run
                    && let Some(dev) = active_device_out.lock().unwrap().as_ref()
                {
                    drop(transport);
                    if let Ok(sync_tx) = SyncHidrawTransport::open(&hid_path) {
                        HidppClient::release_device(&sync_tx, dev);
                    }
                    HIDPP_HIRES_ARMED.store(false, Ordering::SeqCst);
                }
            }
        })
    };

    // 4. Main physical mouse evdev grab + interception loop (supports hot-plug reconnect)
    info!("Linux evdev/uinput daemon ready (waiting for physical mouse)");
    while !STOP_FLAG.load(Ordering::SeqCst) {
        let mut mice: Vec<EvdevNode> = scan_evdev_nodes()
            .into_iter()
            .filter(|n| n.is_mouse)
            .collect();
        // Prefer Logitech receiver mouse if multiple mice are attached
        mice.sort_by_key(|m| if m.vendor == LOGITECH_VID { 0 } else { 1 });

        let Some(target) = mice.into_iter().next() else {
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        let Some(mouse_fd) = open_evdev_readonly(&target.path) else {
            warn!(
                "Cannot open physical mouse {} ({}) — check udev/input permissions",
                target.name,
                target.path.display()
            );
            thread::sleep(Duration::from_secs(2));
            continue;
        };

        if !opts.dry_run
            && unsafe { libc::ioctl(mouse_fd.as_raw_fd(), EVIOCGRAB as _, 1 as libc::c_int) } < 0
        {
            warn!(
                "EVIOCGRAB failed on {}: {}",
                target.path.display(),
                std::io::Error::last_os_error()
            );
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        let mut kernel_handles_hires = kernel_driver_handles_hires(target.hid_driver.as_deref());
        info!(
            "Grabbed physical mouse {} ({}, driver={}, kernel_hires={})",
            target.name,
            target.path.display(),
            target.hid_driver.as_deref().unwrap_or("unknown"),
            kernel_handles_hires,
        );

        let mut pending_x: i32 = 0;
        let mut pending_y: i32 = 0;
        let mut pending_wheel_hi: i32 = 0;
        let mut pending_wheel_lo: i32 = 0;
        let mut pending_hwheel_hi: i32 = 0;
        let mut pending_hwheel_lo: i32 = 0;
        let mut middle_dragging = false;

        while !STOP_FLAG.load(Ordering::SeqCst) {
            let mut pfd = libc::pollfd {
                fd: mouse_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 80) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if rc == 0 {
                continue;
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                info!("Physical mouse {} disconnected", target.name);
                break;
            }

            let mut ev: InputEventRaw = unsafe { zeroed() };
            loop {
                let n = unsafe {
                    libc::read(
                        mouse_fd.as_raw_fd(),
                        (&mut ev as *mut InputEventRaw).cast(),
                        size_of::<InputEventRaw>(),
                    )
                };
                if n != size_of::<InputEventRaw>() as isize {
                    break;
                }

                match ev.type_ {
                    EV_REL => match ev.code {
                        REL_X => pending_x += ev.value,
                        REL_Y => pending_y += ev.value,
                        REL_WHEEL_HI_RES => pending_wheel_hi += ev.value,
                        REL_WHEEL => pending_wheel_lo += ev.value,
                        REL_HWHEEL_HI_RES => pending_hwheel_hi += ev.value,
                        REL_HWHEEL => pending_hwheel_lo += ev.value,
                        _ => {}
                    },
                    EV_KEY => {
                        if ev.code == BTN_MIDDLE {
                            let pressed = ev.value != 0;
                            let app = hypr.active_app();
                            let (consume, actions, needs_tick) = {
                                let mut eng = engine.lock().unwrap();
                                if eng.is_paused() {
                                    (false, Vec::new(), false)
                                } else {
                                    let prof = eng.config_snapshot().resolve_for_app(&app);
                                    if !prof.middle_pan.enabled {
                                        (false, Vec::new(), false)
                                    } else {
                                        let acts = eng.handle_input(InputEvent::MiddleButton {
                                            pressed,
                                            app,
                                            cursor: (0.0, 0.0),
                                            timestamp_ms: now_ms(),
                                        });
                                        (true, acts, eng.needs_tick())
                                    }
                                }
                            };
                            middle_dragging = pressed && consume;
                            if consume {
                                if !actions.is_empty() {
                                    let ctrl_held = (mod_bits.load(Ordering::SeqCst)
                                        & (MOD_LCTRL | MOD_RCTRL))
                                        != 0;
                                    vmouse.lock().unwrap().dispatch_actions(
                                        actions,
                                        ctrl_held,
                                        opts.dry_run,
                                    );
                                }
                                if needs_tick {
                                    wake_ticker();
                                }
                            } else if !opts.dry_run {
                                vmouse
                                    .lock()
                                    .unwrap()
                                    .emit_passthrough(EV_KEY, ev.code, ev.value);
                            }
                        } else if !opts.dry_run {
                            vmouse
                                .lock()
                                .unwrap()
                                .emit_passthrough(EV_KEY, ev.code, ev.value);
                        }
                    }
                    EV_SYN if ev.code == SYN_REPORT => {
                        // 1. Pointer movement (passthrough, middle-pan drag, or gesture-button drag)
                        if pending_x != 0 || pending_y != 0 {
                            let dx = pending_x;
                            let dy = pending_y;
                            pending_x = 0;
                            pending_y = 0;

                            let (gesture_held, pointer_enabled, paused) = {
                                let eng = engine.lock().unwrap();
                                (
                                    eng.is_gesture_button_held(),
                                    eng.config_snapshot().pointer.enabled,
                                    eng.is_paused(),
                                )
                            };

                            if !paused && (middle_dragging || gesture_held || pointer_enabled) {
                                let app = hypr.active_app();
                                let (actions, needs_tick, freeze_cursor) = {
                                    let mut eng = engine.lock().unwrap();
                                    let freeze = eng.is_gesture_button_held()
                                        && eng.config_snapshot().gesture_button.freeze_cursor;
                                    let acts = eng.handle_input(InputEvent::PointerMove {
                                        dx: dx as f64,
                                        dy: dy as f64,
                                        app,
                                        cursor: (0.0, 0.0),
                                        timestamp_ms: now_ms(),
                                    });
                                    (acts, eng.needs_tick(), freeze)
                                };
                                let consumed = freeze_cursor
                                    || middle_dragging
                                    || actions.iter().any(|a| {
                                        matches!(
                                            a,
                                            OutputAction::SmoothScroll { .. }
                                                | OutputAction::DockSwipe { .. }
                                                | OutputAction::PointerDelta { .. }
                                        )
                                    });
                                if !actions.is_empty() {
                                    let ctrl_held = (mod_bits.load(Ordering::SeqCst)
                                        & (MOD_LCTRL | MOD_RCTRL))
                                        != 0;
                                    vmouse.lock().unwrap().dispatch_actions(
                                        actions,
                                        ctrl_held,
                                        opts.dry_run,
                                    );
                                }
                                if needs_tick {
                                    wake_ticker();
                                }
                                if !consumed && !opts.dry_run {
                                    vmouse.lock().unwrap().emit_rel_xy(dx, dy);
                                }
                            } else if !opts.dry_run {
                                vmouse.lock().unwrap().emit_rel_xy(dx, dy);
                            }
                        }

                        // 2. Vertical scroll wheel
                        if pending_wheel_hi != 0 && (pending_wheel_hi % 120) != 0 {
                            kernel_handles_hires = true;
                        }
                        let (scaled_dy, v_is_hires, normalized_v120) = scale_linux_wheel_delta(
                            pending_wheel_hi,
                            pending_wheel_lo,
                            HIDPP_HIRES_ARMED.load(Ordering::SeqCst),
                            kernel_handles_hires,
                        );
                        pending_wheel_hi = 0;
                        pending_wheel_lo = 0;

                        if scaled_dy != 0.0 {
                            // If mouse woke from sleep/idle or hi-res flag isn't armed yet, trigger re-probe
                            let needs_reprobe = {
                                let hi_res_requested =
                                    engine.lock().unwrap().config_snapshot().device.hi_res_wheel;
                                let armed = HIDPP_HIRES_ARMED.load(Ordering::SeqCst);
                                active_device_out.lock().unwrap().as_ref().is_none_or(|d| {
                                    !d.awake
                                        || (hi_res_requested
                                            && d.features.hires_wheel.is_some()
                                            && !armed)
                                })
                            };
                            if needs_reprobe {
                                hid_reprobe_req.store(true, Ordering::SeqCst);
                            }
                            let app = hypr.active_app();
                            let mods = modifiers_from_bits(mod_bits.load(Ordering::SeqCst));
                            let (actions, needs_tick, paused) = {
                                let mut eng = engine.lock().unwrap();
                                if eng.is_paused() {
                                    (Vec::new(), false, true)
                                } else {
                                    let acts = eng.handle_input(InputEvent::Wheel {
                                        source: WheelSource::MainWheel,
                                        delta_x: 0.0,
                                        delta_y: scaled_dy,
                                        hi_res: v_is_hires,
                                        modifiers: mods,
                                        app,
                                        cursor: (0.0, 0.0),
                                        timestamp_ms: now_ms(),
                                    });
                                    (acts, eng.needs_tick(), false)
                                }
                            };
                            if paused {
                                if !opts.dry_run {
                                    vmouse
                                        .lock()
                                        .unwrap()
                                        .emit_smooth_scroll(0.0, normalized_v120 / 1.2);
                                }
                            } else {
                                if !actions.is_empty() {
                                    vmouse.lock().unwrap().dispatch_actions(
                                        actions,
                                        mods.ctrl,
                                        opts.dry_run,
                                    );
                                }
                                if needs_tick {
                                    wake_ticker();
                                }
                            }
                        }

                        // 3. Horizontal wheel (if not diverted via HID++ 0x2150)
                        let h_hi = if pending_hwheel_hi != 0 {
                            pending_hwheel_hi
                        } else {
                            pending_hwheel_lo * 120
                        };
                        pending_hwheel_hi = 0;
                        pending_hwheel_lo = 0;

                        if h_hi != 0 {
                            let app = hypr.active_app();
                            let mods = modifiers_from_bits(mod_bits.load(Ordering::SeqCst));
                            let scaled_dx = (h_hi as f64) / 15.0;
                            let (actions, needs_tick, paused) = {
                                let mut eng = engine.lock().unwrap();
                                if eng.is_paused() {
                                    (Vec::new(), false, true)
                                } else {
                                    let acts = eng.handle_input(InputEvent::Wheel {
                                        source: WheelSource::ThumbWheel,
                                        delta_x: scaled_dx,
                                        delta_y: 0.0,
                                        hi_res: true,
                                        modifiers: mods,
                                        app,
                                        cursor: (0.0, 0.0),
                                        timestamp_ms: now_ms(),
                                    });
                                    (acts, eng.needs_tick(), false)
                                }
                            };
                            if paused {
                                if !opts.dry_run {
                                    vmouse
                                        .lock()
                                        .unwrap()
                                        .emit_smooth_scroll((h_hi as f64) / 1.2, 0.0);
                                }
                            } else {
                                if !actions.is_empty() {
                                    vmouse.lock().unwrap().dispatch_actions(
                                        actions,
                                        mods.ctrl,
                                        opts.dry_run,
                                    );
                                }
                                if needs_tick {
                                    wake_ticker();
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if !opts.dry_run {
            let _ = unsafe { libc::ioctl(mouse_fd.as_raw_fd(), EVIOCGRAB as _, 0 as libc::c_int) };
        }
    }

    wake_ticker();
    let _ = tick_handle.join();
    let _ = kbd_handle.join();
    let _ = hid_handle.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_generic_and_hidpp_drivers_scale_identically() {
        // Under hid-generic with HID++ 0x2121 8x hi-res armed, 1 micro-tick reports REL_WHEEL_HI_RES = 120.
        let (dy_generic, hires_generic, v120_generic) =
            scale_linux_wheel_delta(120, 1, true, false);
        // Under hid-logitech-hidpp, 1 micro-tick reports REL_WHEEL_HI_RES = 15.
        let (dy_hidpp, hires_hidpp, v120_hidpp) = scale_linux_wheel_delta(15, 0, true, true);

        assert!(hires_generic);
        assert!(hires_hidpp);
        assert!((dy_generic - 2.0).abs() < 1e-9);
        assert!((dy_hidpp - 2.0).abs() < 1e-9);
        assert!((v120_generic - 15.0).abs() < 1e-9);
        assert!((v120_hidpp - 15.0).abs() < 1e-9);
    }

    #[test]
    fn hidpp_driver_full_detent_not_double_divided() {
        // 8 micro-ticks in a single frame under hid-logitech-hidpp = 120 (1 full detent).
        let (dy, hires, v120) = scale_linux_wheel_delta(120, 1, true, true);
        assert!(hires);
        assert!((v120 - 120.0).abs() < 1e-9);
        assert!((dy - 16.0).abs() < 1e-9);
    }

    #[test]
    fn standard_non_hires_mouse_scales_one_detent() {
        let (dy, hires, v120) = scale_linux_wheel_delta(120, 1, false, false);
        assert!(!hires);
        assert!((v120 - 120.0).abs() < 1e-9);
        assert!((dy - 16.0).abs() < 1e-9);
    }

    #[test]
    fn kernel_driver_detection() {
        assert!(!kernel_driver_handles_hires(Some("hid-generic")));
        assert!(!kernel_driver_handles_hires(None));
        assert!(kernel_driver_handles_hires(Some("logitech-hidpp-device")));
        assert!(kernel_driver_handles_hires(Some("hid-logitech-hidpp")));
    }

    #[test]
    fn bolt_other_slot_sleep_does_not_reset_active_mouse() {
        let mut mouse = ProbedDevice {
            device_index: 2,
            wpid: Some(0xB034),
            awake: true,
            protocol_major: 4,
            protocol_minor: 5,
            name: "MX Master 3S".into(),
            device_type: detent_core::hidpp::DeviceType::Mouse,
            battery_percent: Some(50),
            features: detent_core::hidpp::FeatureTable {
                hires_wheel: Some(15),
                ..Default::default()
            },
        };
        // Slot 1 (e.g. keyboard on same Logi Bolt receiver) must never match or disturb slot 2
        assert!(!slot_matches_active_device(Some(&mouse), 1));
        assert!(slot_matches_active_device(Some(&mouse), 2));
        assert!(should_ignore_other_slot_connect(
            Some(&mouse),
            1,
            true,
            true
        ));
        // If hi-res isn't armed yet, don't ignore a reconnect so recovery still runs
        assert!(!should_ignore_other_slot_connect(
            Some(&mouse),
            1,
            true,
            false
        ));
        // Active mouse slot waking up always triggers re-arm
        assert!(!should_ignore_other_slot_connect(
            Some(&mouse),
            2,
            true,
            true
        ));
        mouse.awake = false;
        assert!(!should_ignore_other_slot_connect(
            Some(&mouse),
            1,
            true,
            true
        ));
    }
}
