use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::events::AppContext;

pub const PRESET_MX_MASTER_3S_CANVAS: &str =
    include_str!("../../../configs/presets/mx-master-3s-canvas.toml");
pub const PRESET_DEFAULT: &str = include_str!("../../../configs/presets/default.toml");

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config at {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to write config at {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid TOML syntax: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("failed to serialize TOML: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("validation failed: {0}")]
    Validation(String),
    #[error("no config snapshots available to roll back to")]
    NoRollbackSnapshot,
    #[error("unknown config key `{0}`")]
    UnknownKey(String),
}

/// MagSpeed / Logitech hardware wheel clutch mode (HID++ `0x2111` / `0x2110`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WheelMode {
    /// Smooth continuous free-spin with zero mechanical detents.
    #[default]
    FreeSpin,
    /// Discrete mechanical ratchet detents.
    Ratchet,
    /// Ratchet at low velocity, automatically disengaging into free-spin above `smartshift_threshold`.
    SmartShift,
}

/// Behavior of the horizontal thumb wheel (or horizontal scroll axis).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThumbMode {
    /// Continuous pixel horizontal scrolling (ideal for infinite canvases, spreadsheets, browsers).
    #[default]
    SmoothPan,
    /// Phased two-finger trackpad swipe (`MayBegin -> Began -> Changed -> Ended`) for swipe-to-reply in Messages / archive in Mail.
    TrackpadSwipe,
    /// Pass through untouched or disable horizontal thumb scroll.
    Disabled,
}

/// Modifier key that converts main scroll wheel motion into zoom.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ZoomModifier {
    /// OS-idiomatic primary modifier: `Cmd` on macOS, `Ctrl` on Linux and Windows.
    #[default]
    Primary,
    Cmd,
    Ctrl,
    Alt,
    Disabled,
}

/// Output mechanism used to deliver zoom gestures to applications.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ZoomMethod {
    /// Automatic per-app selection: native `Magnify` pinch for Apple/AppKit apps
    /// (Preview, Photos, Maps, Safari, Freeform, iWork, Adobe, Sketch) and smooth
    /// continuous `Ctrl + ScrollWheel` for Electron, Chromium, and web canvas apps
    /// (Ponzu, Figma, Chrome, VS Code, Miro, etc.) with zero pinch deadzone.
    #[default]
    Auto,
    /// Emit continuous `Ctrl + ScrollWheel` everywhere.
    CtrlWheel,
    /// Emit native OS pinch magnification gestures (`NSEventTypeMagnify` on macOS).
    Pinch,
}

/// Action triggered by clicking the hardware gesture button (e.g. MX Master 3S thumb button).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GestureAction {
    /// Open/toggle Mission Control (same as 3-finger swipe up).
    #[default]
    MissionControl,
    /// Open/toggle App Exposé (same as 3-finger swipe down).
    AppExpose,
    /// Reveal the desktop.
    ShowDesktop,
    /// Do nothing on click (drag-only).
    None,
}

