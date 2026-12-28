<p align="left">
  <img src="assets/icon-1024.png" width="84" alt="detent app icon" />
</p>

# detent

**An agent-native, cross-platform mouse feel daemon in Rust.**

`detent` replaces bloated per-OS mouse utilities with one fast, open-source daemon driven by a single filesystem `config.toml` — zero settings GUI, just a tiny tray/menu-bar status icon confirming it is active. Setup, hardware discovery, curve tuning, and per-app overrides are done conversationally through your coding agent (Claude Code, Codex, Antigravity, Cursor, etc.).

## Why detent?

1. **Agent-native by design.** Instead of clicking through 8 tabs of cryptic sliders and binary plists, install `detent`'s built-in skill (`detent skill install`) and tell your agent what feels off (*"make Cmd+Scroll zoom 30% faster in Ponzu without changing vertical scroll, and let my thumb wheel swipe-to-reply in Messages"*). `detent` gives agents structured JSON commands (`doctor`, `devices`, `schema`, `explain`, `monitor`, `config set`, `rollback`) with automatic config snapshots so no tweak can ever break your mouse.
2. **Decoupled physics.** Vertical wheel, horizontal thumb wheel, `Cmd/Ctrl+Scroll` pinch zoom, middle-click inertial pan, and optional pointer acceleration each run on independent integrators. Tuning zoom never corrupts vertical scrolling.
3. **Per-app thumb wheel modes.** Keep continuous optical horizontal panning globally (Ponzu, Figma, browsers) while automatically emitting native phased trackpad two-finger swipes in Apple Messages and Mail.
4. **First-class Logitech HID++ 2.0 + universal mouse support.** Speaks HID++ 2.0 (`0x2111` SmartShift/Free-Spin, `0x2121` 8× Hi-Res Wheel, `0x2150` Diverted Thumb Wheel, `0x1004` Battery) directly to mice like the MX Master 4 over direct Bluetooth on macOS and the MX Master 3S over Logi Bolt/Unifying — explicitly skipping paired keyboards on the same receiver, and automatically re-arming volatile hardware settings on wake. Standard USB/Bluetooth mice also get the full smooth-scroll, zoom, middle-pan, and pointer engine.
5. **Cross-platform feel from one file.** Sync `~/.config/detent/config.toml` via git dotfiles across macOS, Linux, and Windows using `zoom.modifier = "primary"` and multi-OS app matchers.

## Quick Start

```bash
# Build & install locally
cargo install --path crates/detent-cli

# Install the bundled Agent Skill (Claude Code, Antigravity, Codex, etc.)
detent skill install

# Generate a starter config (or let your agent probe & generate one for you)
detent init --preset mx-master-3s-canvas

# Check permissions, connected mice, and conflicting mouse utilities
detent doctor --json
detent devices --json

# Run the daemon (shows a tiny tray/menu-bar status icon; pass --no-tray for pure headless)
detent run
```

### macOS App Bundle & Auto-Start (Recommended)

macOS tracks input permissions using the app’s signing identity. For stable permissions across rebuilds, run `./scripts/setup-signing-macos.sh` once: it creates a self-signed certificate in a keychain of its own, and `bundle-macos.sh` uses it from then on. To use a signing identity you already have, set `DETENT_SIGN_IDENTITY` instead. Without either, the ad-hoc build needs fresh approval after every rebuild.

```bash
./scripts/bundle-macos.sh
./scripts/install-launchagent.sh
```

### MX Master 4 over Bluetooth on macOS

Pair the mouse in macOS Bluetooth settings. With the daemon installed, select it without changing the rest of your profile:

```bash
detent config set device.match_product "MX Master 4"
detent status --json
```

In **System Settings → Privacy & Security**, check both permissions for the installed `~/Applications/Detent.app`:

- On macOS 27.3, open **System & App Protection Override**. Select Detent under **Recently Requested** or use **Choose App…**. The global event tap requires **Control Your Entire Mac and All Apps**. Review the warning carefully. This permission gives the app broad control of your Mac and access to your data. Earlier systems may label this **Device Control and Data Access** or **Accessibility**.
- Open **Input Monitoring** for the mouse’s HID++ reports. Restart Detent if prompted.

