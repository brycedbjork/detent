use serde::{Deserialize, Serialize};

use crate::config::{EffectiveProfile, WheelMode};
use crate::events::TelemetryRecord;
use crate::hidpp::ProbedDevice;

/// Local JSON-lines IPC request sent by `detent` CLI / agents to a running daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    Reload,
    Pause,
    Resume,
    SetClutch { mode: WheelMode },
    Explain { app: String },
    Telemetry { limit: usize },
    Rollback,
    Stop,
}

/// Runtime status summary returned to agents and `detent status --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub running: bool,
    pub paused: bool,
    /// False while the daemon waits for OS permission: it is running but shapes nothing.
    /// Absent from daemons older than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_active: Option<bool>,
    pub pid: u32,
    pub os: String,
    pub config_path: String,
    pub last_config_error: Option<String>,
    pub active_app: String,
    pub active_device: Option<ProbedDevice>,
    pub wheel_mode: WheelMode,
}

/// Local JSON-lines IPC response returned by the running daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok { message: String },
    DaemonStatus(DaemonStatus),
    Profile(EffectiveProfile),
    Telemetry { records: Vec<TelemetryRecord> },
    Error { message: String },
}