/// Top-level `detent` configuration stored in `~/.config/detent/config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Config {
    /// Schema version (currently `1`).
    pub version: u32,
    /// Hardware targeting and Logitech HID++ 2.0 settings.
    pub device: DeviceConfig,
    /// Main vertical scroll wheel curve and smoothness.
    pub vertical: VerticalConfig,
    /// Horizontal thumb wheel defaults (overrideable per app).
    pub thumb: ThumbConfig,
    /// Independent `Cmd/Ctrl + Scroll` zoom settings (decoupled from `[vertical]`).
    pub zoom: ZoomConfig,
    /// Middle-button (wheel-click) drag panning with optional inertia.
    pub middle_pan: MiddlePanConfig,
    /// Hardware thumb gesture button (MX Master 3S flat thumb button): click for Mission Control,
    /// hold + drag for live 3-finger Mission Control / App Exposé / Space switching.
    pub gesture_button: GestureButtonConfig,
    /// MX Master 4 Haptic Sense Panel (the large thumb pad). Needs `device.divert_haptic_panel`.
    pub haptic_panel: HapticPanelConfig,
    /// Optional cross-OS pointer acceleration curve.
    pub pointer: PointerConfig,
    /// Per-application rule overrides matched across macOS bundle IDs, Linux WM_CLASS, and Windows exe names.
    pub apps: Vec<AppRule>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            device: DeviceConfig::default(),
            vertical: VerticalConfig::default(),
            thumb: ThumbConfig::default(),
            zoom: ZoomConfig::default(),
            middle_pan: MiddlePanConfig::default(),
            gesture_button: GestureButtonConfig::default(),
            haptic_panel: HapticPanelConfig::default(),
            pointer: PointerConfig::default(),
            apps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct DeviceConfig {
    /// Case-insensitive product name substring to target via HID++ (e.g. `"MX Master 3S"`).
    /// Keyboards paired on the same Bolt receiver are always ignored automatically.
    pub match_product: Option<String>,
    /// MagSpeed solenoid wheel mode (`free_spin`, `ratchet`, or `smart_shift`).
    pub wheel_mode: WheelMode,
    /// SmartShift auto-disengage velocity threshold (1..=50) when `wheel_mode = "smart_shift"`.
    pub smartshift_threshold: u8,
    /// Ratchet torque strength percentage (1..=100) on SmartShift Enhanced (`0x2111`) mice.
    pub torque: u8,
    /// Enable 8x high-resolution wheel reporting via HID++ `0x2121`.
    pub hi_res_wheel: bool,
    /// Divert raw optical thumb wheel reports to `detent` via HID++ `0x2150`.
    pub divert_thumb: bool,
    /// Divert the flat thumb gesture button (HID++ `0x1B04` CID `0x00C3`) for Mission Control & drag gestures.
    pub divert_gesture_button: bool,
    /// Divert the MX Master 4 Haptic Sense Panel (CID `0x01A0`) for `[haptic_panel]` clicks & drag gestures.
    pub divert_haptic_panel: bool,
    /// Automatically re-apply volatile HID++ settings after OS sleep or wireless reconnect.
    pub rearm_on_wake: bool,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            match_product: Some("MX Master 3S".to_string()),
            wheel_mode: WheelMode::FreeSpin,
            smartshift_threshold: 4,
            torque: 50,
            hi_res_wheel: true,
            divert_thumb: true,
            divert_gesture_button: true,
            divert_haptic_panel: false,
            rearm_on_wake: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct VerticalConfig {
    /// Enable smooth vertical scrolling.
    pub enabled: bool,
    /// Base speed multiplier (calibrated around `2.0` for 8x hi-res wheels, `3.0` for standard wheels).
    pub base_speed: f64,
    /// Dynamic velocity acceleration factor (`0.0` = linear, `26.0` = brisk flick acceleration).
    pub acceleration: f64,
    /// Smooth glide decay window in milliseconds (`0` disables glide, `160..=220` feels trackpad-like).
    pub glide_ms: u32,
    /// Braking sharpness (`1.0` = crisp stop, higher = faster decay).
    pub brake: f64,
    /// Invert vertical scroll direction.
    pub invert: bool,
    /// Speed multiplier applied while holding `Shift` (`1.0` disables fast scroll).
    pub shift_boost: f64,
}

impl Default for VerticalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_speed: 2.0,
            acceleration: 26.0,
            glide_ms: 190,
            brake: 1.0,
            invert: false,
            shift_boost: 3.16,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ThumbConfig {
    /// Default thumb wheel mode globally (`smooth_pan`, `trackpad_swipe`, or `disabled`).
    pub mode: ThumbMode,
    /// Horizontal pan or swipe speed multiplier (`1.0` is calibrated 1:1 optical pan; negative flips direction).
    pub speed: f64,
    /// Optional acceleration exponent for brisk thumb rolls (`1.0` = purely linear).
    pub acceleration: f64,
    /// Invert horizontal thumb scroll direction.
    pub invert: bool,
    /// Idle timeout in milliseconds before ending a `trackpad_swipe` gesture (`140` works well in Apple Messages).
    pub swipe_idle_ms: u32,
}

impl Default for ThumbConfig {
    fn default() -> Self {
        Self {
            mode: ThumbMode::SmoothPan,
            speed: 1.0,
            acceleration: 1.0,
            invert: true,
            swipe_idle_ms: 140,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ZoomConfig {
    /// Enable modifier + scroll wheel zoom.
    pub enabled: bool,
    /// Modifier key that engages zoom (`primary` = Cmd on macOS, Ctrl on Linux/Windows).
    pub modifier: ZoomModifier,
    /// Delivery mechanism (`auto`, `ctrl_wheel`, or `pinch`).
    pub method: ZoomMethod,
    /// Independent zoom gain, completely decoupled from `[vertical]`.
    pub gain: f64,
    /// Zoom acceleration curve factor (`1.0` = linear).
    pub acceleration: f64,
    /// Invert zoom-in / zoom-out direction.
    pub invert: bool,
    /// Idle delay in milliseconds before emitting pinch `Ended` phase.
    pub end_delay_ms: u32,
    /// Extra zoom multiplier when holding `Shift` alongside the zoom modifier.
    pub shift_boost: f64,
}

impl Default for ZoomConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            modifier: ZoomModifier::Primary,
            method: ZoomMethod::Auto,
            gain: 1.45,
            acceleration: 1.35,
            invert: false,
            end_delay_ms: 110,
            shift_boost: 3.16,
        }
    }
}

impl ZoomConfig {
    /// Returns true if zoom should be delivered as continuous `Ctrl + ScrollWheel` rather than
    /// native `NSEventTypeMagnify` pinch for the target application.
    pub fn should_use_ctrl_wheel(&self, app: &AppContext, is_macos: bool) -> bool {
        match self.method {
            ZoomMethod::CtrlWheel => true,
            ZoomMethod::Pinch => false,
            ZoomMethod::Auto => {
                if !is_macos {
                    return true;
                }
                let Some(bid) = app.bundle_id.as_deref() else {
                    return true;
                };
                let b = bid.to_ascii_lowercase();
                let is_native_pinch_app = matches!(
                    b.as_str(),
                    "com.apple.preview"
                        | "com.apple.photos"
                        | "com.apple.maps"
                        | "com.apple.freeform"
                        | "com.apple.safari"
                        | "com.apple.finder"
                        | "com.bohemiancoding.sketch3"
                ) || b.starts_with("com.apple.iwork.")
                    || b.starts_with("com.adobe.")
                    || b.starts_with("com.seriflabs.");
                !is_native_pinch_app
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct GestureButtonConfig {
    /// Enable click and hold+drag gestures on the MX Master 3S thumb gesture button (CID `0x00C3`).
    pub enabled: bool,
    /// Action performed on a quick click (release before dragging past `drag_threshold_px`).
    pub click_action: GestureAction,
    /// Drag travel in pixels required before switching from click to live 3-finger drag.
    pub drag_threshold_px: f64,
    /// Live 3-finger DockSwipe sensitivity multiplier (`1.0` = ~1:1 trackpad feel).
    pub sensitivity: f64,
    /// Natural direction matching macOS 3-finger swipe (drag up = Mission Control, drag down = App Exposé).
    pub natural: bool,
    /// Hold cursor steady while dragging a gesture so pointer does not wander.
    pub freeze_cursor: bool,
}

impl Default for GestureButtonConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            click_action: GestureAction::MissionControl,
            drag_threshold_px: 16.0,
            sensitivity: 1.0,
            natural: true,
            freeze_cursor: true,
        }
    }
}

/// Click action for the MX Master 4 thumb pad, separate from the small gesture button above it.
/// The whole pad is one button. Holding it and dragging uses the `[gesture_button]` drag settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct HapticPanelConfig {
    /// Action performed on a quick click of the panel.
    pub click_action: GestureAction,
}

impl Default for HapticPanelConfig {
    fn default() -> Self {
        Self {
            click_action: GestureAction::MissionControl,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct MiddlePanConfig {
    /// Enable middle-button (wheel-click) drag-to-pan across canvases and documents.
    pub enabled: bool,
    /// Continue coasting with smooth inertia after releasing the middle button.
    pub inertia: bool,
    /// Drag-to-scroll gain multiplier.
    pub gain: f64,
    /// Invert drag pan direction.
    pub invert: bool,
    /// Inertial decay duration in milliseconds after button release.
    pub decay_ms: u32,
}

impl Default for MiddlePanConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            inertia: true,
            gain: 1.0,
            invert: false,
            decay_ms: 220,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PointerConfig {
    /// Enable custom cross-OS pointer acceleration shaping.
    pub enabled: bool,
    /// Linear base pointer speed multiplier (`1.0` = neutral).
    pub speed: f64,
    /// Pointer acceleration intensity (`0.0` = flat / zero acceleration, `0.6875` = macOS-like curve).
    pub acceleration: f64,
}

impl Default for PointerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            speed: 1.0,
            acceleration: 0.6875,
        }
    }
}

/// Per-application override rule supporting macOS bundle IDs, Linux `WM_CLASS`, and Windows `.exe` names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AppRule {
    /// Human-friendly display name (e.g. `"Ponzu"`, `"Apple Messages"`).
    pub name: String,
    /// Case-insensitive identifiers matched against bundle ID, window class, or executable name.
    #[serde(rename = "match")]
    pub match_ids: Vec<String>,
    pub vertical_speed: Option<f64>,
    pub vertical_invert: Option<bool>,
    pub thumb_mode: Option<ThumbMode>,
    pub thumb_speed: Option<f64>,
    pub thumb_invert: Option<bool>,
    pub swipe_idle_ms: Option<u32>,
    pub zoom_method: Option<ZoomMethod>,
    pub zoom_gain: Option<f64>,
    pub zoom_invert: Option<bool>,
    pub middle_pan_enabled: Option<bool>,
}

