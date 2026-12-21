#!/usr/bin/env bash
# Boot the live recovery ISO in QEMU/KVM inside Docker and capture serial logs
# to verify the kernel and userspace reach a login prompt.
# Usage: scripts/test-live-iso-qemu.sh [path/to/ironvault-recovery.iso]
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

ISO="${1:-$ROOT/dist/live/ironvault-recovery.iso}"
if [[ ! -f "$ISO" ]]; then
    echo "ISO not found: $ISO (run scripts/build-live-iso.sh first)" >&2
    exit 1
fi
ISO="$(readlink -f "$ISO")"

echo "== building QEMU test image =="
docker build -f Dockerfile.live --target qemu-tester -t ironvault-qemu-test .

LOG_DIR="$ROOT/dist/live"
mkdir -p "$LOG_DIR"
SERIAL_LOG="$LOG_DIR/qemu-serial.log"
rm -f "$SERIAL_LOG"

echo "== booting ISO in QEMU/KVM (smoke test, ~65s) =="
# The Debian live ISO's syslinux menu waits for input (timeout 0), so send
# Enter through the QEMU monitor after the boot menu appears, then quit.
set +e
docker run --rm \
    --device /dev/kvm \
    -v "$ISO:/iso.iso:ro" \
    -v "$LOG_DIR:/logs" \
    ironvault-qemu-test \
    bash -c '(sleep 6; echo "sendkey ret"; sleep 55; echo "quit") | qemu-system-x86_64 \
        -enable-kvm -cpu host -m 1024 -smp 2 \
        -cdrom /iso.iso -boot d \
        -display none -serial file:/logs/qemu-serial.log \
        -monitor stdio -no-reboot' \
    >/dev/null
QEMU_STATUS=$?
set -e
echo "qemu container exited with status $QEMU_STATUS"

if [[ ! -s "$SERIAL_LOG" ]]; then
    echo "FAIL: no serial output captured" >&2
    exit 1
fi
echo "== serial log =="
tail -n 20 "$SERIAL_LOG"

if grep -q "Debian GNU/Linux" "$SERIAL_LOG" && \
   grep -qi "login:" "$SERIAL_LOG"; then
    echo "PASS: live environment booted to userspace login prompt on serial console"
    exit 0
else
    echo "FAIL: expected live boot banner and login prompt not found in serial log" >&2
    exit 1
fi