After a few seconds, look for an awake `active_device` named `MX Master 4` with `device_index` 255 (direct HID++). A terminal running `detent devices` may have different permissions from the launch agent. Check the daemon with `status` before troubleshooting its permissions.

The mouse shares one Bluetooth interface between normal mouse input and HID++ long reports. Detent uses that interface for wheel mode, high-resolution scrolling, thumb wheel, the dedicated gesture button and battery discovery. It reopens the device after a Bluetooth reconnect. The separate Haptic Sense Panel retains its native behavior by default. Run `detent config set device.divert_haptic_panel true` to use it with Detent. The panel is the large thumb pad, one button wherever you press it; the gesture button is the small key above it. Both open Mission Control until you change `haptic_panel.click_action` or `gesture_button.click_action`: `detent config set gesture_button.click_action app_expose` puts App Exposé on the small key. Holding and dragging works the same on both. Each control can be enabled independently.

### Linux (Arch / Omarchy / Hyprland / Wayland / X11)

Install the udev rules (`/dev/uinput`, Logitech `/dev/hidraw*`, `/dev/input/event*` with `TAG+="uaccess"`) and systemd user service:

```bash
./scripts/install-linux.sh
```

## Agent-Native CLI

| Command | Purpose |
| --- | --- |
| `detent doctor --json` | Check OS permissions (this terminal's, plus `daemon.input` for the running daemon), receiver visibility, config health, and conflicting apps |
| `detent devices --json` | Probe Logitech HID++ 2.0 slots (product name, features, battery) & connected mice |
| `detent schema` | Emit the full JSON Schema for `config.toml` directly from Rust types |
| `detent config path \| show \| set <k> <v>` | Inspect or safely mutate `~/.config/detent/config.toml` with automatic snapshots |
| `detent validate [path]` | Validate a TOML config before applying |
| `detent explain --app <id> --json` | Show resolved vertical, thumb, zoom, and pan settings for any app |
| `detent monitor --json --seconds 5` | Stream live decoded input → output events from the running daemon |
| `detent reload \| pause \| resume` | Control the running daemon over local IPC |
| `detent clutch <free\|ratchet\|smartshift>` | Switch MagSpeed wheel clutch mode live |
| `detent rollback` | Instantly revert to the previous config snapshot |
| `detent skill print \| install` | Print or install the bundled `skills/detent/SKILL.md` |

## Cross-Platform Status

| Platform | HID++ 2.0 | Input Hook & Smooth Injection | Active App Resolver | Minimal Tray Icon | Status |
| --- | --- | --- | --- | --- | --- |
| **macOS** | `IOHIDManager` (`0xFF00/0x01`) | `CGEventTap` + 120Hz `CVDisplayLink` + `NSEventTypeMagnify` / `FluidTouchGesture` | `NSWorkspace` PID map + wake observer | Native `NSStatusItem` | **Full v1** |
| **Linux** | `/dev/hidraw*` (`0xFF00`/`0xFF43` + `poll`) | `evdev` (`EVIOCGRAB` mice only) + `/dev/uinput` 120Hz `REL_WHEEL_HI_RES` | Hyprland IPC `.socket.sock` + workspace gestures | Headless (`systemd --user`) | **Full v1** |
| **Windows** | Win32 HID (`SetupAPI` / `HidD`) | `WH_MOUSE_LL` + `RAWINPUT` + `SendInput` | `GetForegroundWindow` + exe name | `Shell_NotifyIconW` | **Core + backend scaffold** |

## Config Location

- **macOS & Linux**: `$DETENT_CONFIG` → `$XDG_CONFIG_HOME/detent/config.toml` → `~/.config/detent/config.toml`
- **Windows**: `$DETENT_CONFIG` → `%APPDATA%\detent\config.toml`

Every mutation writes a timestamped backup under `history/` and maintains `last-good.toml` so invalid edits never interrupt your mouse.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
