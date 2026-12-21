#!/usr/bin/env bash
# Build the FreeBSD server/agent distribution using cross (Docker) and package
# dist/freebsd/ironvault-freebsd-amd64.tar.gz + .sha256.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

TARGET=x86_64-unknown-freebsd
CROSS_IMAGE="${CROSS_IMAGE:-ghcr.io/cross-rs/x86_64-unknown-freebsd:main}"

if ! command -v cross >/dev/null 2>&1; then
    echo "cross is required (cargo install cross)" >&2
    exit 1
fi

if ! docker image inspect "$CROSS_IMAGE" >/dev/null 2>&1; then
    echo "== pulling $CROSS_IMAGE =="
    docker pull "$CROSS_IMAGE"
fi
# cross 0.2.5 resolves the image tag matching its version; alias main if needed.
CROSS_TAG="${CROSS_TAG:-0.2.5}"
if ! docker image inspect "ghcr.io/cross-rs/x86_64-unknown-freebsd:${CROSS_TAG}" >/dev/null 2>&1; then
    docker tag "$CROSS_IMAGE" "ghcr.io/cross-rs/x86_64-unknown-freebsd:${CROSS_TAG}"
fi

echo "== cross-building IronVault server + agent for $TARGET =="
CROSS_CONTAINER_ENGINE=docker cross build --locked --release --target "$TARGET" \
    -p ironvault-server -p ironvault-agent

OUT_ROOT="$ROOT/dist/freebsd"
STAGE="$OUT_ROOT/ironvault-freebsd-amd64"
rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/etc/rc.d" "$STAGE/etc/ironvault" "$STAGE/install"
cp "$ROOT/target/$TARGET/release/ironvault-server" "$STAGE/bin/"
cp "$ROOT/target/$TARGET/release/ironvault-agent" "$STAGE/bin/"
cp "$ROOT/apps/freebsd-server/rc.d/ironvault" "$STAGE/etc/rc.d/"
cp "$ROOT/apps/freebsd-server/config/server.toml.example" "$STAGE/etc/ironvault/"
cp "$ROOT/apps/freebsd-server/config/agent.toml.example" "$STAGE/etc/ironvault/"
cp "$ROOT/apps/freebsd-server/install/install.sh" "$STAGE/install/"
cp "$ROOT/apps/freebsd-server/README.md" "$STAGE/README.md"
chmod 0555 "$STAGE/bin/"* "$STAGE/etc/rc.d/ironvault" "$STAGE/install/install.sh"
chmod 0644 "$STAGE/etc/ironvault/"*.example "$STAGE/README.md"

TARBALL="$OUT_ROOT/ironvault-freebsd-amd64.tar.gz"
tar -C "$OUT_ROOT" -czf "$TARBALL" ironvault-freebsd-amd64
(cd "$OUT_ROOT" && sha256sum "$(basename "$TARBALL")" > "$(basename "$TARBALL").sha256")
ls -lh "$TARBALL" "$TARBALL.sha256"
file "$STAGE/bin/ironvault-server" "$STAGE/bin/ironvault-agent"
