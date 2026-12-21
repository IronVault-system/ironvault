#!/usr/bin/env bash
# Local end-to-end demo using an isolated temporary directory. Starts the
# server, runs two backups (with a change in between), shows a diff, and
# restores the earlier version to an alternate directory.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --quiet --bins

SERVER_BIN="$ROOT/target/debug/ironvault-server"
AGENT_BIN="$ROOT/target/debug/ironvault-agent"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/ironvault-demo.XXXXXX")"
cleanup() {
    if [[ -n "${SERVER_PID:-}" ]]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

PORT="${IRONVAULT_DEMO_PORT:-18443}"
"$SERVER_BIN" gen-dev-certs --dir "$WORK/tls" --host 127.0.0.1 --host localhost
TOKEN_HASH="$(printf 'demo-agent-token\n' | "$SERVER_BIN" hash-token)"

cat > "$WORK/server.toml" <<EOF
config_version = 1

[server]
listen = "127.0.0.1:$PORT"
cert_file = "$WORK/tls/server-cert.pem"
key_file = "$WORK/tls/server-key.pem"
repository = "$WORK/repo"

[retention]
daily_days = 30
monthly_months = 12
yearly_years = 0

[[agents]]
id = "demo"
token_sha256 = "$TOKEN_HASH"
scopes = ["backup", "read"]
EOF

mkdir -p "$WORK/source"
printf 'hello version one\n' > "$WORK/source/a.txt"
printf 'unchanged\n' > "$WORK/source/b.txt"

cat > "$WORK/agent.toml" <<EOF
config_version = 1

[agent]
id = "demo"
server_url = "https://127.0.0.1:$PORT"
ca_cert = "$WORK/tls/ca.pem"
token = "demo-agent-token"
state_dir = "$WORK/state"

[[jobs]]
name = "docs"
paths = ["$WORK/source"]
exclude = ["*.tmp"]
EOF

"$SERVER_BIN" run --config "$WORK/server.toml" > "$WORK/server.log" 2>&1 &
SERVER_PID=$!

# Wait for the HTTPS server to accept connections.
for _ in $(seq 1 100); do
    if curl -fsS --cacert "$WORK/tls/ca.pem" "https://127.0.0.1:$PORT/api/v1/health" >/dev/null 2>&1; then
        break
    fi
    sleep 0.1
done

echo "== validate config =="
"$AGENT_BIN" --config "$WORK/agent.toml" validate-config

echo "== backup 1 =="
"$AGENT_BIN" --config "$WORK/agent.toml" backup --job docs

SNAP1="$("$AGENT_BIN" --config "$WORK/agent.toml" history --json | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["snapshot_id"])')"

printf 'hello version two\n' > "$WORK/source/a.txt"
echo "== backup 2 =="
"$AGENT_BIN" --config "$WORK/agent.toml" backup --job docs
SNAP2="$("$AGENT_BIN" --config "$WORK/agent.toml" history --json | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["snapshot_id"])')"

PATH_IN_SNAPSHOT="${WORK#/}/source/a.txt"

echo "== history =="
"$AGENT_BIN" --config "$WORK/agent.toml" history

echo "== browse snapshot 1 =="
"$AGENT_BIN" --config "$WORK/agent.toml" browse "$SNAP1" --path "${WORK#/}/source"

echo "== diff =="
"$AGENT_BIN" --config "$WORK/agent.toml" diff "$SNAP1" "$SNAP2" "$PATH_IN_SNAPSHOT"

echo "== restore version one to alternate location =="
"$AGENT_BIN" --config "$WORK/agent.toml" restore "$SNAP1" "$PATH_IN_SNAPSHOT" --to "$WORK/restored"
echo "restored content: $(cat "$WORK/restored/$PATH_IN_SNAPSHOT")"

echo "== status =="
"$AGENT_BIN" --config "$WORK/agent.toml" status

echo "== server gc =="
"$SERVER_BIN" gc --config "$WORK/server.toml"
