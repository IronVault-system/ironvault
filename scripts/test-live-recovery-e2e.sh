#!/usr/bin/env bash
# End-to-end interactive test of the bootable IronVault Live Recovery ISO.
#
# Boots the live ISO in QEMU/KVM with:
#   - a host test HTTPS backup server reachable from the guest at 10.0.2.2
#   - a read-only recovery config ISO (CA cert, read token, recovery.toml)
#   - an attached blank raw target disk (/dev/vda in the guest)
# logs in on the serial console, then runs ironvault-recovery from inside the
# booted live environment to validate config, talk to the server, browse
# snapshots, restore a file into a tmpfs mount, and restore a whole-disk image
# to /dev/vda using the --plan/--confirm workflow. Finally it verifies that the
# host-side target image byte-for-byte matches the original source image.
#
# Usage: scripts/test-live-recovery-e2e.sh [path/to/ironvault-recovery.iso]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

ISO="${1:-$ROOT/dist/live/ironvault-recovery.iso}"
if [[ ! -f "$ISO" ]]; then
    echo "ISO not found: $ISO (run scripts/build-live-iso.sh first)" >&2
    exit 1
fi
ISO="$(readlink -f "$ISO")"

PORT="${IRONVAULT_E2E_PORT:-18444}"
DIR="$ROOT/dist/live/e2e"
rm -rf "$DIR"
mkdir -p "$DIR"

SERVER_PID=""
QEMU_CONTAINER="ironvault-live-e2e"
cleanup() {
    docker rm -f "$QEMU_CONTAINER" >/dev/null 2>&1 || true
    if [[ -n "$SERVER_PID" ]]; then
        kill "$SERVER_PID" >/dev/null 2>&1 || true
        wait "$SERVER_PID" >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT

echo "== building server and agent binaries =="
cargo build --locked -p ironvault-server -p ironvault-agent >/dev/null
SERVER="$ROOT/target/debug/ironvault-server"
AGENT="$ROOT/target/debug/ironvault-agent"

echo "== preparing test server, snapshot data, and recovery config =="
mkdir -p "$DIR/server/tls" "$DIR/workdata" "$DIR/configiso"
WORKDATA="$DIR/workdata"
printf 'IronVault Live Recovery restored this file from a snapshot.\n' > "$WORKDATA/hello.txt"
printf 'second recovered file\n' > "$WORKDATA/notes.txt"

"$SERVER" gen-dev-certs --dir "$DIR/server/tls" \
    --host 10.0.2.2 --host 127.0.0.1 --host localhost >/dev/null

BACKUP_TOKEN="live-e2e-backup-token"
READ_TOKEN="live-e2e-read-token"
BACKUP_HASH="$(printf '%s' "$BACKUP_TOKEN" | "$SERVER" hash-token)"
READ_HASH="$(printf '%s' "$READ_TOKEN" | "$SERVER" hash-token)"

cat > "$DIR/server/server.toml" <<EOF
config_version = 1

[server]
listen = "0.0.0.0:$PORT"
cert_file = "$DIR/server/tls/server-cert.pem"
key_file = "$DIR/server/tls/server-key.pem"
repository = "$DIR/repo"

[retention]
daily_days = 30
monthly_months = 12
yearly_years = 0

[[agents]]
id = "laptop"
token_sha256 = "$BACKUP_HASH"
scopes = ["backup", "read"]

[[agents]]
id = "restore-only"
agent_id = "laptop"
token_sha256 = "$READ_HASH"
scopes = ["read"]
EOF

cat > "$DIR/agent.toml" <<EOF
config_version = 1

[agent]
id = "laptop"
server_url = "https://127.0.0.1:$PORT"
ca_cert = "$DIR/server/tls/ca.pem"
token = "$BACKUP_TOKEN"
state_dir = "$DIR/agent-state"

[[jobs]]
name = "docs"
paths = ["$WORKDATA"]
exclude = []
EOF

# Deterministic 4 MiB raw disk image with recognizable content.
python3 - "$DIR/source.img" <<'PY'
import sys
path = sys.argv[1]
size = 4 * 1024 * 1024
chunk = (b"IRONVAULT-LIVE-DISK-RESTORE-DEMO\n" * 64)[:1024]
with open(path, "wb") as fh:
    written = 0
    n = 0
    while written < size:
        block = chunk + n.to_bytes(8, "little")
        block = block[: min(1024, size - written)]
        fh.write(block)
        written += len(block)
        n += 1
PY
truncate -s 4M "$DIR/target.img"

echo "== starting test server on 0.0.0.0:$PORT =="
"$SERVER" run --config "$DIR/server/server.toml" > "$DIR/server.log" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 100); do
    if curl -fsS --cacert "$DIR/server/tls/ca.pem" \
        "https://127.0.0.1:$PORT/api/v1/health" >/dev/null 2>&1; then
        break
    fi
    sleep 0.2
