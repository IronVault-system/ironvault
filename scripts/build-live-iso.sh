#!/usr/bin/env bash
# Build the bootable IronVault Live Recovery ISO inside Docker.
# Requires Docker with privileged container support (live-build uses chroot).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

OUT_DIR="$ROOT/dist/live"
mkdir -p "$OUT_DIR"

echo "== building recovery binary + live-builder image =="
docker build -f Dockerfile.live --target iso-builder -t ironvault-live-builder .

echo "== running Debian live-build (this downloads packages and takes a while) =="
docker run --rm --privileged \
    -v "$OUT_DIR:/out" \
    ironvault-live-builder \
    bash -euo pipefail -c '
        lb build
        ls -lh /build/*.iso
        # Verify the recovery binary is runnable inside the built live rootfs.
        chroot /build/chroot /usr/local/bin/ironvault-recovery --help >/dev/null
        echo "recovery binary verified inside live chroot"
        cp /build/*.iso /out/ironvault-recovery.iso
    '
ls -lh "$OUT_DIR/ironvault-recovery.iso"
echo "ISO written to $OUT_DIR/ironvault-recovery.iso"
