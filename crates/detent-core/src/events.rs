use serde::{Deserialize, Serialize};

use crate::config::GestureAction;

/// Magic `CGEventSourceUserData` / synthetic marker (`"DTNT"`) stamped on events
/// emitted by `detent` so our own OS event tap passes them straight through without echoing.
pub const SYNTHETIC_EVENT_TAG: i64 = 0x4454_4E54;

/// Modifier keys held at the moment of a mouse event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    pub cmd: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl Modifiers {
    /// Returns the OS-idiomatic "primary" shortcut modifier (`Cmd` on macOS, `Ctrl` on Linux/Windows).
    pub fn primary(&self, is_macos: bool) -> bool {
        if is_macos { self.cmd } else { self.ctrl }
    }
}

/// Identifies the application targeted by an input event across macOS, Linux, and Windows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppContext {
    /// macOS bundle identifier (e.g. `com.apple.MobileSMS`, `com.ponzu.Ponzu`).
    pub bundle_id: Option<String>,
    /// Executable / process name (e.g. `Ponzu`, `Ponzu.exe`, `firefox`).
    pub process_name: Option<String>,
    /// Linux X11 `WM_CLASS` or Wayland `app_id`.
    pub window_class: Option<String>,
    /// Operating system process ID, if known.
    pub pid: u32,
}

impl AppContext {
    pub fn display_label(&self) -> String {
        self.bundle_id
            .clone()
            .or_else(|| self.window_class.clone())
            .or_else(|| self.process_name.clone())
            .unwrap_or_else(|| "unknown".to_string())
    }

    pub fn from_query(query: &str) -> Self {
        Self {
            bundle_id: Some(query.to_string()),
            process_name: Some(query.to_string()),
            window_class: Some(query.to_string()),
            pid: 0,
        }
    }
}

/// Identifies which physical scroll input generated an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WheelSource {
    MainWheel,
    ThumbWheel,
}

/// Thumb buttons that click for a system action and drag for 3-finger gestures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThumbButton {
    /// Dedicated gesture button (CID `0x00C3`). On MX Master 4 it sits forward of Back/Forward.
    #[default]
    Gesture,
    /// MX Master 4 Haptic Sense Panel (CID `0x01A0`), the large thumb pad. One button wherever it is pressed.
    HapticPanel,
}

/// OS-agnostic input events fed from `detent-platform` into [`crate::DetentEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    Wheel {
        source: WheelSource,
        /// Horizontal delta (positive = right/scroll-right in OS convention, or raw HID++ counts).
        delta_x: f64,
        /// Vertical delta (positive = scroll up/down depending on OS convention).
        delta_y: f64,
        /// Whether deltas came from an 8x hi-res encoder or diverted HID++ report.
        hi_res: bool,
        modifiers: Modifiers,
        app: AppContext,
        cursor: (f64, f64),
        timestamp_ms: u64,
    },
    MiddleButton {
        pressed: bool,
        app: AppContext,
        cursor: (f64, f64),
        timestamp_ms: u64,
    },
    /// Hardware thumb button press (`Some`) or release of every thumb button (`None`).
    GestureButton {
        held: Option<ThumbButton>,
        app: AppContext,
        cursor: (f64, f64),
        timestamp_ms: u64,
    },
    PointerMove {
        dx: f64,
        dy: f64,
        app: AppContext,
        cursor: (f64, f64),
        timestamp_ms: u64,
    },
    /// Frame-paced tick from `CVDisplayLink` (macOS) or fixed timer (Linux/Windows).
    Tick { dt_ms: f64, timestamp_ms: u64 },
}

/// Native gesture phase values matching macOS `NSEventPhase` / `CGGesturePhase`
/// and translated cleanly on Linux (`libinput`/Wayland) and Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u32)]
#[serde(rename_all = "snake_case")]
pub enum GesturePhase {
    MayBegin = 128,
    Began = 1,
    Changed = 2,
    Ended = 4,
    Cancelled = 8,
}

impl GesturePhase {
    pub fn as_macos_raw(self) -> i64 {
        self as u32 as i64
    }
}

/// Axis locked for a live macOS 3-finger DockSwipe gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockSwipeAxis {
    /// Horizontal Space / Desktop switching (3-finger swipe left/right).
    Horizontal = 1,
    /// Vertical Mission Control / App Exposé (3-finger swipe up/down).
    Vertical = 2,
}

/// OS-agnostic output actions emitted by [`crate::DetentEngine`] for `detent-platform` to inject.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutputAction {
    /// Continuous smooth pixel scroll event.
    SmoothScroll {
        dx: f64,
        dy: f64,
        cursor: (f64, f64),
        natural: bool,
    },
    /// Continuous `Ctrl + ScrollWheel` zoom step (used by Electron/Chromium/web canvas apps).
    CtrlWheelZoom { dy: f64, cursor: (f64, f64) },
    /// Native trackpad-style pinch-to-zoom magnification step.
    PinchZoom {
        magnification: f64,
        phase: GesturePhase,
        cursor: (f64, f64),
    },
    /// Native phased two-finger horizontal swipe (e.g. Apple Messages swipe-to-reply, Mail archive).
    TrackpadSwipe {
        dx: f64,
        phase: GesturePhase,
        cursor: (f64, f64),
    },
    /// Live continuous 3-finger macOS DockSwipe (Mission Control / App Exposé / Switch Spaces).
    DockSwipe {
        axis: DockSwipeAxis,
        delta: f64,
        origin_offset: f64,
        phase: GesturePhase,
        natural: bool,
    },
    /// Discrete system gesture triggered on click (Mission Control, App Exposé, Show Desktop).
    SystemGesture { action: GestureAction },
    /// Shaped pointer movement delta when `[pointer].enabled = true`.
    PointerDelta { dx: f64, dy: f64 },
}

/// Structured telemetry record emitted for `detent monitor --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryRecord {
    pub timestamp_ms: u64,
    pub channel: String,
    pub app: String,
    pub input: String,
    pub output: String,
}