/// Resolved effective settings for a specific application after merging global defaults with matching [`AppRule`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveProfile {
    pub matched_rule: Option<String>,
    pub vertical: VerticalConfig,
    pub thumb: ThumbConfig,
    pub zoom: ZoomConfig,
    pub middle_pan: MiddlePanConfig,
    pub gesture_button: GestureButtonConfig,
    pub haptic_panel: HapticPanelConfig,
    pub pointer: PointerConfig,
}

impl Config {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.version != 1 {
            return Err(ConfigError::Validation(format!(
                "unsupported config version {} (expected 1)",
                self.version
            )));
        }
        check_finite_range("vertical.base_speed", self.vertical.base_speed, 0.05, 50.0)?;
        check_finite_range(
            "vertical.acceleration",
            self.vertical.acceleration,
            0.0,
            100.0,
        )?;
        check_finite_range("vertical.brake", self.vertical.brake, 0.1, 20.0)?;
        check_finite_range("vertical.shift_boost", self.vertical.shift_boost, 0.1, 20.0)?;
        if self.vertical.glide_ms > 2000 {
            return Err(ConfigError::Validation(
                "vertical.glide_ms must be <= 2000".to_string(),
            ));
        }

        check_finite_range("thumb.speed", self.thumb.speed.abs(), 0.01, 50.0)?;
        check_finite_range("thumb.acceleration", self.thumb.acceleration, 0.1, 10.0)?;
        if !(20..=2000).contains(&self.thumb.swipe_idle_ms) {
            return Err(ConfigError::Validation(
                "thumb.swipe_idle_ms must be between 20 and 2000".to_string(),
            ));
        }

