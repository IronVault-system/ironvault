#!/bin/sh
# Easy IronVault Linux server installer.
#
# Builds release binaries if needed, installs server/agent binaries, creates
# an ironvault system user, configures TLS, server.toml (agent token + admin
# login for the web UI), local agent config, optional encryption, a systemd
# unit, and starts the service when systemd is active.
set -eu

ROOT="$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$PATH"

PREFIX="${IRONVAULT_PREFIX:-/usr/local}"
BIN_DIR="${PREFIX}/sbin"
ETC_DIR="${IRONVAULT_ETC_DIR:-/etc/ironvault}"
STATE_DIR="${IRONVAULT_STATE_DIR:-/var/lib/ironvault}"
AGENT_STATE_DIR="${IRONVAULT_AGENT_STATE_DIR:-/var/lib/ironvault-agent}"
SYSTEMD_UNIT_DIR="${IRONVAULT_SYSTEMD_UNIT_DIR:-/etc/systemd/system}"
UNIT_PATH="${SYSTEMD_UNIT_DIR}/ironvault.service"
SERVER_BIN="${BIN_DIR}/ironvault-server"
AGENT_BIN="${BIN_DIR}/ironvault-agent"
CONFIG_FILE="${ETC_DIR}/server.toml"
AGENT_CONFIG_FILE="${ETC_DIR}/agent.toml"
AGENT_TOKEN_FILE="${ETC_DIR}/agent.token"
ADMIN_PASSWORD_FILE="${ETC_DIR}/admin.password"
ENCRYPTION_KEY_FILE="${ETC_DIR}/server.key"
CA_FILE="${ETC_DIR}/ca.pem"
TLS_DIR="${ETC_DIR}/tls"

SERVER_SRC="${IRONVAULT_SERVER_BIN:-${ROOT}/target/release/ironvault-server}"
AGENT_SRC="${IRONVAULT_AGENT_BIN:-${ROOT}/target/release/ironvault-agent}"
EXAMPLES_DIR="${IRONVAULT_EXAMPLES_DIR:-${ROOT}/examples}"
SKIP_FILE_INSTALL="${IRONVAULT_SKIP_FILE_INSTALL:-0}"

LISTEN="${IRONVAULT_LISTEN:-0.0.0.0:8443}"
AGENT_ID="${IRONVAULT_AGENT_ID:-linux-agent}"
AGENT_TOKEN="${IRONVAULT_AGENT_TOKEN:-}"
ADMIN_LOGIN="${IRONVAULT_ADMIN_LOGIN:-admin}"
ADMIN_PASSWORD="${IRONVAULT_ADMIN_PASSWORD:-}"
TLS_HOSTS="127.0.0.1 localhost $(hostname 2>/dev/null || uname -n)"

FORCE_CONFIG=0
FORCE_BUILD=0
START_SERVICE=1
USE_SYSTEMD=1
ENABLE_ENCRYPTION=0
HOST_OPTION_GIVEN=0

usage() {
    cat <<'EOM'
Usage: sudo ./scripts/install-linux-server.sh [options]
       sudo ironvault-setup [options]   (when installed from a package)

Easy installation of the IronVault server and local CLI agent on Linux.
Run as root (or with sudo). Existing server.toml is preserved on reinstall
unless --force-config is given.

Options:
  --host NAME            Add a DNS name or IP to generated dev TLS cert SANs
                         (repeatable; 127.0.0.1, localhost, and the current
                         hostname are always included)
  --listen ADDR:PORT     Server listen address (default: 0.0.0.0:8443)
  --prefix DIR           Install binaries under DIR/sbin (default: /usr/local)
  --agent-id ID          Agent id created in server.toml and agent.toml
                         (default: linux-agent)
  --agent-token TOKEN    Plaintext agent token (default: reuse agent.token
                         if present, otherwise generate random)
  --admin-login NAME     Login for the web configuration interface
                         (default: admin)
  --admin-password PASS  Password for the web configuration interface
                         (default: reuse admin.password if present, otherwise
                         generate random)
  --encrypt              Generate server.key when missing and enable optional
                         repository encryption at rest
  --build                Force `cargo build --release --locked` of server/agent
  --force-config         Regenerate server.toml/agent.toml/token/admin password;
                         existing TLS certificates and server.key are preserved
  --no-systemd           Do not install the systemd unit
  --no-start             Configure only; do not enable/start the service
  -h, --help             Show this help

Environment overrides: IRONVAULT_PREFIX, IRONVAULT_ETC_DIR,
IRONVAULT_STATE_DIR, IRONVAULT_AGENT_STATE_DIR, IRONVAULT_SYSTEMD_UNIT_DIR,
IRONVAULT_SERVER_BIN, IRONVAULT_AGENT_BIN, IRONVAULT_EXAMPLES_DIR,
IRONVAULT_SKIP_FILE_INSTALL (package setup mode), IRONVAULT_LISTEN,
IRONVAULT_AGENT_ID, IRONVAULT_AGENT_TOKEN, IRONVAULT_ADMIN_LOGIN,
IRONVAULT_ADMIN_PASSWORD.
EOM
}