done

echo "== creating backup snapshots (file tree + disk image) =="
"$AGENT" --config "$DIR/agent.toml" backup --job docs > "$DIR/backup-docs1.log" 2>&1
printf 'IronVault Live Recovery restored this file from snapshot version 2.\n' > "$WORKDATA/hello.txt"
"$AGENT" --config "$DIR/agent.toml" backup --job docs > "$DIR/backup-docs2.log" 2>&1
"$AGENT" --config "$DIR/agent.toml" backup-disk --job disks --device "$DIR/source.img" > "$DIR/backup-disk.log" 2>&1
"$AGENT" --config "$DIR/agent.toml" history --json > "$DIR/history.json"

read -r FILE_SNAPSHOT DISK_SNAPSHOT < <(python3 - "$DIR/history.json" <<'PY'
import json, sys
items = json.load(open(sys.argv[1]))
def latest(job):
    matching = [s for s in items if s["job"] == job]
    matching.sort(key=lambda s: (s["created_at"], s["snapshot_id"]), reverse=True)
    if not matching:
        raise SystemExit(f"no snapshot for job {job}")
    return matching[0]["snapshot_id"]
print(latest("docs"), latest("disks"))
PY
)
FILE_DIR="${WORKDATA#/}"
FILE_SHA="$(sha256sum "$WORKDATA/hello.txt" | awk '{print $1}')"
DISK_SHA="$(sha256sum "$DIR/source.img" | awk '{print $1}')"
echo "   file snapshot: $FILE_SNAPSHOT (path $FILE_DIR)"
echo "   disk snapshot: $DISK_SNAPSHOT (entry disks/source.img)"

cp "$DIR/server/tls/ca.pem" "$DIR/configiso/ca.pem"
printf '%s\n' "$READ_TOKEN" > "$DIR/configiso/recovery.token"
cat > "$DIR/configiso/recovery.toml" <<EOF
config_version = 1

[recovery]
server_url = "https://10.0.2.2:$PORT"
ca_cert = "/mnt/config/ca.pem"
token_file = "/mnt/config/recovery.token"
EOF

echo "== building recovery config ISO =="
if docker image inspect ironvault-live-builder >/dev/null 2>&1; then
    docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp \
        -v "$DIR:/work" ironvault-live-builder \
        xorriso -as mkisofs -quiet -o /work/config.iso -J -R /work/configiso
else
    echo "ironvault-live-builder image not found; run scripts/build-live-iso.sh first" >&2
    exit 1
fi

if ! docker image inspect ironvault-qemu-test >/dev/null 2>&1; then
    echo "== building QEMU test image =="
    docker build -f Dockerfile.live --target qemu-tester -t ironvault-qemu-test .
fi

echo "== booting live ISO in QEMU/KVM and driving serial console =="
rm -f "$DIR/serial.sock" "$DIR/monitor.sock" "$DIR/serial.log" "$DIR/serial-driver.log" \
    "$DIR/live-boot.ppm" "$DIR/live-boot.png" "$DIR/live-gui.ppm" "$DIR/live-gui.png" \
    "$DIR/live-diff.ppm" "$DIR/live-diff.png" \
    "$DIR/live-login.ppm" "$DIR/live-login.png" "$DIR/live-console.ppm" "$DIR/live-console.png"