        check_finite_range("zoom.gain", self.zoom.gain, 0.05, 20.0)?;
        check_finite_range("zoom.acceleration", self.zoom.acceleration, 0.1, 10.0)?;
        check_finite_range("zoom.shift_boost", self.zoom.shift_boost, 0.1, 20.0)?;
        if !(20..=2000).contains(&self.zoom.end_delay_ms) {
            return Err(ConfigError::Validation(
                "zoom.end_delay_ms must be between 20 and 2000".to_string(),
            ));
        }

        check_finite_range("middle_pan.gain", self.middle_pan.gain, 0.05, 20.0)?;
        check_finite_range(
            "gesture_button.drag_threshold_px",
            self.gesture_button.drag_threshold_px,
            2.0,
            200.0,
        )?;
        check_finite_range(
            "gesture_button.sensitivity",
            self.gesture_button.sensitivity,
            0.1,
            10.0,
        )?;
        check_finite_range("pointer.speed", self.pointer.speed, 0.05, 20.0)?;
        check_finite_range("pointer.acceleration", self.pointer.acceleration, 0.0, 10.0)?;

        if self.device.torque == 0 || self.device.torque > 100 {
            return Err(ConfigError::Validation(
                "device.torque must be between 1 and 100".to_string(),
            ));
        }