while [ $# -gt 0 ]; do
    case "$1" in
        --host)
            [ $# -ge 2 ] || { echo "--host requires a value" >&2; exit 2; }
            TLS_HOSTS="${TLS_HOSTS} $2"
            HOST_OPTION_GIVEN=1
            shift 2
            ;;
        --listen)
            [ $# -ge 2 ] || { echo "--listen requires a value" >&2; exit 2; }
            LISTEN="$2"
            shift 2
            ;;
        --prefix)
            [ $# -ge 2 ] || { echo "--prefix requires a value" >&2; exit 2; }
            PREFIX="$2"
            BIN_DIR="${PREFIX}/sbin"
            SERVER_BIN="${BIN_DIR}/ironvault-server"
            AGENT_BIN="${BIN_DIR}/ironvault-agent"
            shift 2
            ;;
        --agent-id)
            [ $# -ge 2 ] || { echo "--agent-id requires a value" >&2; exit 2; }
            AGENT_ID="$2"
            shift 2
            ;;
        --agent-token)
            [ $# -ge 2 ] || { echo "--agent-token requires a value" >&2; exit 2; }
            AGENT_TOKEN="$2"
            shift 2
            ;;
        --admin-login)
            [ $# -ge 2 ] || { echo "--admin-login requires a value" >&2; exit 2; }
            ADMIN_LOGIN="$2"
            shift 2
            ;;
        --admin-password)
            [ $# -ge 2 ] || { echo "--admin-password requires a value" >&2; exit 2; }
            ADMIN_PASSWORD="$2"
            shift 2
            ;;
        --encrypt)
            ENABLE_ENCRYPTION=1
            shift
            ;;
        --build)
            FORCE_BUILD=1
            shift
            ;;
        --force-config)
            FORCE_CONFIG=1
            shift
            ;;
        --no-systemd)
            USE_SYSTEMD=0
            shift
            ;;
        --no-start)
            START_SERVICE=0
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ "$(id -u)" -ne 0 ] && [ "${IRONVAULT_ALLOW_NONROOT:-0}" != "1" ]; then
    echo "install-linux-server.sh must be run as root (use sudo)" >&2
    exit 1
fi

generate_secret() {
    if command -v openssl >/dev/null 2>&1; then
        openssl rand -hex 32
    else
        dd if=/dev/urandom bs=32 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n'
    fi
}

build_release_binaries() {
    # When invoked via sudo, prefer the invoking user's Rust toolchain/cache so
    # user-local rustup installs (and their target/ ownership) work naturally.
    if [ -n "${SUDO_USER:-}" ] && [ "${SUDO_USER}" != "root" ] \
        && command -v sudo >/dev/null 2>&1; then
        user_home="$(getent passwd "${SUDO_USER}" 2>/dev/null | cut -d: -f6 || true)"
        if [ -n "${user_home}" ] && [ -x "${user_home}/.cargo/bin/cargo" ]; then
            (cd "${ROOT}" && sudo -u "${SUDO_USER}" env \
                "PATH=${user_home}/.cargo/bin:${PATH}" \
                cargo build --release --locked -p ironvault-server -p ironvault-agent)
            return
        fi
    fi
    if ! command -v cargo >/dev/null 2>&1; then
        echo "release binaries not found (${SERVER_SRC}, ${AGENT_SRC}) and cargo is not available." >&2
        echo "Install Rust or run: cargo build --release --locked -p ironvault-server -p ironvault-agent" >&2
        exit 1
    fi
    (cd "${ROOT}" && cargo build --release --locked -p ironvault-server -p ironvault-agent)
}

