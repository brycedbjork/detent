#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_DIR="${DETENT_APP_DIR:-$HOME/Applications/Detent.app}"
SIGN_IDENTITY="${DETENT_SIGN_IDENTITY:-}"
SIGN_DIR="${DETENT_SIGNING_DIR:-$HOME/Library/Application Support/detent/signing}"
SIGN_KEYCHAIN="$SIGN_DIR/detent.keychain-db"
SIGN_ARGS=()
if [[ -z "$SIGN_IDENTITY" && -f "$SIGN_KEYCHAIN" ]]; then
  # Unlock before building, so a problem here never leaves the app half replaced.
  security unlock-keychain -p "$(cat "$SIGN_DIR/keychain-password")" "$SIGN_KEYCHAIN"
  SIGN_IDENTITY="$(security find-identity -p codesigning "$SIGN_KEYCHAIN" | awk '/Detent Local Signing/ {print $2; exit}')"
  if [[ -z "$SIGN_IDENTITY" ]]; then
    echo "Error: no Detent signing certificate in $SIGN_KEYCHAIN" >&2
    exit 1
  fi
  SIGN_ARGS=(--keychain "$SIGN_KEYCHAIN")
fi
SIGN_IDENTITY="${SIGN_IDENTITY:--}"

echo "==> Building release binary..."
cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml" -p detent-cli

echo "==> Assembling $APP_DIR..."
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "$ROOT_DIR/target/release/detent" "$APP_DIR/Contents/MacOS/detent"
if [[ -f "$ROOT_DIR/assets/AppIcon.icns" ]]; then
  cp "$ROOT_DIR/assets/AppIcon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
fi

cat > "$APP_DIR/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>detent</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>dev.detent.daemon</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Detent</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSPrincipalClass</key>
  <string>NSApplication</string>
</dict>
</plist>
PLIST

echo "==> Signing bundle (identity: $SIGN_IDENTITY)..."
codesign --force --deep --sign "$SIGN_IDENTITY" ${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"} "$APP_DIR"
touch "$APP_DIR"
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$APP_DIR" 2>/dev/null || true
echo "Built & signed: $APP_DIR"
if [[ "$SIGN_IDENTITY" == "-" ]]; then
  echo "Tip: Run scripts/setup-signing-macos.sh once so macOS keeps its approvals across rebuilds."
fi
