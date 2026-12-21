#!/bin/sh
# Install and configure the packaged IronVault FreeBSD server/agent files.
# Run as root. By default this installs the files, generates development TLS
# certificates when no certificates exist, creates server.toml with an agent
# token and a web-admin login/password, writes the local agent config, validates
# the configuration, enables the rc.d service, and starts it.
set -eu

PREFIX="${PREFIX:-/usr/local}"
STATE_DIR="${STATE_DIR:-/var/db/ironvault}"
ETC_DIR="${ETC_DIR:-${PREFIX}/etc/ironvault}"
AGENT_STATE_DIR="${AGENT_STATE_DIR:-/var/db/ironvault-agent}"
HERE="$(cd "$(dirname "$0")/.." && pwd)"
EXAMPLES_DIR="${IRONVAULT_EXAMPLES_DIR:-${HERE}/etc/ironvault}"
SKIP_FILE_INSTALL="${IRONVAULT_SKIP_FILE_INSTALL:-0}"

SERVER_BIN="${PREFIX}/sbin/ironvault-server"
AGENT_BIN="${PREFIX}/sbin/ironvault-agent"
CONFIG_FILE="${ETC_DIR}/server.toml"
AGENT_CONFIG_FILE="${ETC_DIR}/agent.toml"
AGENT_TOKEN_FILE="${ETC_DIR}/agent.token"
ADMIN_PASSWORD_FILE="${ETC_DIR}/admin.password"
ENCRYPTION_KEY_FILE="${ETC_DIR}/server.key"
CA_FILE="${ETC_DIR}/ca.pem"
TLS_DIR="${ETC_DIR}/tls"

LISTEN="${IRONVAULT_LISTEN:-0.0.0.0:8443}"
AGENT_ID="${IRONVAULT_AGENT_ID:-freebsd-agent}"
AGENT_TOKEN="${IRONVAULT_AGENT_TOKEN:-}"
ADMIN_LOGIN="${IRONVAULT_ADMIN_LOGIN:-admin}"
ADMIN_PASSWORD="${IRONVAULT_ADMIN_PASSWORD:-}"
TLS_HOSTS="127.0.0.1 localhost $(hostname 2>/dev/null || uname -n)"
FORCE_CONFIG=0
START_SERVICE=1
ENABLE_ENCRYPTION=0
HOST_OPTION_GIVEN=0
CONFIGURED=0

usage() {
    cat <<'EOM'
Usage: sh install/install.sh [options]

Installs IronVault for FreeBSD and configures a working server by default.
Run as root.

Options:
  --host NAME            Add a DNS name or IP to generated dev TLS cert SANs
                         (repeatable; 127.0.0.1, localhost, and the current
                         hostname are always included)
  --listen ADDR:PORT     Server listen address (default: 0.0.0.0:8443)
  --agent-id ID          Agent id created in server.toml and agent.toml
                         (default: freebsd-agent)
  --agent-token TOKEN    Plaintext agent token to configure (default: reuse
                         agent.token if present, otherwise generate random)
  --admin-login NAME     Login for the web configuration interface
                         (default: admin)
  --admin-password PASS  Password for the web configuration interface
                         (default: reuse admin.password if present, otherwise
                         generate random; stored only as an Argon2 hash in
                         server.toml and plaintext in admin.password mode 0600)
  --encrypt              Generate server.key when missing and enable optional
                         repository encryption at rest
  --force-config         Regenerate server.toml/agent.toml/token; existing TLS
                         certificates and server.key are preserved
  --no-start             Install and configure, but do not enable/start the
                         rc.d service
  -h, --help             Show this help

Existing server.toml is preserved on reinstall unless --force-config is given.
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
        --force-config)
            FORCE_CONFIG=1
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

if [ "$(id -u)" -ne 0 ]; then
    echo "install.sh must be run as root" >&2
    exit 1
fi

generate_token() {
    if command -v openssl >/dev/null 2>&1; then
        openssl rand -hex 32
    else
        dd if=/dev/urandom bs=32 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n'
    fi
}

if ! pw usershow ironvault >/dev/null 2>&1; then
    pw useradd ironvault -c "IronVault backup server" -d "${STATE_DIR}" -s /usr/sbin/nologin
fi

install -d "${PREFIX}/sbin" "${PREFIX}/etc/rc.d"
# The web configuration interface atomically rewrites server.toml as the
# ironvault service user, so keep the config directory owned by that user.
install -d -o ironvault -g ironvault -m 0700 "${ETC_DIR}" "${STATE_DIR}" "${STATE_DIR}/repository" "${TLS_DIR}"
chown ironvault:ironvault "${ETC_DIR}"
chmod 0700 "${ETC_DIR}"
install -d -m 0700 "${AGENT_STATE_DIR}"

