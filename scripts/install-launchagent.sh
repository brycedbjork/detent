#!/usr/bin/env bash
set -euo pipefail

APP_BIN="${DETENT_APP_DIR:-$HOME/Applications/Detent.app}/Contents/MacOS/detent"
PLIST_PATH="$HOME/Library/LaunchAgents/dev.detent.daemon.plist"
LOG_DIR="$HOME/Library/Logs/detent"

if [[ ! -x "$APP_BIN" ]]; then
  echo "Error: $APP_BIN not found. Run ./scripts/bundle-macos.sh first." >&2
  exit 1
fi

mkdir -p "$(dirname "$PLIST_PATH")" "$LOG_DIR"

cat > "$PLIST_PATH" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.detent.daemon</string>
  <key>ProgramArguments</key>
  <array>
    <string>$APP_BIN</string>
    <string>run</string>
    <string>--prompt-permissions</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>$LOG_DIR/stdout.log</string>
  <key>StandardErrorPath</key>
  <string>$LOG_DIR/stderr.log</string>
</dict>
</plist>
PLIST

UID_NUM="$(id -u)"
launchctl bootout "gui/$UID_NUM/dev.detent.daemon" 2>/dev/null || true
# Wait briefly for launchd to finish tearing down any previous instance
for _ in 1 2 3 4 5; do
  if ! launchctl print "gui/$UID_NUM/dev.detent.daemon" >/dev/null 2>&1; then
    break
  fi
  sleep 0.3
done
launchctl bootstrap "gui/$UID_NUM" "$PLIST_PATH"
echo "Loaded LaunchAgent: $PLIST_PATH"
