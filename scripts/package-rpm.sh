#!/usr/bin/env bash
# Build a Fedora/RHEL-style .rpm package. Uses local rpmbuild, or a Fedora
# container (Docker) with rpm-build installed when rpmbuild is not on PATH.
# Usage: ./scripts/package-rpm.sh
# Output: dist/linux/ironvault-<version>-1*.x86_64.rpm
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

VERSION="${VERSION:-$(awk '/^\[workspace.package\]/{f=1} f && /^version *=/{gsub(/[",]/,"",$3); print $3; exit}' Cargo.toml)}"
VERSION="${VERSION:-0.1.0}"
BIN_DIR="${IRONVAULT_BIN_DIR:-${ROOT}/target/release}"
OUT_DIR="${IRONVAULT_DIST_DIR:-${ROOT}/dist/linux}"

if [ "${IRONVAULT_IN_RPM_CONTAINER:-0}" != "1" ]; then
    if [ ! -x "${BIN_DIR}/ironvault-server" ] || [ ! -x "${BIN_DIR}/ironvault-agent" ]; then
        if ! command -v cargo >/dev/null 2>&1; then
            echo "missing release binaries in ${BIN_DIR} and cargo is not available" >&2
            exit 1
        fi
        cargo build --release --locked -p ironvault-server -p ironvault-agent
    fi
    if ! command -v rpmbuild >/dev/null 2>&1; then
        if ! command -v docker >/dev/null 2>&1; then
            echo "rpmbuild is not installed and docker is unavailable" >&2
            exit 1
        fi
        mkdir -p "${OUT_DIR}"
        docker run --rm \
            -v "${ROOT}:/src:ro" \
            -v "${OUT_DIR}:/out" \
            -e IRONVAULT_IN_RPM_CONTAINER=1 \
            -e IRONVAULT_REPO=/src \
            -e IRONVAULT_BIN_DIR=/src/target/release \
            -e IRONVAULT_DIST_DIR=/out \
            -e VERSION="${VERSION}" \
            -e HOST_UID="$(id -u)" \
            -e HOST_GID="$(id -g)" \
            fedora:latest \
            sh -c 'dnf install -y -q --setopt=install_weak_deps=False rpm-build >/dev/null && rc=0 && sh /src/scripts/package-rpm.sh || rc=$?; chown -R "${HOST_UID}:${HOST_GID}" /out 2>/dev/null || true; exit "$rc"'
        exit 0
    fi
fi

for binary in ironvault-server ironvault-agent; do
    if [ ! -x "${BIN_DIR}/${binary}" ]; then
        echo "missing release binary: ${BIN_DIR}/${binary}" >&2
        exit 1
    fi
done

REPO_FOR_SPEC="${IRONVAULT_REPO:-${ROOT}}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "${WORK}/rpmbuild" "${OUT_DIR}"
sed -e "s|@VERSION@|${VERSION}|g" -e "s|@REPO@|${REPO_FOR_SPEC}|g" \
    "${ROOT}/packaging/rpm/ironvault.spec.in" > "${WORK}/ironvault.spec"
rpmbuild --define "_topdir ${WORK}/rpmbuild" --define "_rpmdir ${OUT_DIR}" \
    -bb "${WORK}/ironvault.spec"

RPM_FILE="$(find "${OUT_DIR}" -maxdepth 2 -type f -name 'ironvault-*.rpm' | head -1)"
if [ -z "${RPM_FILE}" ]; then
    echo "rpmbuild completed but no .rpm was found in ${OUT_DIR}" >&2
    exit 1
fi
if [ "$(dirname "${RPM_FILE}")" != "${OUT_DIR}" ]; then
    SUBDIR="$(dirname "${RPM_FILE}")"
    mv "${RPM_FILE}" "${OUT_DIR}/"
    RPM_FILE="${OUT_DIR}/$(basename "${RPM_FILE}")"
    rmdir "${SUBDIR}" 2>/dev/null || true
fi
RPM_BASENAME="$(basename "${RPM_FILE}")"
(
    cd "${OUT_DIR}"
    sha256sum "${RPM_BASENAME}" | tee "${RPM_BASENAME}.sha256"
)
ls -lh "${RPM_FILE}"