if [ "${SKIP_FILE_INSTALL}" != "1" ]; then
    install -m 0555 "${HERE}/bin/ironvault-server" "${SERVER_BIN}"
    install -m 0555 "${HERE}/bin/ironvault-agent" "${AGENT_BIN}"
    install -m 0555 "${HERE}/etc/rc.d/ironvault" "${PREFIX}/etc/rc.d/ironvault"
fi
install -m 0644 "${EXAMPLES_DIR}/server.toml.example" "${ETC_DIR}/server.toml.example"
install -m 0644 "${EXAMPLES_DIR}/agent.toml.example" "${ETC_DIR}/agent.toml.example"

chown -R ironvault:ironvault "${STATE_DIR}"
chmod 0700 "${TLS_DIR}"

if [ -f "${CONFIG_FILE}" ] && [ "${FORCE_CONFIG}" -eq 0 ]; then
    echo "Existing server configuration preserved: ${CONFIG_FILE}"
    echo "(use --force-config to regenerate server.toml, agent.toml, and token)"
    chown -R ironvault:ironvault "${TLS_DIR}"
    chown ironvault:ironvault "${CONFIG_FILE}"
    chmod 0600 "${CONFIG_FILE}"
    if [ -f "${TLS_DIR}/ca.pem" ]; then
        cp "${TLS_DIR}/ca.pem" "${CA_FILE}"
        chmod 0644 "${CA_FILE}"
    fi
else
    # 1. TLS certificates: preserve an existing complete set (e.g. real PKI),
    # otherwise generate development certificates covering localhost and the
    # requested hostnames.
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
    chown -R ironvault:ironvault "${TLS_DIR}"
    chmod 0700 "${TLS_DIR}"
    chmod 0600 "${TLS_DIR}/server-key.pem"
    if [ -f "${TLS_DIR}/ca-key.pem" ]; then
        chmod 0600 "${TLS_DIR}/ca-key.pem"
    fi
    if [ ! -f "${TLS_DIR}/ca.pem" ]; then
        echo "Missing ${TLS_DIR}/ca.pem for the local agent; provide it or configure agent.toml manually." >&2
    else
        cp "${TLS_DIR}/ca.pem" "${CA_FILE}"
        chmod 0644 "${CA_FILE}"
    fi

    # 2. Agent token and its SHA-256 hash for server.toml.
    if [ -z "${AGENT_TOKEN}" ] && [ -f "${AGENT_TOKEN_FILE}" ]; then
        AGENT_TOKEN="$(tr -d '\r\n' < "${AGENT_TOKEN_FILE}")"
    fi
    if [ -z "${AGENT_TOKEN}" ]; then
        AGENT_TOKEN="$(generate_token)"
    fi
    if [ -z "${AGENT_TOKEN}" ]; then
        echo "Failed to generate an agent token" >&2
        exit 1
    fi
    (umask 077; printf '%s\n' "${AGENT_TOKEN}" > "${AGENT_TOKEN_FILE}")
    chown root:wheel "${AGENT_TOKEN_FILE}" 2>/dev/null || true
    chmod 0600 "${AGENT_TOKEN_FILE}"
    TOKEN_HASH="$(printf '%s\n' "${AGENT_TOKEN}" | "${SERVER_BIN}" hash-token)"

    # 2b. Web configuration interface admin login and password hash.
    if [ -z "${ADMIN_PASSWORD}" ] && [ -f "${ADMIN_PASSWORD_FILE}" ]; then
        ADMIN_PASSWORD="$(tr -d '\r\n' < "${ADMIN_PASSWORD_FILE}")"
    fi
    if [ -z "${ADMIN_PASSWORD}" ]; then
        ADMIN_PASSWORD="$(generate_token)"
    fi
    if [ -z "${ADMIN_PASSWORD}" ]; then
        echo "Failed to generate an admin password" >&2
        exit 1
    fi
    (umask 077; printf '%s\n' "${ADMIN_PASSWORD}" > "${ADMIN_PASSWORD_FILE}")
    chown root:wheel "${ADMIN_PASSWORD_FILE}" 2>/dev/null || true
    chmod 0600 "${ADMIN_PASSWORD_FILE}"
    ADMIN_PASSWORD_HASH="$(printf '%s\n' "${ADMIN_PASSWORD}" | "${SERVER_BIN}" hash-password)"

    # 3. Optional repository encryption key.
    ENCRYPTION_LINE=""
    if [ "${ENABLE_ENCRYPTION}" -eq 1 ]; then
        if [ ! -f "${ENCRYPTION_KEY_FILE}" ]; then
            "${SERVER_BIN}" gen-encryption-key --out "${ENCRYPTION_KEY_FILE}"
        fi
        chown ironvault:ironvault "${ENCRYPTION_KEY_FILE}"
        chmod 0600 "${ENCRYPTION_KEY_FILE}"
        ENCRYPTION_LINE="encryption_key_file = \"${ENCRYPTION_KEY_FILE}\""
    fi

    # 4. server.toml with the generated paths, token hash, and retention.
    cat > "${CONFIG_FILE}" <<EOF