        for rule in &self.apps {
            if rule.match_ids.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "app rule `{}` must define at least one entry in `match`",
                    rule.name
                )));
            }
            if let Some(s) = rule.thumb_speed {
                check_finite_range("apps.thumb_speed", s.abs(), 0.01, 50.0)?;
            }
            if let Some(g) = rule.zoom_gain {
                check_finite_range("apps.zoom_gain", g, 0.05, 20.0)?;
            }
            if let Some(v) = rule.vertical_speed {
                check_finite_range("apps.vertical_speed", v, 0.05, 50.0)?;
            }
        }
        Ok(())
    }

    /// Resolve effective physics and gesture behavior for an [`AppContext`].
    pub fn resolve_for_app(&self, app: &AppContext) -> EffectiveProfile {
        let mut profile = EffectiveProfile {
            matched_rule: None,
            vertical: self.vertical.clone(),
            thumb: self.thumb.clone(),
            zoom: self.zoom.clone(),
            middle_pan: self.middle_pan.clone(),
            gesture_button: self.gesture_button.clone(),
            haptic_panel: self.haptic_panel.clone(),
            pointer: self.pointer.clone(),
        };

        let candidates: Vec<String> = [
            app.bundle_id.as_deref(),
            app.window_class.as_deref(),
            app.process_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(|s| s.to_ascii_lowercase())
        .collect();

        if candidates.is_empty() {
            return profile;
        }

        for rule in &self.apps {
            let matched = rule.match_ids.iter().any(|pattern| {
                let pat = pattern.to_ascii_lowercase();
                candidates
                    .iter()
                    .any(|cand| cand == &pat || cand.ends_with(&format!(".{pat}")))
            }) || candidates
                .iter()
                .any(|cand| cand == &rule.name.to_ascii_lowercase());

            if matched {
                profile.matched_rule = Some(rule.name.clone());
                if let Some(v) = rule.vertical_speed {
                    profile.vertical.base_speed = v;
                }
                if let Some(inv) = rule.vertical_invert {
                    profile.vertical.invert = inv;
                }
                if let Some(mode) = rule.thumb_mode {
                    profile.thumb.mode = mode;
                }
                if let Some(s) = rule.thumb_speed {
                    profile.thumb.speed = s;
                }
                if let Some(inv) = rule.thumb_invert {
                    profile.thumb.invert = inv;
                }
                if let Some(ms) = rule.swipe_idle_ms {
                    profile.thumb.swipe_idle_ms = ms;
                }
                if let Some(m) = rule.zoom_method {
                    profile.zoom.method = m;
                }
                if let Some(g) = rule.zoom_gain {
                    profile.zoom.gain = g;
                }
                if let Some(inv) = rule.zoom_invert {
                    profile.zoom.invert = inv;
                }
                if let Some(en) = rule.middle_pan_enabled {
                    profile.middle_pan.enabled = en;
                }
                break;
            }
        }

        profile
    }

    /// Generate the complete JSON Schema for `config.toml` (used by `detent schema`).
    pub fn json_schema() -> schemars::schema::RootSchema {
        schemars::schema_for!(Config)
    }
}

fn check_finite_range(name: &str, value: f64, min: f64, max: f64) -> Result<(), ConfigError> {
    if !value.is_finite() || value < min || value > max {
        return Err(ConfigError::Validation(format!(
            "{name} must be finite and within {min}..={max} (got {value})"
        )));
    }
    Ok(())
}

/// Filesystem-backed config store with atomic writes, automatic history snapshots, and rollback.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    config_path: PathBuf,
}

impl ConfigStore {
    pub fn new(config_path: PathBuf) -> Self {
        Self { config_path }
    }

