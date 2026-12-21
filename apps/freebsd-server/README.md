# IronVault server distribution for FreeBSD

This directory adds a FreeBSD server/agent distribution as an additional
application target alongside the Linux server, Linux/Windows agents and Live
Recovery environment. The same shared Rust core/server/agent code is compiled
for `x86_64-unknown-freebsd`; no separate backup logic exists for FreeBSD.

## Contents

```text
apps/freebsd-server/
  README.md
  rc.d/ironvault                 FreeBSD rc.d service script (daemon -u ironvault)
  install/install.sh             installs binaries, service script, example configs
  config/server.toml.example     FreeBSD paths (/usr/local/etc, /var/db/ironvault)
  config/agent.toml.example      FreeBSD CLI agent example

scripts/build-freebsd-server.sh  cross-builds and packages the distribution into
                                 dist/freebsd/ironvault-freebsd-amd64.tar.gz
```

## Build

On a Linux or macOS host with Docker and `cross` (`cargo install cross`):

```bash
./scripts/build-freebsd-server.sh
```

The script uses `ghcr.io/cross-rs/x86_64-unknown-freebsd:main` (tagged as the
cross version expected by the CLI), builds `ironvault-server` and
`ironvault-agent` in release mode with `--locked`, assembles the tarball layout
and writes a `.sha256` checksum. On FreeBSD itself, a native build works with:

```sh
cargo build --release --locked -p ironvault-server -p ironvault-agent
```

## Install and run on FreeBSD

The installer configures the server end-to-end by default: it installs the
binaries/service script/examples, generates development TLS certificates (if
no complete certificate set exists), creates `server.toml` with a hashed agent
token and a web-admin login (`admin`) with an Argon2id password hash, stores
the plaintext token in `agent.token` and the admin password in
`admin.password` (both mode `0600`), writes a matching local `agent.toml`,
validates the configuration, runs `sysrc ironvault_enable=YES`, and starts the
rc.d service. The config directory is owned by `ironvault` (`0700`) and
`server.toml` is owned by `ironvault` (`0600`) so the web configuration
interface can atomically save validated changes.

```sh
tar -xzf ironvault-freebsd-amd64.tar.gz
cd ironvault-freebsd-amd64
sudo sh install/install.sh
```

Typical options (run `sudo sh install/install.sh --help` for the full list):

```sh
# Include an additional DNS name/IP in generated dev cert SANs:
sudo sh install/install.sh --host backup.example

# Choose listen address, agent id, or supply a specific token:
sudo sh install/install.sh --listen 0.0.0.0:8443 --agent-id freebsd-agent \
    --agent-token "$(openssl rand -hex 32)"

# Choose the web configuration interface admin login/password:
sudo sh install/install.sh --admin-login admin \
    --admin-password "$(openssl rand -hex 32)"

# Also generate server.key (mode 0600) and enable repository encryption:
sudo sh install/install.sh --encrypt

# Configure only; enable/start the service later yourself:
sudo sh install/install.sh --no-start
```

What gets configured:

- `/usr/local/etc/ironvault/tls/` — development CA/server certificate and key
  generated with `ironvault-server gen-dev-certs` for `127.0.0.1`, `localhost`,
  the system hostname, and any `--host` values. For real PKI, place a complete
  `ca.pem`, `server-cert.pem`, and `server-key.pem` set in that directory
  before running the installer; an existing complete set is preserved (and the
  installer does not generate development certs).
- `/usr/local/etc/ironvault/server.toml` — listen address, TLS paths,
  repository `/var/db/ironvault/repository`, retention (`daily_days = 30`,
  `monthly_months = 12`, `yearly_years = 0`), an agent entry (`backup` +
  `read` scopes) with the SHA-256 token hash, an `admin` login entry with the
  Argon2id password hash (`scopes = ["admin"]`) for the web configuration
  interface, and optional `encryption_key_file` when `--encrypt` is used.
  Owned by `ironvault`, mode `0600`.
- `/usr/local/etc/ironvault/agent.token` — plaintext token for the configured
  agent (mode `0600`); `/usr/local/etc/ironvault/agent.toml` points the local
  CLI agent at `https://127.0.0.1:8443`, the CA, token file, and state
  directory `/var/db/ironvault-agent`.