KVM_GID="$(stat -c %g /dev/kvm)"
docker rm -f "$QEMU_CONTAINER" >/dev/null 2>&1 || true
docker run --rm --name "$QEMU_CONTAINER" \
    --network host \
    --device /dev/kvm \
    --user "$(id -u):$(id -g)" --group-add "$KVM_GID" \
    -v "$ISO:/iso.iso:ro" \
    -v "$DIR:/logs" \
    ironvault-qemu-test \
    qemu-system-x86_64 \
        -enable-kvm -cpu host -m 1024 -smp 2 \
        -cdrom /iso.iso -boot d \
        -drive file=/logs/target.img,format=raw,if=virtio \
        -drive file=/logs/config.iso,format=raw,if=ide,media=cdrom,readonly=on,index=3 \
        -display none -vga std \
        -chardev socket,id=ser0,path=/logs/serial.sock,server=on,wait=off,logfile=/logs/serial.log,logappend=on \
        -serial chardev:ser0 \
        -monitor unix:/logs/monitor.sock,server=on,wait=off \
        -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
        -no-reboot > "$DIR/qemu.log" 2>&1 &
QEMU_PID=$!

set +e
python3 "$ROOT/scripts/live-qemu-driver.py" \
    --workdir "$DIR" \
    --file-snapshot "$FILE_SNAPSHOT" \
    --file-dir "$FILE_DIR" \
    --file-sha "$FILE_SHA" \
    --disk-snapshot "$DISK_SNAPSHOT" \
    --disk-entry "disks/source.img" \
    --disk-sha "$DISK_SHA"
DRIVER_RC=$?
# QEMU normally exits after the guest powers off (or the monitor quit
# command). If it is still alive shortly afterwards, stop the container so
# the script never hangs.
for _ in $(seq 1 50); do
    kill -0 "$QEMU_PID" >/dev/null 2>&1 || break
    sleep 0.2
done
if kill -0 "$QEMU_PID" >/dev/null 2>&1; then
    docker rm -f "$QEMU_CONTAINER" >/dev/null 2>&1 || true
fi
wait "$QEMU_PID" >/dev/null 2>&1
QEMU_RC=$?
set -e

if command -v convert >/dev/null 2>&1; then
    for name in live-boot live-gui live-diff; do
        if [[ -s "$DIR/$name.ppm" ]]; then
            convert "$DIR/$name.ppm" "$DIR/$name.png" || true
        fi
    done
fi

echo "== verifying host-side restored target image =="
TARGET_SHA="$(sha256sum "$DIR/target.img" | awk '{print $1}')"
echo "   source SHA-256: $DISK_SHA"
echo "   target SHA-256: $TARGET_SHA"
TARGET_OK=0
if [[ "$TARGET_SHA" == "$DISK_SHA" ]]; then
    TARGET_OK=1
    echo "PASS: target disk image matches source byte-for-byte"
else
    echo "FAIL: target disk image differs from source" >&2
fi

echo "== artifacts =="
ls -lh "$DIR"/live-boot.* "$DIR"/live-gui.* "$DIR"/live-diff.* "$DIR"/serial*.log "$DIR/target.img" 2>/dev/null || true
TRANSCRIPT="$DIR/serial-driver.log"
if [[ ! -s "$TRANSCRIPT" ]]; then
    TRANSCRIPT="$DIR/serial.log"
fi
if [[ -s "$TRANSCRIPT" ]]; then
    echo "== interactive serial transcript tail =="
    tail -n 45 "$TRANSCRIPT"
fi

if [[ $DRIVER_RC -ne 0 || $TARGET_OK -ne 1 ]]; then
    echo "FAIL: interactive live recovery test failed (driver=$DRIVER_RC qemu=$QEMU_RC)" >&2
    exit 1
fi
echo "PASS: interactive IronVault Live Recovery test completed (driver=$DRIVER_RC qemu=$QEMU_RC)"