# Generated by IronVault FreeBSD install.sh on $(date -u '+%Y-%m-%dT%H:%M:%SZ').
# Edit carefully; rerun with --force-config to regenerate, or update manually.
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
    chown ironvault:ironvault "${CONFIG_FILE}"
    chmod 0600 "${CONFIG_FILE}"

    # 5. Matching local CLI agent config (pointing at localhost).
    if [ -f "${CA_FILE}" ]; then
        PORT="${LISTEN##*:}"
        cat > "${AGENT_CONFIG_FILE}" <<EOF
# Generated by IronVault FreeBSD install.sh.
config_version = 1

[agent]
id = "${AGENT_ID}"
server_url = "https://127.0.0.1:${PORT}"
ca_cert = "${CA_FILE}"
token_file = "${AGENT_TOKEN_FILE}"
state_dir = "${AGENT_STATE_DIR}"

[[jobs]]
name = "etc-and-home"
paths = ["/usr/local/etc", "/home"]
exclude = ["*.tmp", ".cache/**"]
EOF
        chmod 0644 "${AGENT_CONFIG_FILE}"
    fi
    CONFIGURED=1
fi

"${SERVER_BIN}" validate-config --config "${CONFIG_FILE}"

if [ "${START_SERVICE}" -eq 1 ]; then
    sysrc ironvault_enable=YES >/dev/null
    if service ironvault status >/dev/null 2>&1; then
        echo "Restarting ironvault service..."
        if ! service ironvault restart; then
            echo "ERROR: failed to restart ironvault; check /var/log/messages (syslog tag: ironvault)" >&2
            exit 1
        fi
    else
        echo "Starting ironvault service..."
        if ! service ironvault start; then
            echo "ERROR: failed to start ironvault; check /var/log/messages (syslog tag: ironvault)" >&2
            exit 1
        fi
    fi
    i=0
    while [ "${i}" -lt 10 ]; do
        if service ironvault status >/dev/null 2>&1; then
            break
        fi
        sleep 1
        i=$((i + 1))
    done
    if ! service ironvault status; then
        echo "ERROR: ironvault service is not running; check /var/log/messages (syslog tag: ironvault)" >&2
        exit 1
    fi
else
    echo "Service not enabled/started (--no-start). Later run:"
    echo "  sysrc ironvault_enable=YES && service ironvault start"
fi

cat <<EOM
IronVault FreeBSD server installed.

  server config:  ${CONFIG_FILE}
  repository:     ${STATE_DIR}/repository
  TLS directory:  ${TLS_DIR}
  agent token:    ${AGENT_TOKEN_FILE} (mode 0600)
  local agent:    ${AGENT_CONFIG_FILE}
  web interface:  https://<server>:${LISTEN##*:}/ui/
EOM
if [ "${CONFIGURED}" -eq 1 ]; then
    echo "  agent id:       ${AGENT_ID}"
    echo "  listen:         ${LISTEN}"
    echo "  admin login:    ${ADMIN_LOGIN}"
    echo "  admin password: ${ADMIN_PASSWORD_FILE} (mode 0600)"
    if [ "${ENABLE_ENCRYPTION}" -eq 1 ]; then
        echo "  encryption key: ${ENCRYPTION_KEY_FILE} (back it up separately)"
    fi
fi
cat <<EOM

Useful commands:
  service ironvault status|restart|stop
  ${SERVER_BIN} verify --config ${CONFIG_FILE}
  ${AGENT_BIN} --config ${AGENT_CONFIG_FILE} validate-config
  cat ${AGENT_TOKEN_FILE}
  cat ${ADMIN_PASSWORD_FILE}
EOM