- `/usr/local/etc/ironvault/admin.password` — plaintext password for the web
  configuration interface admin login (mode `0600`, root-owned). Read it with
  `cat /usr/local/etc/ironvault/admin.password`, then sign in at
  `https://<server>:8443/ui/` as `admin`. The web UI can edit server paths,
  retention, and agent credentials/scopes; agent/retention changes apply
  immediately, while `[server]` path/TLS/listen changes require
  `service ironvault restart`. Configuration changes and reloads are appended
  to `/usr/local/etc/ironvault/audit.log` (JSON lines, mode `0600`); external
  config edits can be applied with `POST /api/v1/admin/reload` or
  `kill -HUP $(cat /var/db/ironvault/ironvault.pid)` (server settings still
  require restart). Failed Basic logins are rate-limited per login.
- `/usr/local/etc/ironvault/server.key` — generated repository encryption key
  when `--encrypt` is used (owned by `ironvault`, mode `0600`; back it up
  separately).

Re-running the installer preserves an existing `server.toml` (and restarts the
service if it is running) unless `--force-config` is given. If upgrading an
existing config that predates the web interface, add an admin-scoped
`login` + `password_hash` credential (or rerun with `--force-config`) before
signing in. `--force-config` regenerates `server.toml`, `agent.toml`, the
agent token, and the admin login/password (reusing `admin.password` if present
unless `--admin-password` is supplied), but preserves existing TLS files and
`server.key`. `--host` only
affects newly generated development certificates; if development certificates
already exist and you need new SANs, move `/usr/local/etc/ironvault/tls` aside
before rerunning with `--host`. Development certificates are only for testing;
use organizational PKI in production.

Example local agent usage after install:

```sh
/usr/local/sbin/ironvault-agent --config /usr/local/etc/ironvault/agent.toml \
    validate-config
/usr/local/sbin/ironvault-agent --config /usr/local/etc/ironvault/agent.toml \
    backup --job etc-and-home
```

The rc.d script relies on rc.subr's `${name}_user` handling to run the server
as `ironvault` via `su(1)`, starts it with `daemon -f -S -T ironvault`, writes
its pid file to `/var/db/ironvault/ironvault.pid` (override with
`ironvault_pidfile` in `/etc/rc.conf` if needed), and sends server output to
syslog with tag `ironvault` (normally `/var/log/messages`). Toggle it with
`service ironvault start|stop|status|restart`.

The packaged FreeBSD 15.2 VM test (including the installer's automatic
TLS/config/token/agent/admin setup, web UI/static assets and admin config
read/save, reload after service restart, re-run preservation, `--encrypt`/
`--host`/`--no-start`/`--admin-login`/`--admin-password` options, rc.d
lifecycle, backup/browse/diff/restore, verify, and Linux-to-FreeBSD client) is
documented in `../../docs/linux-freebsd-testing.md`. Snapshot manifests do not
store uid/gid ownership; see `../../docs/limitations.md` when backing up files
not readable by the agent user or owned by container UIDs.

FreeBSD CLI agent example:

```sh
/usr/local/sbin/ironvault-agent validate-config \
    --config /usr/local/etc/ironvault/agent.toml
/usr/local/sbin/ironvault-agent --config /usr/local/etc/ironvault/agent.toml \
    backup --job etc-and-home
/usr/local/sbin/ironvault-agent --config /usr/local/etc/ironvault/agent.toml \
    history
/usr/local/sbin/ironvault-agent --config /usr/local/etc/ironvault/agent.toml \
    restore <snapshot-id> <snapshot/path> --to /tmp/restore-here
```

## Compatibility notes

- Server CLI admin commands (`hash-token`, `hash-password`, `gen-dev-certs`,
  `gen-encryption-key`, `issue-client-cert`, `cert-fingerprint`,
  `enforce-retention`, `gc`, `verify`, `list`, `rotate-key`, `mirror`) are the
  same as Linux.
- Agent file backup/restore/browse/diff and raw disk backup
  (`backup-disk --device /dev/...)` use the shared engines. Linux sysfs-based
  partition metadata probing is Linux-specific; FreeBSD raw disk backups still
  capture whole-disk images.
- Agent scheduling helpers are Linux/Windows-specific (`install-cron` uses
  `crontab`; systemd timers are Linux-only; Windows Task Scheduler is Windows-
  only). On FreeBSD use standard `cron`/rc scheduling to invoke the agent.
- Live Recovery is a separate Debian Linux boot image; FreeBSD stores raw disk
  images in the same IronVault format and they can be restored by an agent or
  tools on any platform supported by the core.
