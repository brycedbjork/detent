#!/usr/bin/env bash
set -euo pipefail

# Installs udev rules (/dev/uinput, Logitech /dev/hidraw*, and /dev/input/event*)
# using TAG+="uaccess" + GROUP="input" so the active desktop user gets immediate
# access without needing to log out, then enables the detent systemd user service.

BIN_PATH="${DETENT_BIN:-$HOME/.local/bin/detent}"
SERVICE_DIR="$HOME/.config/systemd/user"
SERVICE_PATH="$SERVICE_DIR/detent.service"
# Must be numbered < 73 so systemd's 73-seat-late.rules applies TAG+="uaccess" ACLs immediately
UDEV_RULE="/etc/udev/rules.d/70-detent.rules"

if [[ ! -x "$BIN_PATH" ]]; then
  echo "Error: detent binary not found at $BIN_PATH" >&2
  exit 1
fi

echo "==> Installing udev rule $UDEV_RULE (requires sudo)..."
sudo rm -f /etc/udev/rules.d/99-detent.rules
sudo tee "$UDEV_RULE" >/dev/null <<'RULE'
# detent: grant active desktop user + input group access to uinput, evdev, and Logitech HID++ hidraw
KERNEL=="uinput", SUBSYSTEM=="misc", OPTIONS+="static_node=uinput", MODE="0660", GROUP="input", TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="046d", MODE="0660", GROUP="input", TAG+="uaccess"
KERNEL=="event*", SUBSYSTEM=="input", MODE="0660", GROUP="input", TAG+="uaccess"
RULE

echo "==> Ensuring uinput kernel module loads on boot..."
sudo modprobe uinput
echo "uinput" | sudo tee /etc/modules-load.d/detent-uinput.conf >/dev/null

echo "==> Adding $USER to input group & reloading udev rules..."
sudo usermod -aG input "$USER"
sudo udevadm control --reload-rules
sudo udevadm trigger --action=change --subsystem-match=misc --sysname-match=uinput
sudo udevadm trigger --action=change --subsystem-match=hidraw
sudo udevadm trigger --action=change --subsystem-match=input
if command -v setfacl >/dev/null 2>&1; then
  sudo setfacl -m "u:${USER}:rw" /dev/uinput || true
fi

echo "==> Installing systemd user service $SERVICE_PATH..."
mkdir -p "$SERVICE_DIR"
cat > "$SERVICE_PATH" <<EOF
[Unit]
Description=detent cross-platform mouse feel daemon
After=graphical-session.target

[Service]
Type=simple
ExecStart=$BIN_PATH run --no-tray
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
EOF

systemctl --user daemon-reload
systemctl --user enable detent.service
systemctl --user restart detent.service
sleep 1
systemctl --user --no-pager status detent.service || true
"$BIN_PATH" doctor
