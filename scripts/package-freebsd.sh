#!/bin/sh
# Build a FreeBSD .pkg package on a FreeBSD host (requires pkg).
# Usage (on FreeBSD): sh scripts/package-freebsd.sh
# Output: dist/freebsd/ironvault-<version>.pkg
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if ! command -v pkg >/dev/null 2>&1; then
    echo "pkg is required; run this script on FreeBSD" >&2
    exit 1
fi

VERSION="${VERSION:-$(awk '/^\[workspace.package\]/{f=1} f && /^version *=/{gsub(/[",]/,"",$3); print $3; exit}' Cargo.toml)}"
VERSION="${VERSION:-0.1.0}"

BIN_DIR="${IRONVAULT_BIN_DIR:-}"
if [ -z "${BIN_DIR}" ]; then
    for candidate in \
        "${ROOT}/dist/freebsd/ironvault-freebsd-amd64/bin" \
        "${ROOT}/target/x86_64-unknown-freebsd/release" \
        "${ROOT}/target/release"; do
        if [ -x "${candidate}/ironvault-server" ] && [ -x "${candidate}/ironvault-agent" ]; then
            BIN_DIR="${candidate}"
            break
        fi
    done
fi
if [ -z "${BIN_DIR}" ] || [ ! -x "${BIN_DIR}/ironvault-server" ] || [ ! -x "${BIN_DIR}/ironvault-agent" ]; then
    echo "cannot find FreeBSD release binaries (set IRONVAULT_BIN_DIR)" >&2
    exit 1
fi

OUT_DIR="${IRONVAULT_DIST_DIR:-${ROOT}/dist/freebsd}"
WORK="$(mktemp -d)"
STAGE="${WORK}/stage"
trap 'rm -rf "${WORK}"' EXIT

install -d "${STAGE}/usr/local/sbin" "${STAGE}/usr/local/etc/rc.d" \
    "${STAGE}/usr/local/libexec/ironvault" \
    "${STAGE}/usr/local/share/examples/ironvault" \
    "${STAGE}/usr/local/share/doc/ironvault"
install -m 0555 "${BIN_DIR}/ironvault-server" "${STAGE}/usr/local/sbin/ironvault-server"
install -m 0555 "${BIN_DIR}/ironvault-agent" "${STAGE}/usr/local/sbin/ironvault-agent"
install -m 0555 "${ROOT}/apps/freebsd-server/rc.d/ironvault" "${STAGE}/usr/local/etc/rc.d/ironvault"
install -m 0555 "${ROOT}/apps/freebsd-server/install/install.sh" "${STAGE}/usr/local/libexec/ironvault/install.sh"
install -m 0555 "${ROOT}/packaging/freebsd/ironvault-setup" "${STAGE}/usr/local/sbin/ironvault-setup"
install -m 0644 "${ROOT}/apps/freebsd-server/config/server.toml.example" \
    "${STAGE}/usr/local/share/examples/ironvault/server.toml.example"
install -m 0644 "${ROOT}/apps/freebsd-server/config/agent.toml.example" \
    "${STAGE}/usr/local/share/examples/ironvault/agent.toml.example"
install -m 0644 "${ROOT}/README.md" "${STAGE}/usr/local/share/doc/ironvault/README.md"

(
    cd "${STAGE}"
    find usr -type f | sort | sed 's|^|/|'
) > "${WORK}/plist"

cat > "${WORK}/+MANIFEST" <<EOM
name: ironvault
origin: sysutils/ironvault
version: "${VERSION}"
comment: "IronVault backup server and agent"
maintainer: "ironvault@example.invalid"
www: "https://example.invalid/ironvault"
categories: [sysutils]
prefix: /usr/local
desc: <<EOD
Open-source backup and recovery system with content-addressed snapshots,
an HTTPS backup server, CLI agent, optional embedded web configuration UI,
and pre/post hooks. Run "ironvault-setup" after installation to generate
TLS/config/credentials and enable the rc.d service.
EOD
EOM

mkdir -p "${OUT_DIR}"
rm -f "${OUT_DIR}/ironvault-${VERSION}.pkg" "${OUT_DIR}/ironvault-${VERSION}.pkg.sha256"
(
    cd "${OUT_DIR}"
    pkg create -M "${WORK}/+MANIFEST" -p "${WORK}/plist" -r "${STAGE}"
)
(
    cd "${OUT_DIR}"
    sha256sum "ironvault-${VERSION}.pkg" | tee "ironvault-${VERSION}.pkg.sha256"
)
ls -lh "${OUT_DIR}/ironvault-${VERSION}.pkg"
