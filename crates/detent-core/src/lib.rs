//! Portable, OS-agnostic core for `detent`.
//!
//! Contains:
//! - [`config`]: Schema-validated TOML configuration, cross-OS app matching, atomic snapshots & rollback.
//! - [`events`]: Unified input/output event IR and live telemetry records.
//! - [`hidpp`]: Logitech HID++ 2.0 packet codec, device discovery, and wake re-arming logic.
//! - [`physics`]: Independent smooth vertical, optical thumb pan, decoupled pinch zoom, middle-click inertial pan, and pointer acceleration integrators.
//! - [`gesture`]: Phased trackpad swipe (`MayBegin -> Began -> Changed -> Ended`) and pinch magnify state machines.
//! - [`engine`]: Lock-free top-level runtime router combining config, physics, gestures, and telemetry.
//! - [`ipc`]: JSON-lines local IPC protocol for agent-native CLI inspection and live control.

pub mod config;
pub mod engine;
pub mod events;
pub mod gesture;
pub mod hidpp;
pub mod ipc;
pub mod physics;

pub use config::{Config, ConfigError, ConfigStore, EffectiveProfile};
pub use engine::DetentEngine;
pub use events::{
    AppContext, GesturePhase, InputEvent, Modifiers, OutputAction, SYNTHETIC_EVENT_TAG,
    TelemetryRecord, ThumbButton, WheelSource,
};
pub use hidpp::{DeviceType, HidError, HidTransport, HidppClient, HidppEvent, ProbedDevice};
pub use ipc::{IpcRequest, IpcResponse};
