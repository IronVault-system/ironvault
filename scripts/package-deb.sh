#!/usr/bin/env bash
# Build a Debian/Ubuntu .deb package containing the IronVault server, agent,
# systemd unit, examples, and the ironvault-setup helper.
# Usage: ./scripts/package-deb.sh
# Output: dist/linux/ironvault_<version>_<arch>.deb
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

VERSION="${VERSION:-$(awk '/^\[workspace.package\]/{f=1} f && /^version *=/{gsub(/[",]/,"",$3); print $3; exit}' Cargo.toml)}"
VERSION="${VERSION:-0.1.0}"
ARCH="${ARCH:-$(dpkg --print-architecture)}"
BIN_DIR="${IRONVAULT_BIN_DIR:-${ROOT}/target/release}"
OUT_DIR="${IRONVAULT_DIST_DIR:-${ROOT}/dist/linux}"

if [ ! -x "${BIN_DIR}/ironvault-server" ] || [ ! -x "${BIN_DIR}/ironvault-agent" ]; then
    if ! command -v cargo >/dev/null 2>&1; then
        echo "missing release binaries in ${BIN_DIR} and cargo is not available" >&2
        exit 1
    fi
    cargo build --release --locked -p ironvault-server -p ironvault-agent
fi
for binary in ironvault-server ironvault-agent; do
    if [ ! -x "${BIN_DIR}/${binary}" ]; then
        echo "missing release binary: ${BIN_DIR}/${binary}" >&2
        exit 1
    fi
done

# Derive the minimum glibc version required by the binaries when binutils is
# available (otherwise fall back to an unversioned libc6 dependency).
LIBC_DEP="libc6"
MAX_GLIBC=""
if command -v objdump >/dev/null 2>&1; then
    for binary in ironvault-server ironvault-agent; do
        version="$(objdump -T "${BIN_DIR}/${binary}" 2>/dev/null | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sed 's/GLIBC_//' | sort -V | tail -1 || true)"
        if [ -n "${version}" ]; then
            highest="$(printf '%s\n%s\n' "${MAX_GLIBC}" "${version}" | sed '/^$/d' | sort -V | tail -1)"
            MAX_GLIBC="${highest}"
        fi
    done
fi
if [ -n "${MAX_GLIBC}" ]; then
    LIBC_DEP="libc6 (>= ${MAX_GLIBC})"
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

install -d "${STAGE}/DEBIAN" "${STAGE}/usr/sbin" "${STAGE}/usr/libexec/ironvault" \
    "${STAGE}/usr/lib/systemd/system" "${STAGE}/usr/share/doc/ironvault/examples"
install -m 0755 "${BIN_DIR}/ironvault-server" "${STAGE}/usr/sbin/ironvault-server"
install -m 0755 "${BIN_DIR}/ironvault-agent" "${STAGE}/usr/sbin/ironvault-agent"
install -m 0755 "${ROOT}/scripts/install-linux-server.sh" "${STAGE}/usr/libexec/ironvault/install-linux-server.sh"
install -m 0755 "${ROOT}/packaging/linux/ironvault-setup" "${STAGE}/usr/sbin/ironvault-setup"
install -m 0644 "${ROOT}/packaging/linux/ironvault.service" "${STAGE}/usr/lib/systemd/system/ironvault.service"
install -m 0644 "${ROOT}/examples/server.toml" "${STAGE}/usr/share/doc/ironvault/examples/server.toml"
install -m 0644 "${ROOT}/examples/agent.toml" "${STAGE}/usr/share/doc/ironvault/examples/agent.toml"
install -m 0644 "${ROOT}/README.md" "${STAGE}/usr/share/doc/ironvault/README.md"

cat > "${STAGE}/DEBIAN/control" <<EOF
Package: ironvault
Version: ${VERSION}
Section: admin
Priority: optional
Architecture: ${ARCH}
Maintainer: IronVault Maintainers <ironvault@example.invalid>
Depends: ${LIBC_DEP}, libgcc-s1, ca-certificates
Recommends: systemd
Description: IronVault backup server and agent
 Open-source backup and recovery system with content-addressed snapshots,
 an HTTPS backup server, CLI agent, optional web configuration UI, and
 hooks/filesystem snapshot integration. Run "sudo ironvault-setup" after
 installation to generate TLS/config/credentials and enable the service.
EOF

cat > "${STAGE}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
exit 0
EOF
cat > "${STAGE}/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
exit 0
EOF
chmod 0755 "${STAGE}/DEBIAN/postinst" "${STAGE}/DEBIAN/postrm"

(
    cd "${STAGE}"
    find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums
)

chmod 0755 "${STAGE}"
mkdir -p "${OUT_DIR}"
DEB_PATH="${OUT_DIR}/ironvault_${VERSION}_${ARCH}.deb"
dpkg-deb --root-owner-group --build "${STAGE}" "${DEB_PATH}"
(
    cd "${OUT_DIR}"
    sha256sum "$(basename "${DEB_PATH}")" | tee "$(basename "${DEB_PATH}").sha256"
)
ls -lh "${DEB_PATH}"
