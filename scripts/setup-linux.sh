#!/usr/bin/env bash
# One-time Linux setup for the FT232R (FT232RL) and CH341 backends.
# Installs udev rules so non-root users in "plugdev" can open the USB devices.
# Safe to re-run.
set -euo pipefail

RULES=(
  "/etc/udev/rules.d/99-ft232r.rules:SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0403\", ATTR{idProduct}==\"6001\", GROUP=\"plugdev\", MODE=\"0660\""
  "/etc/udev/rules.d/99-ch341.rules:SUBSYSTEM==\"usb\", ATTR{idVendor}==\"1a86\", ATTR{idProduct}==\"5512\", GROUP=\"plugdev\", MODE=\"0660\""
)

if [ "$(id -u)" -eq 0 ]; then SUDO=""; else SUDO="sudo"; fi

echo "==> plugdev group"
if getent group plugdev >/dev/null; then
  if id -nG "${SUDO_USER:-$USER}" | tr ' ' '\n' | grep -qx plugdev; then
    echo "    ${SUDO_USER:-$USER} is in plugdev"
  else
    echo "    adding ${SUDO_USER:-$USER} to plugdev (log out and back in afterwards)"
    $SUDO usermod -aG plugdev "${SUDO_USER:-$USER}"
  fi
else
  echo "    group 'plugdev' does not exist; create it or edit GROUP= in the udev rules" >&2
  exit 1
fi

RELOAD=0
for entry in "${RULES[@]}"; do
  RULE_FILE="${entry%%:*}"
  RULE="${entry#*:}"
  echo "==> udev rule $RULE_FILE"
  if [ -f "$RULE_FILE" ] && grep -qxF "$RULE" "$RULE_FILE"; then
    echo "    already installed"
  else
    echo "$RULE" | $SUDO tee "$RULE_FILE" >/dev/null
    echo "    installed"
    RELOAD=1
  fi
done

if [ "$RELOAD" -eq 1 ]; then
  $SUDO udevadm control --reload-rules
  $SUDO udevadm trigger
fi

echo
echo "Done. Unplug and re-plug the adapter, then try:"
echo "  at89s5x-isp selftest"
