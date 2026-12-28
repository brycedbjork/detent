---
name: detent
description: Configure, tune, diagnose, and operate the detent cross-platform mouse feel daemon (Logitech HID++ 2.0, smooth scrolling, decoupled Cmd/Ctrl+Scroll zoom, per-app thumb wheel swipe-to-reply, middle-click inertial pan, and pointer curves). Use whenever a user wants to set up their mouse, tweak scroll/zoom/thumb feel, add a per-app rule, or troubleshoot detent.
---

# detent — Agent-Native Mouse Configuration Skill

`detent` has no settings GUI by design: you (the user's coding agent) are the interface. Every knob lives in a single schema-validated TOML file on the filesystem (`~/.config/detent/config.toml` on macOS/Linux, `%APPDATA%\detent\config.toml` on Windows), and `detent` exposes JSON-first CLI commands so you can probe hardware, diagnose permissions, tune curves safely, and roll back instantaneously.

## Golden Workflow

1. **Diagnose first** — never guess what hardware or permissions exist:
   ```bash
   detent doctor --json
   detent devices --json
   ```
   Check for:
   - Missing OS permissions (macOS 27.3 **Privacy & Security → System & App Protection Override** for the global event tap, plus **Input Monitoring** for HID++. Earlier versions may call the first setting **Device Control and Data Access** or **Accessibility**. Explain the broad control and data access before the user approves Detent; Linux `/dev/uinput`, `/dev/hidraw*`, and `/dev/input/event*` via `scripts/install-linux.sh`).
   - Conflicting mouse utilities running simultaneously (BetterMouse, Logi Options+, LinearMouse, Mos, Solaar, MessagesThumbSwipe) — warn the user before starting `detent run` so two event taps don't fight each other.
   - On macOS, a Bluetooth MX Master 4 exposes HID++ on its mouse interface. Set `detent config set device.match_product "MX Master 4"` when targeting it. Confirm `detent status --json` shows an awake active device at index 255. Terminal permissions can differ from the launch agent’s permissions.
   - Co-resident Bolt receiver devices (e.g., an MX Mechanical keyboard on the same receiver) — verify `device.match_product` targets only the mouse.

2. **Inspect current state & schema**:
   ```bash
   detent config path
   detent config show
   detent schema
   ```
   Use `detent schema` whenever you are unsure of an exact field name, enum value, or range.

3. **Make safe, reversible edits**:
   - Prefer `detent config set <dotted.key> <value>` for single-knob tweaks, or edit `config.toml` and run `detent validate && detent reload`.
   - Every write through `detent` automatically validates against the schema and snapshots the previous config into `~/.config/detent/history/`.
   - If a tweak feels wrong to the user, immediately run `detent rollback`.

4. **Verify live feel with telemetry**:
   - Check resolved per-app rules with `detent explain --app "Ponzu" --json` or `detent explain --app "com.apple.MobileSMS" --json`.
   - Ask the user to roll the wheel or thumb wheel for a few seconds while capturing decoded input→output events:
     ```bash
     detent monitor --json --seconds 5
     ```

## Common Tuning Recipes

### "Cmd+Scroll / Ctrl+Scroll zoom is too slow (or isn't zooming in Electron/web apps)"
Unlike BetterMouse, `detent` decouples `[zoom]` from `[vertical]` and supports `zoom.method = "auto" | "ctrl_wheel" | "pinch"`. In `"auto"` mode, Electron/Chromium/web canvases (Ponzu, Figma, browsers) receive smooth continuous `Ctrl+Scroll` with zero deadzone, while native Apple apps (Preview, Photos, Maps, Safari) receive native `Magnify` pinch. Adjust `zoom.gain` without touching `[vertical]`:
```bash
detent config set zoom.gain 0.75
detent config set zoom.method ctrl_wheel
```
For app-specific zoom speed (e.g. on infinite canvases like Ponzu or Figma), set `zoom_gain` and/or `zoom_method` under that `[[apps]]` entry.

### MX Master 4 thumb rest and dedicated gesture button
Use `detent config set device.divert_haptic_panel true` to handle the pressure-sensitive thumb pad (0x01A0), which is one button wherever it is pressed. Its click is `haptic_panel.click_action`. The small key above it, in front of Back/Forward (0x00C3), uses `device.divert_gesture_button` and `gesture_button.click_action`. Both default to `mission_control` and share the `[gesture_button]` drag settings, and `gesture_button.enabled = false` turns both off. Confirm both with `detent monitor --json` and the daemon’s CID readback log. If Input Monitoring stayed tied to an older ad-hoc signature, remove the old row with minus and add the current app with plus.

### "Flat thumb gesture button (MX Master 3S CID 0x00C3)"
Configure `[gesture_button]` for click (`mission_control`, `app_expose`, `show_desktop`, `none`) and hold+drag (`sensitivity`, `natural`, `drag_threshold_px`, `freeze_cursor`). On macOS it drives Mission Control, App Exposé, and Space switching; on Linux Hyprland it dispatches workspace switching and scratchpad toggles via Hyprland IPC.
```bash
detent config set gesture_button.natural false
detent config set gesture_button.sensitivity 1.2
```

### "Thumb wheel should pan smoothly on canvases, but swipe-to-reply in Messages / Mail"
Set global `[thumb] mode = "smooth_pan"` and add a per-app override:
```toml
[[apps]]
name = "Apple Messages"
match = ["com.apple.MobileSMS"]
thumb_mode = "trackpad_swipe"
thumb_speed = 1.0
swipe_idle_ms = 140
```
If swipe direction feels inverted in Messages, negate `thumb_speed` (e.g. `-1.0`) or toggle `thumb.invert`.

### "Scrolling feels too floaty / overshoots"
Lower `vertical.glide_ms` (e.g. `190` → `130`) and/or increase `vertical.brake` (e.g. `1.0` → `1.4`). `detent` has zero post-LPF lag by default.

### "Switch between Free-Spin and Ratchet"
```bash
detent clutch free
detent clutch ratchet
detent clutch smartshift
```

### "Same feel across macOS, Linux, and Windows"
Keep `~/.config/detent/config.toml` in a dotfiles git repo and symlink it on each machine. Use `zoom.modifier = "primary"` (maps to `Cmd` on macOS and `Ctrl` on Linux/Windows) and list all OS app identifiers in each `[[apps]].match` array (e.g., `["com.figma.Desktop", "figma-linux", "Figma.exe"]`).

## Safety Rules

- Always run `detent validate` before reloading an edited config file.
- Never silently kill BetterMouse or another mouse tool without telling the user first; explain the conflict from `detent doctor --json` and ask to cut over cleanly.
- After any tuning change, summarize only the changed knobs in plain terms and ask the user to test for 5 seconds.
