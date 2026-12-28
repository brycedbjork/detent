mod ipc_server;

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use detent_core::config::{
    Config, ConfigStore, PRESET_DEFAULT, PRESET_MX_MASTER_3S_CANVAS, WheelMode,
};
use detent_core::engine::DetentEngine;
use detent_core::hidpp::ProbedDevice;
use detent_core::ipc::{DaemonStatus, IpcRequest, IpcResponse};
use detent_platform::{CheckStatus, DaemonControl, DoctorCheck, RunOptions};
use notify::{EventKind, RecursiveMode, Watcher};
use tracing::{info, warn};

const EMBEDDED_SKILL_MD: &str = include_str!("../../../skills/detent/SKILL.md");

#[derive(Parser)]
#[command(
    name = "detent",
    version,
    about = "Agent-native, cross-platform mouse feel daemon in Rust."
)]
struct Cli {
    /// Override path to config.toml (defaults to $DETENT_CONFIG or ~/.config/detent/config.toml)
    #[arg(long, global = true, env = "DETENT_CONFIG")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Copy, Clone, ValueEnum)]
enum PresetArg {
    /// Calibrated Logitech MX Master 3S preset for infinite canvases + Messages/Mail swipe-to-reply
    #[value(name = "mx-master-3s-canvas", alias = "mx-master3s-canvas")]
    MxMaster3sCanvas,
    /// Universal smooth-scroll & decoupled zoom starter for any mouse
    Default,
}

#[derive(Copy, Clone, ValueEnum)]
enum ClutchArg {
    Free,
    Ratchet,
    Smartshift,
}

impl From<ClutchArg> for WheelMode {
    fn from(arg: ClutchArg) -> Self {
        match arg {
            ClutchArg::Free => WheelMode::FreeSpin,
            ClutchArg::Ratchet => WheelMode::Ratchet,
            ClutchArg::Smartshift => WheelMode::SmartShift,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Run the background daemon (tiny tray status icon + hot-reloading config + local IPC)
    Run {
        /// Disable the minimal menu bar / system tray status icon (pure headless)
        #[arg(long)]
        no_tray: bool,
        /// Observe events and record telemetry without modifying hardware or injecting OS events
        #[arg(long)]
        dry_run: bool,
        /// Prompt macOS Accessibility dialog on launch if not yet granted
        #[arg(long)]
        prompt_permissions: bool,
    },
    /// Check OS permissions, HID++ interfaces, config validity, and conflicting mouse utilities
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Probe direct Logitech HID++ devices and receiver slots
    Devices {
        #[arg(long)]
        json: bool,
    },
    /// Query the running daemon's live status
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Emit the complete JSON Schema for config.toml (for agents & editors)
    Schema,
    /// Validate a config.toml file without applying it
    Validate {
        path: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Show the resolved effective vertical, thumb, zoom, and pan profile for a given app
    Explain {
        /// Bundle ID, executable name, WM_CLASS, or rule name (e.g. "Ponzu" or "com.apple.MobileSMS")
        #[arg(long, default_value = "global")]
        app: String,
        #[arg(long)]
        json: bool,
    },
    /// Initialize a starter config.toml on the filesystem
    Init {
        #[arg(long, value_enum, default_value_t = PresetArg::MxMaster3sCanvas)]
        preset: PresetArg,
        /// Overwrite an existing config.toml (previous copy is snapshotted to history/)
        #[arg(long)]
        force: bool,
    },
    /// Inspect or safely mutate config.toml (every change validates and saves a rollback snapshot)
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Stream recent or live decoded input -> output events from the running daemon
    Monitor {
        #[arg(long)]
        json: bool,
        /// Capture live events for N seconds (0 = print recent ring buffer and exit)
        #[arg(short = 's', long, default_value_t = 0)]
        seconds: u64,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Ask the running daemon to reload config.toml immediately
    Reload,
    /// Pause event processing (passes raw OS scroll straight through)
    Pause,
    /// Resume event processing
    Resume,
    /// Switch the MagSpeed hardware wheel clutch mode immediately
    Clutch {
        #[arg(value_enum)]
        mode: ClutchArg,
    },
    /// Reset volatile Logitech HID++ modes (8x hi-res & diverted thumb) back to native OS defaults
    Release,
    /// Roll back config.toml to the previous snapshot and hot-reload the running daemon
    Rollback,
    /// List available config rollback snapshots
    History {
        #[arg(long)]
        json: bool,
    },
    /// Print or install the bundled Agent Skill (SKILL.md) for Claude Code, Codex, Antigravity, Cursor
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the active config.toml path
    Path,
    /// Print the active config.toml contents (or JSON with --json)
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Safely set a dotted key (e.g. `detent config set zoom.gain 1.75`) with snapshot & live reload
    Set { key: String, value: String },
}

#[derive(Subcommand)]
enum SkillAction {
    /// Print the embedded SKILL.md to stdout
    Print,
    /// Install SKILL.md into standard agent skill directories (~/.agents/skills/detent & ~/.claude/skills/detent)
    Install {
        /// Optional explicit target directory to install SKILL.md into
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

struct RuntimeControl {
    store: ConfigStore,
    engine: Arc<Mutex<DetentEngine>>,
    last_config_error: Arc<Mutex<Option<String>>>,
}

impl RuntimeControl {
    fn reload_inner(&self) -> Result<(), String> {
        match self.store.load() {
            Ok(cfg) => {
                detent_platform::apply_live_config(&cfg);
                self.engine.lock().unwrap().swap_config(cfg);
                *self.last_config_error.lock().unwrap() = None;
                info!("Hot-reloaded config from {}", self.store.path().display());
                Ok(())
            }
            Err(e) => {
                let msg = e.to_string();
                warn!("Kept previous valid config after reload error: {msg}");
                *self.last_config_error.lock().unwrap() = Some(msg.clone());
                Err(msg)
            }
        }
    }
}

impl DaemonControl for RuntimeControl {
    fn toggle_pause(&self) -> bool {
        let mut eng = self.engine.lock().unwrap();
        let next = !eng.is_paused();
        eng.set_paused(next);
        info!("detent paused={next}");
        next
    }

    fn reload_config(&self) -> Result<(), String> {
        self.reload_inner()
    }

    fn set_clutch(&self, mode: WheelMode) -> Result<(), String> {
        let mut cfg = (*self.engine.lock().unwrap().config_snapshot()).clone();
        cfg.device.wheel_mode = mode;
        self.engine.lock().unwrap().swap_config(cfg.clone());
        detent_platform::apply_hardware_config(&cfg)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn config_dir(&self) -> PathBuf {
        self.store.dir()
    }

    fn request_quit(&self) {
        #[cfg(target_os = "macos")]
        detent_platform::macos::request_stop();
        #[cfg(target_os = "linux")]
        detent_platform::linux::request_stop();
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let store = match cli.config {
        Some(p) => ConfigStore::new(p),
        None => ConfigStore::resolve_default(),
    };

    match cli.command {
        Commands::Schema => {
            let schema = Config::json_schema();
            println!("{}", serde_json::to_string_pretty(&schema)?);
        }

        Commands::Validate { path, json } => {
            let target = path.map(ConfigStore::new).unwrap_or_else(|| store.clone());
            match target.load() {
                Ok(cfg) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "valid": true,
                                "path": target.path(),
                                "apps_count": cfg.apps.len(),
                                "wheel_mode": cfg.device.wheel_mode,
                            }))?
                        );
                    } else {
                        println!(
                            "OK: {} is valid ({} app rule(s))",
                            target.path().display(),
                            cfg.apps.len()
                        );
                    }
                }
                Err(e) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "valid": false,
                                "path": target.path(),
                                "error": e.to_string(),
                            }))?
                        );
                    } else {
                        eprintln!("INVALID: {e}");
                    }
                    std::process::exit(1);
                }
            }
        }

        Commands::Explain { app, json } => {
            let (cfg, _) = store.load_or_default()?;
            let eng = DetentEngine::new(cfg, cfg!(target_os = "macos"));
            let profile = eng.explain(&app);
            if json {
                println!("{}", serde_json::to_string_pretty(&profile)?);
            } else {
                println!(
                    "App query: {app} (matched rule: {})",
                    profile.matched_rule.as_deref().unwrap_or("Global Default")
                );
                println!(
                    "  Vertical:   speed={} accel={} glide={}ms brake={} invert={} shift_boost={}x",
                    profile.vertical.base_speed,
                    profile.vertical.acceleration,
                    profile.vertical.glide_ms,
                    profile.vertical.brake,
                    profile.vertical.invert,
                    profile.vertical.shift_boost,
                );
                println!(
                    "  Thumb:      mode={:?} speed={}x invert={} swipe_idle={}ms",
                    profile.thumb.mode,
                    profile.thumb.speed,
                    profile.thumb.invert,
                    profile.thumb.swipe_idle_ms,
                );
                println!(
                    "  Zoom:       modifier={:?} gain={}x accel={} end_delay={}ms",
                    profile.zoom.modifier,
                    profile.zoom.gain,
                    profile.zoom.acceleration,
                    profile.zoom.end_delay_ms,
                );
                println!(
                    "  Middle pan: enabled={} inertia={} gain={}x",
                    profile.middle_pan.enabled, profile.middle_pan.inertia, profile.middle_pan.gain
                );
                println!(
                    "  Pointer:    enabled={} speed={}x accel={}",
                    profile.pointer.enabled, profile.pointer.speed, profile.pointer.acceleration
                );
            }
        }

        Commands::Init { preset, force } => {
            if store.path().exists() && !force {
                bail!(
                    "config already exists at {} (pass --force to overwrite with automatic snapshot)",
                    store.path().display()
                );
            }
            let content = match preset {
                PresetArg::MxMaster3sCanvas => PRESET_MX_MASTER_3S_CANVAS,
                PresetArg::Default => PRESET_DEFAULT,
            };
            store.write_validated_toml(content)?;
            println!("Wrote starter config to {}", store.path().display());
        }

        Commands::Config { action } => match action {
            ConfigAction::Path => println!("{}", store.path().display()),
            ConfigAction::Show { json } => {
                let (cfg, from_disk) = store.load_or_default()?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "path": store.path(),
                            "exists": from_disk,
                            "config": cfg,
                        }))?
                    );
                } else if from_disk {
                    println!("{}", fs::read_to_string(store.path())?);
                } else {
                    println!(
                        "# (default — file not yet written to {})",
                        store.path().display()
                    );
                    println!("{}", toml::to_string_pretty(&cfg)?);
                }
            }
            ConfigAction::Set { key, value } => {
                let updated = store.set_dotted_key(&key, &value)?;
                // Best-effort hot reload if daemon is running
                let reloaded =
                    ipc_server::send_request(&store.socket_path(), &IpcRequest::Reload).is_ok();
                println!(
                    "Updated `{key}` = `{value}` in {} (snapshot saved; live daemon reloaded: {reloaded})",
                    store.path().display()
                );
                let _ = updated;
            }
        },

        Commands::Devices { json } => {
            let discovered = detent_platform::probe_devices()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&discovered)?);
            } else {
                println!("OS: {}", discovered.os);
                println!(
                    "Logitech HID++ interfaces ({}):",
                    discovered.raw_hid_receivers.len()
                );
                for r in &discovered.raw_hid_receivers {
                    println!(
                        "  - {} (VID 0x{:04x} PID 0x{:04x}, {}, page 0x{:04x}/0x{:02x})",
                        r.product_name,
                        r.vendor_id,
                        r.product_id,
                        r.transport,
                        r.usage_page,
                        r.usage
                    );
                }
                println!(
                    "Probed HID++ 2.0 devices ({}):",
                    discovered.hidpp_devices.len()
                );
                for d in &discovered.hidpp_devices {
                    let batt = d
                        .battery_percent
                        .map(|b| format!("{b}%"))
                        .unwrap_or_else(|| "n/a".into());
                    println!(
                        "  - [slot {}] {} ({:?}, HID++ {}.{}, battery {}, hires={:?}, thumb={:?}, smartshift={:?})",
                        d.device_index,
                        d.name,
                        d.device_type,
                        d.protocol_major,
                        d.protocol_minor,
                        batt,
                        d.features.hires_wheel,
                        d.features.thumb_wheel,
                        d.features.smartshift_enhanced.or(d.features.smartshift),
                    );
                }
            }
        }

        Commands::Doctor { json } => {
            let config_ok = store.load().is_ok();
            let mut report = detent_platform::run_doctor(store.path(), config_ok);
            // The checks above speak for this terminal; the daemon has its own permissions.
            if let Ok(IpcResponse::DaemonStatus(DaemonStatus {
                input_active: Some(active),
                ..
            })) = ipc_server::send_request(&store.socket_path(), &IpcRequest::Status)
            {
                report.checks.push(DoctorCheck {
                    id: "daemon.input".into(),
                    status: if active {
                        CheckStatus::Ok
                    } else {
                        CheckStatus::Error
                    },
                    summary: if active {
                        "The running daemon receives mouse events".into()
                    } else {
                        "The running daemon receives no mouse events, so nothing is smoothed"
                            .into()
                    },
                    hint: (!active).then(|| {
                        "In Privacy & Security, approve Detent.app under System & App Protection Override (macOS 27.3), Device Control and Data Access, or Accessibility. After a rebuild, remove its old row and add the app again.".into()
                    }),
                });
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("detent doctor ({} / {})", report.os, report.arch);
                for c in &report.checks {
                    let tag = match c.status {
                        CheckStatus::Ok => "[OK]  ",
                        CheckStatus::Warn => "[WARN]",
                        CheckStatus::Error => "[ERR] ",
                    };
                    println!("  {tag} {}: {}", c.id, c.summary);
                    if let Some(hint) = &c.hint {
                        println!("         hint: {hint}");
                    }
                }
            }
        }

        Commands::Status { json } => {
            let resp = ipc_server::send_request(&store.socket_path(), &IpcRequest::Status);
            match resp {
                Ok(IpcResponse::DaemonStatus(st)) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&st)?);
                    } else {
                        println!(
                            "detent running (pid {}, paused={}, os={})",
                            st.pid, st.paused, st.os
                        );
                        if st.input_active == Some(false) {
                            println!(
                                "  waiting for permission: no mouse events yet (see `detent doctor`)"
                            );
                        }
                        println!("  config: {}", st.config_path);
                        println!("  active app: {}", st.active_app);
                        if let Some(dev) = st.active_device {
                            println!(
                                "  device: {} (slot {}, battery {:?}%)",
                                dev.name, dev.device_index, dev.battery_percent
                            );
                        }
                        if let Some(err) = st.last_config_error {
                            println!("  last config error (kept last good): {err}");
                        }
                    }
                }
                Ok(other) => println!("{}", serde_json::to_string_pretty(&other)?),
                Err(_) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "running": false,
                                "os": detent_platform::current_os_name(),
                                "config_path": store.path(),
                            }))?
                        );
                    } else {
                        println!("detent daemon is not running (start with `detent run`)");
                    }
                }
            }
        }

        Commands::Reload => {
            let resp = ipc_server::send_request(&store.socket_path(), &IpcRequest::Reload)?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }

        Commands::Pause => {
            let resp = ipc_server::send_request(&store.socket_path(), &IpcRequest::Pause)?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }

        Commands::Resume => {
            let resp = ipc_server::send_request(&store.socket_path(), &IpcRequest::Resume)?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }

        Commands::Clutch { mode } => {
            let wheel_mode: WheelMode = mode.into();
            if let Ok(resp) = ipc_server::send_request(
                &store.socket_path(),
                &IpcRequest::SetClutch { mode: wheel_mode },
            ) {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                let (mut cfg, _) = store.load_or_default()?;
                cfg.device.wheel_mode = wheel_mode;
                let dev = detent_platform::apply_hardware_config(&cfg)?;
                println!(
                    "Applied clutch {:?} directly (device: {})",
                    wheel_mode,
                    dev.map(|d| d.name)
                        .unwrap_or_else(|| "none detected".into())
                );
            }
        }

        Commands::Release => {
            let (mut cfg, _) = store.load_or_default()?;
            cfg.device.hi_res_wheel = false;
            cfg.device.divert_thumb = false;
            cfg.device.divert_gesture_button = false;
            cfg.device.divert_haptic_panel = false;
            cfg.device.wheel_mode = WheelMode::Ratchet;
            let dev = detent_platform::apply_hardware_config(&cfg)?;
            println!(
                "Released volatile HID++ modes to native OS defaults (device: {})",
                dev.map(|d| d.name).unwrap_or_else(|| "none awake".into())
            );
        }

        Commands::Rollback => {
            let (restored_from, _) = store.rollback()?;
            let reloaded =
                ipc_server::send_request(&store.socket_path(), &IpcRequest::Reload).is_ok();
            println!(
                "Rolled back {} from snapshot {} (live daemon reloaded: {reloaded})",
                store.path().display(),
                restored_from.display()
            );
        }

        Commands::History { json } => {
            let snaps = store.list_history();
            if json {
                println!("{}", serde_json::to_string_pretty(&snaps)?);
            } else if snaps.is_empty() {
                println!(
                    "No config snapshots yet under {}",
                    store.history_dir().display()
                );
            } else {
                for s in snaps {
                    println!("{}", s.display());
                }
            }
        }

        Commands::Monitor {
            json,
            seconds,
            limit,
        } => {
            let mut seen_ts = 0u64;
            let start = Instant::now();
            loop {
                let resp = ipc_server::send_request(
                    &store.socket_path(),
                    &IpcRequest::Telemetry { limit },
                )?;
                if let IpcResponse::Telemetry { records } = resp {
                    for r in records {
                        if r.timestamp_ms <= seen_ts {
                            continue;
                        }
                        seen_ts = r.timestamp_ms;
                        if json {
                            println!("{}", serde_json::to_string(&r)?);
                        } else {
                            println!(
                                "[{}] {:<11} {:<24} {} -> {}",
                                r.timestamp_ms, r.channel, r.app, r.input, r.output
                            );
                        }
                    }
                }
                if seconds == 0 || start.elapsed() >= Duration::from_secs(seconds) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(120));
            }
        }

        Commands::Skill { action } => match action {
            SkillAction::Print => print!("{EMBEDDED_SKILL_MD}"),
            SkillAction::Install { dir } => {
                let targets = if let Some(d) = dir {
                    vec![d.join("SKILL.md")]
                } else {
                    let home = std::env::var_os("HOME")
                        .or_else(|| std::env::var_os("USERPROFILE"))
                        .map(PathBuf::from)
                        .context("could not determine HOME directory")?;
                    let mut paths = vec![
                        home.join(".agents/skills/detent/SKILL.md"),
                        home.join(".claude/skills/detent/SKILL.md"),
                    ];
                    let ponzu_agy_skills = home.join(
                        "Library/Application Support/Ponzu/agents/antigravity/.agents/skills",
                    );
                    if ponzu_agy_skills.is_dir() {
                        paths.push(ponzu_agy_skills.join("detent/SKILL.md"));
                    }
                    paths
                };
                for path in targets {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&path, EMBEDDED_SKILL_MD)?;
                    println!("Installed detent skill -> {}", path.display());
                }
            }
        },

        Commands::Run {
            no_tray,
            dry_run,
            prompt_permissions,
        } => {
            let (cfg, from_disk) = store.load_or_default()?;
            if !from_disk {
                info!(
                    "No config at {} — using built-in defaults (run `detent init` to persist)",
                    store.path().display()
                );
            }
            let engine = Arc::new(Mutex::new(DetentEngine::new(
                cfg,
                cfg!(target_os = "macos"),
            )));
            let last_config_error = Arc::new(Mutex::new(None::<String>));
            let active_device = Arc::new(Mutex::new(None::<ProbedDevice>));

            let control = Arc::new(RuntimeControl {
                store: store.clone(),
                engine: Arc::clone(&engine),
                last_config_error: Arc::clone(&last_config_error),
            });

            // Hot-reload watcher on config directory
            let watch_ctrl = Arc::clone(&control);
            let watch_dir = store.dir();
            let _ = fs::create_dir_all(&watch_dir);
            let mut watcher =
                notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                    if let Ok(event) = res
                        && matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_))
                    {
                        let _ = watch_ctrl.reload_inner();
                    }
                })?;
            let _ = watcher.watch(&watch_dir, RecursiveMode::NonRecursive);

            // Start local JSON-lines IPC server for agent commands
            let ipc_engine = Arc::clone(&engine);
            let ipc_ctrl = Arc::clone(&control);
            let ipc_err = Arc::clone(&last_config_error);
            let ipc_dev = Arc::clone(&active_device);
            let ipc_store = store.clone();
            ipc_server::spawn_server(store.socket_path(), move |req| match req {
                IpcRequest::Status => {
                    let eng = ipc_engine.lock().unwrap();
                    let snap = eng.config_snapshot();
                    IpcResponse::DaemonStatus(DaemonStatus {
                        running: true,
                        paused: eng.is_paused(),
                        input_active: detent_platform::input_active(),
                        pid: std::process::id(),
                        os: detent_platform::current_os_name().to_string(),
                        config_path: ipc_store.path().display().to_string(),
                        last_config_error: ipc_err.lock().unwrap().clone(),
                        active_app: eng.last_app().display_label(),
                        active_device: ipc_dev.lock().unwrap().clone(),
                        wheel_mode: snap.device.wheel_mode,
                    })
                }
                IpcRequest::Reload => match ipc_ctrl.reload_config() {
                    Ok(()) => IpcResponse::Ok {
                        message: "reloaded config.toml".into(),
                    },
                    Err(e) => IpcResponse::Error { message: e },
                },
                IpcRequest::Pause => {
                    ipc_engine.lock().unwrap().set_paused(true);
                    IpcResponse::Ok {
                        message: "paused".into(),
                    }
                }
                IpcRequest::Resume => {
                    ipc_engine.lock().unwrap().set_paused(false);
                    IpcResponse::Ok {
                        message: "resumed".into(),
                    }
                }
                IpcRequest::SetClutch { mode } => match ipc_ctrl.set_clutch(mode) {
                    Ok(()) => IpcResponse::Ok {
                        message: format!("clutch set to {mode:?}"),
                    },
                    Err(e) => IpcResponse::Error { message: e },
                },
                IpcRequest::Explain { app } => {
                    let profile = ipc_engine.lock().unwrap().explain(&app);
                    IpcResponse::Profile(profile)
                }
                IpcRequest::Telemetry { limit } => {
                    let records = ipc_engine.lock().unwrap().recent_telemetry(limit);
                    IpcResponse::Telemetry { records }
                }
                IpcRequest::Rollback => match ipc_store.rollback() {
                    Ok((snap, cfg)) => {
                        ipc_engine.lock().unwrap().swap_config(cfg);
                        *ipc_err.lock().unwrap() = None;
                        IpcResponse::Ok {
                            message: format!("rolled back to {}", snap.display()),
                        }
                    }
                    Err(e) => IpcResponse::Error {
                        message: e.to_string(),
                    },
                },
                IpcRequest::Stop => {
                    ipc_ctrl.request_quit();
                    IpcResponse::Ok {
                        message: "stopping".into(),
                    }
                }
            })?;

            info!(
                "Starting detent daemon (tray={}, dry_run={})",
                !no_tray, dry_run
            );
            let res = detent_platform::run_daemon(
                engine,
                control,
                active_device,
                RunOptions {
                    show_tray: !no_tray,
                    dry_run,
                    prompt_permissions,
                },
            );
            drop(watcher);
            let _ = fs::remove_file(store.socket_path());
            res?;
        }
    }

    Ok(())
}