if [ "${FORCE_BUILD}" -eq 1 ] || [ ! -x "${SERVER_SRC}" ] || [ ! -x "${AGENT_SRC}" ]; then
    echo "Building IronVault server and agent (release)..."
    build_release_binaries
fi
if [ ! -x "${SERVER_SRC}" ] || [ ! -x "${AGENT_SRC}" ]; then
    echo "missing release binaries: ${SERVER_SRC} / ${AGENT_SRC}" >&2
    exit 1
fi

if [ "$(id -u)" -eq 0 ]; then
    if ! getent group ironvault >/dev/null 2>&1; then
        groupadd --system ironvault
    fi
    if ! id ironvault >/dev/null 2>&1; then
        useradd --system --gid ironvault --home-dir "${STATE_DIR}" \
            --shell /usr/sbin/nologin --no-create-home ironvault
    fi
    SERVICE_OWNER="ironvault:ironvault"
else
    # Non-root test/development mode requires pre-created custom directories.
    SERVICE_OWNER="$(id -un):$(id -gn)"
fi

install -d "${BIN_DIR}"
if [ "$(id -u)" -eq 0 ]; then
    install -d -o ironvault -g ironvault -m 0700 "${ETC_DIR}" "${TLS_DIR}" \
        "${STATE_DIR}" "${STATE_DIR}/repository"
else
    install -d -m 0700 "${ETC_DIR}" "${TLS_DIR}" "${STATE_DIR}" "${STATE_DIR}/repository"
fi
install -d -m 0700 "${AGENT_STATE_DIR}"

if [ "${SKIP_FILE_INSTALL}" != "1" ]; then
    install -m 0555 "${SERVER_SRC}" "${SERVER_BIN}"
    install -m 0555 "${AGENT_SRC}" "${AGENT_BIN}"
    if [ -f "${EXAMPLES_DIR}/server.toml" ]; then
        install -m 0644 "${EXAMPLES_DIR}/server.toml" "${ETC_DIR}/server.toml.example"
    fi
    if [ -f "${EXAMPLES_DIR}/agent.toml" ]; then
        install -m 0644 "${EXAMPLES_DIR}/agent.toml" "${ETC_DIR}/agent.toml.example"
    fi
fi
chown "${SERVICE_OWNER}" "${ETC_DIR}"
chmod 0700 "${ETC_DIR}"

if [ -f "${CONFIG_FILE}" ] && [ "${FORCE_CONFIG}" -eq 0 ]; then
    echo "Existing server configuration preserved: ${CONFIG_FILE}"
    echo "(use --force-config to regenerate server.toml, agent.toml, and credentials)"
    chown -R "${SERVICE_OWNER}" "${TLS_DIR}"
    chown "${SERVICE_OWNER}" "${CONFIG_FILE}"
    chmod 0600 "${CONFIG_FILE}"
    if [ -f "${TLS_DIR}/ca.pem" ]; then
        cp "${TLS_DIR}/ca.pem" "${CA_FILE}"
        chmod 0644 "${CA_FILE}"
    fi