    /// Cross-platform default config path:
    /// 1. `$DETENT_CONFIG` if set
    /// 2. `$XDG_CONFIG_HOME/detent/config.toml` on Unix
    /// 3. `~/.config/detent/config.toml` on macOS/Linux, `%APPDATA%\detent\config.toml` on Windows
    pub fn resolve_default() -> Self {
        if let Ok(explicit) = std::env::var("DETENT_CONFIG")
            && !explicit.trim().is_empty()
        {
            return Self::new(PathBuf::from(explicit));
        }

        #[cfg(not(target_os = "windows"))]
        {
            if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
                return Self::new(PathBuf::from(xdg).join("detent").join("config.toml"));
            }
            if let Some(home) = std::env::var_os("HOME") {
                let home_path = PathBuf::from(home);
                let xdg_default = home_path.join(".config").join("detent").join("config.toml");
                if xdg_default.exists() {
                    return Self::new(xdg_default);
                }
                let dot_fallback = home_path.join(".detent").join("config.toml");
                if dot_fallback.exists() {
                    return Self::new(dot_fallback);
                }
                return Self::new(xdg_default);
            }
            Self::new(PathBuf::from("detent").join("config.toml"))
        }

        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            Self::new(base.join("detent").join("config.toml"))
        }
    }

    pub fn path(&self) -> &Path {
        &self.config_path
    }

    pub fn dir(&self) -> PathBuf {
        self.config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn history_dir(&self) -> PathBuf {
        self.dir().join("history")
    }

    pub fn last_good_path(&self) -> PathBuf {
        self.dir().join("last-good.toml")
    }

    pub fn socket_path(&self) -> PathBuf {
        self.dir().join("detent.sock")
    }

    pub fn load(&self) -> Result<Config, ConfigError> {
        let raw = fs::read_to_string(&self.config_path).map_err(|source| ConfigError::Read {
            path: self.config_path.clone(),
            source,
        })?;
        let cfg: Config = toml::from_str(&raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads config if present, falling back to `last-good.toml` or embedded default if absent.
    pub fn load_or_default(&self) -> Result<(Config, bool), ConfigError> {
        if self.config_path.exists() {
            Ok((self.load()?, true))
        } else {
            Ok((Config::default(), false))
        }
    }

    /// Validate TOML content, snapshot the existing file to `history/`, atomically replace `config.toml`,
    /// and update `last-good.toml`.
    pub fn write_validated_toml(&self, raw_toml: &str) -> Result<Config, ConfigError> {
        let parsed: Config = toml::from_str(raw_toml)?;
        parsed.validate()?;

        let dir = self.dir();
        fs::create_dir_all(&dir).map_err(|source| ConfigError::Write {
            path: dir.clone(),
            source,
        })?;

        if self.config_path.exists() {
            let hist_dir = self.history_dir();
            fs::create_dir_all(&hist_dir).map_err(|source| ConfigError::Write {
                path: hist_dir.clone(),
                source,
            })?;
            let stamp = Utc::now().format("%Y%m%d-%H%M%S%.3f");
            let snap = hist_dir.join(format!("{stamp}.toml"));
            if let Ok(prev) = fs::read_to_string(&self.config_path) {
                let _ = fs::write(&snap, prev);
            }
        }

        let tmp = dir.join(".config.toml.tmp");
        fs::write(&tmp, raw_toml).map_err(|source| ConfigError::Write {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, &self.config_path).map_err(|source| ConfigError::Write {
            path: self.config_path.clone(),
            source,
        })?;
        let _ = fs::write(self.last_good_path(), raw_toml);

        Ok(parsed)
    }

    pub fn write_config(&self, cfg: &Config) -> Result<(), ConfigError> {
        cfg.validate()?;
        let rendered = toml::to_string_pretty(cfg)?;
        self.write_validated_toml(&rendered)?;
        Ok(())
    }

    /// List config history snapshots newest-first.
    pub fn list_history(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.history_dir()) else {
            return Vec::new();
        };
        let mut snaps: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
            .collect();
        snaps.sort();
        snaps.reverse();
        snaps
    }

    /// Restore the most recent history snapshot (or `last-good.toml`) into `config.toml`.
    pub fn rollback(&self) -> Result<(PathBuf, Config), ConfigError> {
        let candidate = self
            .list_history()
            .into_iter()
            .next()
            .or_else(|| {
                let lg = self.last_good_path();
                lg.exists().then_some(lg)
            })
            .ok_or(ConfigError::NoRollbackSnapshot)?;

        let content = fs::read_to_string(&candidate).map_err(|source| ConfigError::Read {
            path: candidate.clone(),
            source,
        })?;
        let parsed: Config = toml::from_str(&content)?;
        parsed.validate()?;

        let tmp = self.dir().join(".config.toml.rollback.tmp");
        fs::write(&tmp, &content).map_err(|source| ConfigError::Write {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, &self.config_path).map_err(|source| ConfigError::Write {
            path: self.config_path.clone(),
            source,
        })?;
        let _ = fs::write(self.last_good_path(), &content);

        // Consume the snapshot we just popped so repeated rollbacks walk backward cleanly.
        if candidate.parent() == Some(self.history_dir().as_path()) {
            let _ = fs::remove_file(&candidate);
        }

        Ok((candidate, parsed))
    }

    /// Mutate a dotted key (e.g. `zoom.gain`, `vertical.base_speed`, `device.wheel_mode`)
    /// safely via JSON/TOML round-trip, validation, and atomic snapshot write.
    pub fn set_dotted_key(&self, key: &str, raw_value: &str) -> Result<Config, ConfigError> {
        let (cfg, _) = self.load_or_default()?;
        let mut value =
            serde_json::to_value(&cfg).map_err(|e| ConfigError::Validation(e.to_string()))?;

        let parts: Vec<&str> = key.split('.').collect();
        if parts.is_empty() {
            return Err(ConfigError::UnknownKey(key.to_string()));
        }

        let parsed_leaf = parse_cli_scalar(raw_value);
        let mut cursor = &mut value;
        for segment in &parts[..parts.len() - 1] {
            cursor = cursor
                .get_mut(*segment)
                .ok_or_else(|| ConfigError::UnknownKey(key.to_string()))?;
        }
        let last = parts[parts.len() - 1];
        let Some(obj) = cursor.as_object_mut() else {
            return Err(ConfigError::UnknownKey(key.to_string()));
        };
        if !obj.contains_key(last) {
            return Err(ConfigError::UnknownKey(key.to_string()));
        }
        obj.insert(last.to_string(), parsed_leaf);

        let updated: Config = serde_json::from_value(value)
            .map_err(|e| ConfigError::Validation(format!("invalid value for `{key}`: {e}")))?;
        updated.validate()?;
        self.write_config(&updated)?;
        Ok(updated)
    }
}

fn parse_cli_scalar(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if trimmed == "null" || trimmed == "none" {
        return serde_json::Value::Null;
    }
    if trimmed == "true" {
        return serde_json::Value::Bool(true);
    }
    if trimmed == "false" {
        return serde_json::Value::Bool(false);
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return serde_json::Value::Number(i.into());
    }
    if let Ok(f) = trimmed.parse::<f64>()
        && let Some(n) = serde_json::Number::from_f64(f)
    {
        return serde_json::Value::Number(n);
    }
    serde_json::Value::String(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_presets_validate() {
        let mx: Config = toml::from_str(PRESET_MX_MASTER_3S_CANVAS).unwrap();
        mx.validate().unwrap();
        assert!((mx.vertical.base_speed - 0.35).abs() < 1e-6);
        assert!((mx.zoom.gain - 0.55).abs() < 1e-6);
        assert_eq!(mx.zoom.method, ZoomMethod::Auto);
        assert_eq!(
            mx.gesture_button.click_action,
            GestureAction::MissionControl
        );

        let def: Config = toml::from_str(PRESET_DEFAULT).unwrap();
        def.validate().unwrap();
    }

    #[test]
    fn resolves_per_app_overrides_cross_platform() {
        let cfg: Config = toml::from_str(PRESET_MX_MASTER_3S_CANVAS).unwrap();

        let msg = cfg.resolve_for_app(&AppContext {
            bundle_id: Some("com.apple.MobileSMS".into()),
            ..Default::default()
        });
        assert_eq!(msg.matched_rule.as_deref(), Some("Apple Messages"));
        assert_eq!(msg.thumb.mode, ThumbMode::TrackpadSwipe);
        assert_eq!(msg.thumb.swipe_idle_ms, 140);

        let ponzu_win = cfg.resolve_for_app(&AppContext {
            process_name: Some("Ponzu.exe".into()),
            ..Default::default()
        });
        assert_eq!(ponzu_win.matched_rule.as_deref(), Some("Ponzu"));
        assert_eq!(ponzu_win.thumb.mode, ThumbMode::SmoothPan);
        assert_eq!(ponzu_win.zoom.method, ZoomMethod::CtrlWheel);
        assert!((ponzu_win.zoom.gain - 0.60).abs() < 1e-6);
    }

    #[test]
    fn snapshot_set_and_rollback_roundtrip() {
        let dir = std::env::temp_dir().join(format!("detent-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ConfigStore::new(dir.join("config.toml"));

        let initial = Config::default();
        store.write_config(&initial).unwrap();

        let updated = store.set_dotted_key("zoom.gain", "2.1").unwrap();
        assert!((updated.zoom.gain - 2.1).abs() < 1e-6);
        assert_eq!(store.list_history().len(), 1);

        let (_, restored) = store.rollback().unwrap();
        assert!((restored.zoom.gain - 1.45).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_ranges() {
        let mut cfg = Config::default();
        cfg.zoom.gain = -1.0;
        assert!(cfg.validate().is_err());
    }
}