else
    # 1. TLS certificates.
    if [ -f "${TLS_DIR}/ca.pem" ] && [ -f "${TLS_DIR}/server-cert.pem" ] && [ -f "${TLS_DIR}/server-key.pem" ]; then
        echo "Using existing TLS certificates in ${TLS_DIR}"
        if [ "${HOST_OPTION_GIVEN}" -eq 1 ]; then
            echo "WARNING: --host applies only when generating new development certificates; existing TLS files were preserved. Remove ${TLS_DIR} first to regenerate dev certs." >&2
        fi
    else
        if [ -e "${TLS_DIR}/ca.pem" ] || [ -e "${TLS_DIR}/server-cert.pem" ] || [ -e "${TLS_DIR}/server-key.pem" ]; then
            echo "Incomplete TLS certificate set in ${TLS_DIR}; provide ca.pem, server-cert.pem, and server-key.pem or remove them before rerunning." >&2
            exit 1
        fi
        echo "Generating development TLS certificates for:${TLS_HOSTS}"
        cert_args=""
        for h in ${TLS_HOSTS}; do
            cert_args="${cert_args} --host ${h}"
        done
        "${SERVER_BIN}" gen-dev-certs --dir "${TLS_DIR}" ${cert_args}
    fi
    chown -R "${SERVICE_OWNER}" "${TLS_DIR}"
    chmod 0700 "${TLS_DIR}"
    chmod 0600 "${TLS_DIR}/server-key.pem"
    if [ -f "${TLS_DIR}/ca-key.pem" ]; then
        chmod 0600 "${TLS_DIR}/ca-key.pem"
    fi
    if [ -f "${TLS_DIR}/ca.pem" ]; then
        cp "${TLS_DIR}/ca.pem" "${CA_FILE}"
        chmod 0644 "${CA_FILE}"
    else
        echo "Missing ${TLS_DIR}/ca.pem for the local agent; configure agent.toml manually." >&2
    fi

    # 2. Agent token hash.
    if [ -z "${AGENT_TOKEN}" ] && [ -f "${AGENT_TOKEN_FILE}" ]; then
        AGENT_TOKEN="$(tr -d '\r\n' < "${AGENT_TOKEN_FILE}")"
    fi
    if [ -z "${AGENT_TOKEN}" ]; then
        AGENT_TOKEN="$(generate_secret)"
    fi
    if [ -z "${AGENT_TOKEN}" ]; then
        echo "Failed to generate an agent token" >&2
        exit 1
    fi
    (umask 077; printf '%s\n' "${AGENT_TOKEN}" > "${AGENT_TOKEN_FILE}")
    chown 0:0 "${AGENT_TOKEN_FILE}" 2>/dev/null || true
    chmod 0600 "${AGENT_TOKEN_FILE}"
    TOKEN_HASH="$(printf '%s\n' "${AGENT_TOKEN}" | "${SERVER_BIN}" hash-token)"

    # 2b. Web UI admin login + Argon2 password hash.
    if [ -z "${ADMIN_PASSWORD}" ] && [ -f "${ADMIN_PASSWORD_FILE}" ]; then
        ADMIN_PASSWORD="$(tr -d '\r\n' < "${ADMIN_PASSWORD_FILE}")"
    fi
    if [ -z "${ADMIN_PASSWORD}" ]; then
        ADMIN_PASSWORD="$(generate_secret)"
    fi
    if [ -z "${ADMIN_PASSWORD}" ]; then
        echo "Failed to generate an admin password" >&2
        exit 1
    fi
    (umask 077; printf '%s\n' "${ADMIN_PASSWORD}" > "${ADMIN_PASSWORD_FILE}")
    chown 0:0 "${ADMIN_PASSWORD_FILE}" 2>/dev/null || true
    chmod 0600 "${ADMIN_PASSWORD_FILE}"
    ADMIN_PASSWORD_HASH="$(printf '%s\n' "${ADMIN_PASSWORD}" | "${SERVER_BIN}" hash-password)"

    # 3. Optional encryption key.
    ENCRYPTION_LINE=""
    if [ "${ENABLE_ENCRYPTION}" -eq 1 ]; then
        if [ ! -f "${ENCRYPTION_KEY_FILE}" ]; then
            "${SERVER_BIN}" gen-encryption-key --out "${ENCRYPTION_KEY_FILE}"
        fi
        chown "${SERVICE_OWNER}" "${ENCRYPTION_KEY_FILE}"
        chmod 0600 "${ENCRYPTION_KEY_FILE}"
        ENCRYPTION_LINE="encryption_key_file = \"${ENCRYPTION_KEY_FILE}\""
    fi

    # 4. server.toml.
    cat > "${CONFIG_FILE}" <<EOF
# Generated by IronVault install-linux-server.sh on $(date -u '+%Y-%m-%dT%H:%M:%SZ').
# You can edit this file manually or use the web UI at https://<server>:${LISTEN##*:}/ui/.
config_version = 1

[server]
listen = "${LISTEN}"
cert_file = "${TLS_DIR}/server-cert.pem"
key_file = "${TLS_DIR}/server-key.pem"
repository = "${STATE_DIR}/repository"
${ENCRYPTION_LINE}
[retention]
daily_days = 30
monthly_months = 12
yearly_years = 0

[[agents]]
id = "${AGENT_ID}"
token_sha256 = "${TOKEN_HASH}"
scopes = ["backup", "read"]

[[agents]]
id = "admin"
login = "${ADMIN_LOGIN}"
password_hash = "${ADMIN_PASSWORD_HASH}"
scopes = ["admin"]
EOF
    chown "${SERVICE_OWNER}" "${CONFIG_FILE}"
    chmod 0600 "${CONFIG_FILE}"

    # 5. Matching local CLI agent config.
    if [ -f "${CA_FILE}" ]; then
        PORT="${LISTEN##*:}"
        cat > "${AGENT_CONFIG_FILE}" <<EOF
# Generated by IronVault install-linux-server.sh.
config_version = 1

[agent]
id = "${AGENT_ID}"
server_url = "https://127.0.0.1:${PORT}"
ca_cert = "${CA_FILE}"
token_file = "${AGENT_TOKEN_FILE}"
state_dir = "${AGENT_STATE_DIR}"

[[jobs]]
name = "etc-and-home"
paths = ["${ETC_DIR}", "/home"]
exclude = ["*.tmp", ".cache/**"]
EOF
        chmod 0644 "${AGENT_CONFIG_FILE}"
    fi
fi

"${SERVER_BIN}" validate-config --config "${CONFIG_FILE}"

if [ "${USE_SYSTEMD}" -eq 1 ]; then
    install -d "${SYSTEMD_UNIT_DIR}"
    cat > "${UNIT_PATH}" <<EOF
[Unit]
Description=IronVault backup server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=ironvault
Group=ironvault
ExecStart=${SERVER_BIN} run --config ${CONFIG_FILE}
Restart=on-failure
RestartSec=5
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF
    chmod 0644 "${UNIT_PATH}"
    echo "Installed systemd unit: ${UNIT_PATH}"
    SYSTEMD_ACTIVE=0
    if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        SYSTEMD_ACTIVE=1
        systemctl daemon-reload
    fi
    if [ "${START_SERVICE}" -eq 1 ]; then
        if [ "${SYSTEMD_ACTIVE}" -eq 1 ]; then
            echo "Enabling and starting ironvault.service..."
            systemctl enable ironvault >/dev/null
            if systemctl is-active --quiet ironvault; then
                systemctl restart ironvault
            else
                systemctl start ironvault
            fi
            i=0
            while [ "${i}" -lt 10 ]; do
                if systemctl is-active --quiet ironvault; then
                    break
                fi
                sleep 1
                i=$((i + 1))
            done
            if ! systemctl is-active --quiet ironvault; then
                echo "ERROR: ironvault.service is not active; check: journalctl -u ironvault -n 50 --no-pager" >&2
                exit 1
            fi
            systemctl --no-pager --full status ironvault || true
        else
            echo "WARNING: systemd is not active on this host; unit installed but not started."
            echo "Start manually: ${SERVER_BIN} run --config ${CONFIG_FILE}"
            echo "Or, on a systemd host: systemctl daemon-reload && systemctl enable --now ironvault"
        fi
    else
        echo "Service not enabled/started (--no-start). Later run:"
        echo "  systemctl daemon-reload && systemctl enable --now ironvault"
    fi
else
    if [ "${START_SERVICE}" -eq 1 ]; then
        echo "systemd unit skipped (--no-systemd). Start the server with:"
    fi
    echo "  ${SERVER_BIN} run --config ${CONFIG_FILE}"
fi

cat <<EOM
IronVault Linux server installed.

  server binary:  ${SERVER_BIN}
  agent binary:   ${AGENT_BIN}
  server config:  ${CONFIG_FILE}
  repository:     ${STATE_DIR}/repository
  TLS directory:  ${TLS_DIR}
  agent token:    ${AGENT_TOKEN_FILE} (mode 0600)
  local agent:    ${AGENT_CONFIG_FILE}
  web interface:  https://<server>:${LISTEN##*:}/ui/
EOM
if [ -f "${ADMIN_PASSWORD_FILE}" ]; then
    echo "  admin login:    ${ADMIN_LOGIN}"
    echo "  admin password: ${ADMIN_PASSWORD_FILE} (mode 0600)"
fi
if [ -f "${UNIT_PATH}" ] && [ "${USE_SYSTEMD}" -eq 1 ]; then
    echo "  systemd unit:   ${UNIT_PATH}"
fi
cat <<EOM

Useful commands:
  systemctl status ironvault
  journalctl -u ironvault -f
  ${SERVER_BIN} verify --config ${CONFIG_FILE}
  ${AGENT_BIN} --config ${AGENT_CONFIG_FILE} validate-config
  cat ${AGENT_TOKEN_FILE}
  cat ${ADMIN_PASSWORD_FILE}
EOM
