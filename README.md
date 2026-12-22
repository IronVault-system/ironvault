# IronVault

> Working title, provisional. See `ai-agent-project-instructions.md` for the
> product direction and constraints.

IronVault is an open-source backup and recovery system built around reliable
backup history and recovery. This repository contains the first coherent
increment of the product: a shared Rust core, an HTTPS backup server, and
Linux/FreeBSD/Windows agents that can back up, browse, diff, and restore
snapshots with server-authoritative retention and safe garbage collection.

> **AI-assisted development disclosure:** IronVault's code, tests,
> documentation, packaging, and website were produced with substantial
> assistance from AI coding agents (including OpenCode agents powered by
> DeepSeek models). AI-generated changes can contain mistakes: review, test
> restores, and perform a security review before production use. See
> [AI_DISCLOSURE.md](AI_DISCLOSURE.md) for details.

## Easy installation

### Linux server — one-command installer

```bash
sudo ./scripts/install-linux-server.sh
```

The script builds release binaries with Cargo if `target/release/ironvault-server`
or `ironvault-agent` is missing (see [Build and test](#build-and-test) for
prerequisites), then:

- installs binaries to `/usr/local/sbin` and creates the `ironvault` system user;
- creates `/etc/ironvault` (config) and `/var/lib/ironvault/repository` (data);
- generates development TLS certificates (or preserves an existing complete set);
- writes `server.toml` with a hashed agent token, an `admin` login + Argon2id
  password for the web UI, local `agent.toml`, `agent.token`, and
  `admin.password` (secret files mode `0600`);
- validates the configuration, installs `/etc/systemd/system/ironvault.service`,
  and enables/starts it when systemd is active.

After installation:

- Web configuration UI: `https://<server>:8443/ui/` — sign in as `admin` with
  the password from `sudo cat /etc/ironvault/admin.password`. Saved changes
  require `sudo systemctl restart ironvault`.
- Local CLI agent config: `/etc/ironvault/agent.toml` (token in
  `/etc/ironvault/agent.token`).
- Server config: `/etc/ironvault/server.toml`; logs:
  `journalctl -u ironvault -f`; status: `systemctl status ironvault`.

Typical options (run `./scripts/install-linux-server.sh --help` for all):

```bash
# Include an extra DNS name/IP in generated development TLS certificate SANs:
sudo ./scripts/install-linux-server.sh --host backup.example

# Generate server.key and enable repository encryption at rest:
sudo ./scripts/install-linux-server.sh --encrypt

# Choose the web admin login/password or listen address:
sudo ./scripts/install-linux-server.sh --listen 0.0.0.0:8443 \
    --admin-login admin --admin-password "$(openssl rand -hex 32)"

# Configure only (do not enable/start the systemd service):
sudo ./scripts/install-linux-server.sh --no-start

# No systemd unit (for example in containers):
sudo ./scripts/install-linux-server.sh --no-systemd --no-start
```

Re-running the installer preserves an existing `server.toml` unless
`--force-config` is given. Use real organizational PKI certificates in
production; generated development certificates are for testing.

### FreeBSD server — one-command installer

```bash
tar -xzf ironvault-freebsd-amd64.tar.gz
cd ironvault-freebsd-amd64
sudo sh install/install.sh
```

This configures TLS, `server.toml` (agent token + `admin` login/password),
`agent.token`, `admin.password`, local `agent.toml`, the rc.d service, and
starts it. Open `https://<server>:8443/ui/` and sign in as `admin` with the
password from `sudo cat /usr/local/etc/ironvault/admin.password`. See
`apps/freebsd-server/README.md` for options and details.

### Distribution packages

Build OS-native packages for the same binaries and `ironvault-setup` helper
(see `packaging/README.md`):

```bash
./scripts/package-deb.sh        # -> dist/linux/ironvault_0.1.0_amd64.deb
./scripts/package-rpm.sh        # -> dist/linux/ironvault-0.1.0-1.*.x86_64.rpm
sh scripts/package-freebsd.sh   # -> dist/freebsd/ironvault-0.1.0.pkg (on FreeBSD)
```

After installing a package, run `sudo ironvault-setup` (Linux) or
`sudo ironvault-setup` (FreeBSD) to generate TLS/config/credentials and start
the service. Local-build packages are unsigned. Project website:
<https://ironvault-system.github.io/> (source:
<https://github.com/IronVault-system/IronVault-system.github.io>).

## Screenshots

Screenshots are from the recorded Windows 11 and Live Recovery VM test runs.

### Windows desktop app

| Backup workspace | Restored Windows disk |
| --- | --- |
| ![IronVault Windows desktop app backup workspace](docs/images/windows-gui.jpg) | ![Windows 11 desktop after booting a 64 GiB restored disk](docs/images/windows-restored-desktop.jpg) |

### Live Recovery environment

| Recovery points | Restore files |
| --- | --- |
| ![Live Recovery recovery points](docs/images/live-gui.png) | ![Live Recovery restore files](docs/images/live-restore-files.png) |
| ![Live Recovery diff compare](docs/images/live-diff.png) | ![Live Recovery whole-disk restore plan](docs/images/live-disk-plan.png) |

### 2 GiB randomized-disk storage test

A 2 GiB Windows VHD filled with 24 high-entropy mixed-type files (2,010 MiB
of data, ~21 MiB free) was captured with `backup-disk`, restored through Live
Recovery, and verified byte-for-byte. The first snapshot stored 2,059,036,035
bytes (1.918 GiB / 95.9% of the raw disk) in the repository; compression and
deduplication saved 4.1% because the synthetic payloads were deliberately
incompressible. See `docs/windows-2gb-disk-test.md` for the full analysis.

| Disk usage | All 24 files (names only) |
| --- | --- |
| ![IVOPT2G (G:) with 21.0 MB free of 1.99 GB](docs/images/windows-2gb-disk-usage.png) | ![All 24 randomized files listed in Windows Explorer](docs/images/windows-2gb-disk-files.png) |

| Details (top) | Details (bottom) |
| --- | --- |
| ![File types and sizes on the 2 GiB disk](docs/images/windows-2gb-disk-details.png) | ![Remaining file sizes at the bottom of the list](docs/images/windows-2gb-disk-details-bottom.png) |

### MySQL structured-data storage test

A Windows MySQL 8.4.7 `shopdb` database with 14.9 million rows across five
tables was dumped to a 2.02 GiB `shopdb.sql` file on a nearly full 2 GiB VHD
(9.16 MiB free), and the 4 GiB InnoDB data directory was captured as a second
disk snapshot. Both ordinary structured workloads compressed strongly:
the SQL dump disk stored 288,266,808 bytes (274.91 MiB / 13.4% of the 2 GiB
disk, 86.6% saved), and the InnoDB data disk stored 708,076,416 bytes
(675.27 MiB / 16.5% of the 4 GiB disk, 83.5% saved). Both disks were
restored through Live Recovery in QEMU/KVM and verified byte-for-byte: the
2 GiB SQL dump disk restored in 212 s with whole-disk SHA-256 and
`shopdb.sql` SHA-256 matches; the 4 GiB InnoDB data disk restored in 150 s
(2m 30s) with whole-disk SHA-256 matching the manifest hash and all 180
restored `mysql-data` files matching the source hashes. See
`docs/windows-mysql-storage-test.md`.

| MySQL disks (dump + InnoDB data) | SQL dump file on the 2 GiB disk |
| --- | --- |
| ![Windows Explorer This PC showing IVMYSQLDATA (M:) with 124 MB free of 3.99 GB and IVMYSQLDUMP (N:) with 9.16 MB free of 1.99 GB](docs/images/windows-mysql-disk-usage.png) | ![Windows Explorer list view showing shopdb.sql, 2,070,377 KB, on IVMYSQLDUMP (N:) without file contents](docs/images/windows-mysql-dump-files.png) |

| MySQL data directory files | `shopdb` InnoDB tablespace files |
| --- | --- |
| ![Windows Explorer details view of the MySQL data directory showing files and directories without contents](docs/images/windows-mysql-data-dir.png) | ![Windows Explorer details view of the shopdb InnoDB files events.ibd, order_items.ibd, orders.ibd, customers.ibd, and products.ibd without contents](docs/images/windows-mysql-shopdb-files.png) |

## Status

Implemented and tested on Linux, Windows 11 (VM), and FreeBSD 15.2 (VM) as
noted below:

- `crates/core` — shared backup format v1, content-defined chunking (FastCDC),
  SHA-256 block/file hashes, Zstandard block compression, snapshot manifests,
  on-disk repository storage, retention policy, mark-and-sweep GC, backup
  scanning/upload engine, restore engine, text-like file diff, strict TOML
  config validation.
- `crates/client` — shared HTTPS client for the agent API (`BlockSink`,
  snapshot-scoped `BlockReader`), used by both the CLI agent and recovery tool.
- `crates/agent-ops` — shared non-UI agent operations (job lock + backup run
  reports, history, browse, diff, restore) and Windows Task Scheduler
  `schtasks` helpers, used by both the CLI agent and Windows GUI.
- `apps/server` — HTTPS (TLS) agent API with per-agent bearer token hashes or
  login + Argon2id password authentication and separate `backup`/`read`/`admin`
  scopes, optional mutual TLS client-certificate authentication (`client_ca_file`,
  CA-signed client certificates via `issue-client-cert`, SHA-256 fingerprint
  revocation list), optional repository encryption at rest
  (XChaCha20-Poly1305 blocks with a server-side key file), atomic snapshot
  commits, automatic retention enforcement after commit, local admin CLI for
  retention, GC, verification, listing, token/password hashing, encryption-key
  generation, client-certificate issuance/fingerprinting, dev certificate
  generation, offline encryption-key rotation (`rotate-key`), and repository
  mirroring/replication (`mirror`) to local or mounted offsite storage.
- `apps/server/web` — embedded web configuration interface served on the same
  HTTPS listener at `/ui/` (`/` and `/admin` also reach it): self-hosted
  HTML/CSS/JS with strict CSP, admin-scoped login + password (HTTP Basic over
  HTTPS, credentials kept in page memory only), editing of server paths,
  retention policy, and agent credentials/scopes. New tokens are hashed with
  SHA-256 and new passwords with Argon2id; updates are validated, preserve
  unchanged hashes, require an admin login credential, and atomically rewrite
  `server.toml` (mode `0600`). Saved changes require a server restart; the
  admin API never returns stored hashes or plaintext secrets, and
  `backup`/`read` (including read-only recovery) credentials receive `403`.
- `apps/agent` — Linux/FreeBSD/Windows CLI agent: `backup`, `backup-disk` (raw
  disk/partition image capture), `status`, `history`, `browse`, `diff`,
  `restore`, `validate-config`, Windows Task Scheduler `install-task`/
  `remove-task`/`task-status`, Linux `install-cron`/`remove-cron`/
  `install-systemd-timer`; optional Windows VSS shadow-copy backups
  (`use_vss = true`), optional pre/post backup hooks (`pre_backup`,
  `post_backup`) for application dumps/quiescing and cleanup, optional native
  filesystem snapshot providers (`filesystem_snapshot = "zfs" | "btrfs" |
  "lvm"`) that read a temporary read-only snapshot while preserving original
  source paths in manifests, raw whole-disk backup of Windows physical drives
  (`backup-disk --device \\.\PhysicalDriveN`, `list-disks`), locked-file
  replacement scheduled for reboot, per-job locking, local run reports,
  optional upload bandwidth limit (`bandwidth_limit_kib_per_sec`), HTTP
  retry/backoff for transient failures, machine-readable exit codes.
- `apps/live-recovery` — recovery CLI (`ironvault-recovery`), graphical
  recovery console (`ironvault-recovery-gui`, auto-started with Xorg +
  Openbox on the live VGA console) and Debian live image build (see
  `docs/live-recovery.md`): `history`, `browse`, `diff`, `restore` into a
  mounted target, `disks` discovery, mount/unmount helpers, `restore-disk`
  plan/confirm workflow for whole-disk or partition images, mount/overwrite/
  preservation safety checks, plus Docker/QEMU build and boot-test scripts
  (`scripts/build-live-iso.sh`, `scripts/test-live-iso-qemu.sh`,
  `scripts/test-live-recovery-e2e.sh`).

- Windows test builds (`dist/windows/ironvault-agent.exe` CLI and
  `dist/windows/ironvault-gui.exe` native Win32 GUI, cross-compiled) verified
  inside a WinApps Windows 11 VM: backup with drive-letter path mapping
  (`C:\...` -> `C/...`), optional VSS consistency, browse, diff,
  alternate/original restore with preservation, Task Scheduler
  `install-task`/`task-status`/`remove-task`, GUI backup/browse/diff/restore
  flows, **whole-disk raw backup from `\\.\PhysicalDriveN`**
  (`backup-disk` / `list-disks` CLI and GUI Disk page), and restore of a
  Windows physical-disk image inside the Live Recovery environment with
  NTFS content verified (see `docs/windows-winapps.md`); near-full 2 GiB
  randomized-disk storage test measured 1.918 GiB repository usage and
  byte-for-byte recovery of all 24 files (see `docs/windows-2gb-disk-test.md`);
  MySQL 8.4.7 structured-data backup measured 288,266,808 bytes for a
  near-full 2 GiB SQL dump disk and 708,076,416 bytes for a 4 GiB InnoDB data
  disk, with byte-for-byte Live Recovery restore of the SQL dump disk (see
  `docs/windows-mysql-storage-test.md`).

- Linux distribution and Docker-container tests (2026-12-21, see
  `docs/linux-freebsd-testing.md`): bookworm-built Linux agent validated,
  backed up, browsed, diffed, and restored data in bare Debian 12, Fedora 44,
  and Arch Linux cloud VMs under QEMU/KVM. On the Linux Docker host, an
  `nginx:alpine` container and a `redis:7-alpine` container with persistent
  data were snapshotted twice; both containers, their network, and all data
  were then destroyed, an earlier snapshot restored, containers recreated, and
  nginx HTTP content plus Redis keys verified (including after restart).

- FreeBSD server distribution (`apps/freebsd-server`, built by
  `scripts/build-freebsd-server.sh`): cross-compiled `ironvault-server` and
  `ironvault-agent` for `x86_64-unknown-freebsd` packaged as
  `dist/freebsd/ironvault-freebsd-amd64.tar.gz` with a configuring
  `install/install.sh`, rc.d service, and example configs. The installer now
  performs all standard server setup in one run: TLS (dev certs generated when
  no complete cert set exists, existing certs preserved), `server.toml` with a
  hashed agent token and an `admin` login + Argon2id password hash for the web
  configuration interface (`admin.password` mode `0600`), `agent.token`,
  matching local `agent.toml`, validation, `sysrc ironvault_enable=YES`, and
  service start/restart; the config directory is owned by `ironvault` (mode
  `0700`) and `server.toml` is `0600` so the web UI can save changes. Options
  include `--host`, `--listen`, `--agent-id`, `--agent-token`, `--admin-login`,
  `--admin-password`, `--encrypt`, `--force-config`, and `--no-start`. Tested
  on a fresh FreeBSD 15.2-RELEASE VM: checksum/install, automated configuration
  and local agent backup/restore, web UI static assets and admin config
  read/save via the server (`/ui/`, `/api/v1/admin/config`), reload after
  service restart, re-run config preservation, flags/encryption/admin tests,
  rc.d lifecycle, `verify`, and a Linux host agent talking to the FreeBSD
  server.

- Packaging, hardening, CI, and website: `scripts/package-deb.sh`,
  `scripts/package-rpm.sh`, and `scripts/package-freebsd.sh` produce unsigned
  `.deb`, `.rpm`, and FreeBSD `.pkg` packages with an `ironvault-setup` helper;
  `.deb` installation + setup + systemd activation was tested on a Debian 12
  VM, `.rpm` install/run in Fedora, and `.pkg` install/setup/rc.d in a FreeBSD
  15.2 VM. Admin hardening includes Basic-login rate limiting/lockout, JSON-line
  config audit logging, live agent/retention apply, reload endpoint, and
  SIGHUP reload. `.github/workflows/ci.yml` runs tests and package builds on
  GitHub Actions. Project website:
  <https://ironvault-system.github.io/> (source repository
  `IronVault-system/IronVault-system.github.io`).

Not yet implemented (see `docs/limitations.md`):

- Built-in application-aware backup recipes/writer coordination beyond hooks;
  a full admin dashboard beyond the configuration web UI (snapshot browsing/
  restore/GC actions and session management are not implemented; `[server]`
  settings still require a restart); online certificate enrollment/TLS hot
  reload/automatic rotation (mTLS issuance, deployment and fingerprint
  revocation are CLI/config driven); Windows privileged helper/service
  separation; code signing of installers/packages; a hosted apt/yum/pkg
  repository; native S3 API replication (offsite `mirror` currently writes to
  a local or mounted directory); SQLite/PostgreSQL metadata; real
  percentage/cancel progress in the Windows GUI; uid/gid ownership preservation
  in snapshots; a FreeBSD Live Recovery image; and physical-hardware testing.

Rust was not installed on the workstation, so a user-local toolchain was
installed with rustup (`~/.cargo/bin`).

## Repository layout

```text
crates/core/        shared format, repository, retention, backup/restore/diff
crates/client/      shared HTTPS API client
apps/server/        HTTPS server + admin CLI + embedded web configuration UI
apps/agent/         Linux/Windows CLI agent
apps/windows-gui/   native Win32 GUI (presentation layer over agent-ops)
apps/live-recovery/ recovery CLI + Debian live image build files
apps/freebsd-server/ FreeBSD server/agent rc.d service, installer, example configs
docs/               format, protocol, architecture, live recovery, limitations,
                    Linux/Docker/FreeBSD test notes
examples/           example server and agent TOML configs
packaging/          Linux/FreeBSD package helpers, examples, and docs
website/            standalone GitHub Pages site (separate repository)
scripts/            easy Linux installer, package builds, demo, docker
                    test/build, live ISO build + QEMU boot test, FreeBSD build
.github/workflows/  CI workflow (fmt, clippy, tests, package builds)
```

## Build and test

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --workspace
cargo test --workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
```

Docker-based test (rebuilds and runs the full workspace test suite in a
container):

```bash
./scripts/docker-test.sh
```

Build the runtime container image (server + agent binaries):

```bash
./scripts/docker-build.sh
```

Live recovery ISO and QEMU tests (see `docs/live-recovery.md`):

```bash
./scripts/build-live-iso.sh        # -> dist/live/ironvault-recovery.iso
./scripts/test-live-iso-qemu.sh    # boots ISO in QEMU/KVM, checks serial login
./scripts/test-live-recovery-e2e.sh  # interactive in-VM config/history/browse/restore/restore-disk
```

Windows test preparation (see `docs/windows-winapps.md`):

```bash
./scripts/build-windows-agent.sh   # -> dist/windows/ironvault-agent.exe
```

FreeBSD server distribution (requires Docker + `cross`; see
`docs/linux-freebsd-testing.md`):

```bash
./scripts/build-freebsd-server.sh  # -> dist/freebsd/ironvault-freebsd-amd64.tar.gz
```

Linux VM, Docker-container, and FreeBSD test results are recorded in
`docs/linux-freebsd-testing.md`.

## Releases (GitHub Actions)

Pushing any tag triggers `.github/workflows/release.yml`, which runs the test
suite and builds release artifacts:

- Debian/Ubuntu `.deb` (built inside Debian bookworm for broad glibc compatibility)
- Fedora/RHEL `.rpm`
- Windows CLI agent + desktop GUI (`ironvault-windows-x64.zip` and `.exe` files)
- FreeBSD server/agent tarball (`ironvault-freebsd-amd64.tar.gz`) and, when the
  FreeBSD VM packaging step succeeds, FreeBSD `.pkg` (`ironvault-<version>.pkg`)
- Bootable Debian Live Recovery ISO (`ironvault-recovery.iso`)
- Combined `SHA256SUMS.txt` plus individual checksum files

Release vs. prerelease rules:

- A **final semver tag on `main`**, for example `v0.2.0` (or `0.2.0`), creates
  a full GitHub Release.
- **Every other tag** is published as a **prerelease** — tags on commits not in
  `main`, tags with pre-release suffixes such as `v0.2.0-rc1` or `-beta`, and
  non-semver tags.

```bash
# Full release (tag commit must be on main, final semver):
git tag v0.2.0
git push origin v0.2.0

# Prerelease examples:
git tag v0.2.0-rc1
git push origin v0.2.0-rc1
```

The workflow creates/updates the GitHub Release for the tag and uploads all
artifacts. Packages and binaries are unsigned build artifacts; verify checksums.
The Live Recovery ISO build is the longest job (Debian live-build in Docker),
and the FreeBSD `.pkg` step runs in a FreeBSD 15.2 VM via
`vmactions/freebsd-vm@v1` (non-fatal if packaging fails; the tarball is always
uploaded).

## Quick start (local demo)

The scripted demo creates a temporary server, runs two backups with a change
in between, shows a diff, restores the earlier version, and runs GC:

```bash
./scripts/demo.sh
```

Manual setup:

```bash
# 1. Development CA + server certificate (use real PKI in production)
target/debug/ironvault-server gen-dev-certs --dir /tmp/iv/tls --host 127.0.0.1

# 2. Hash an agent bearer token (or a login password, Argon2id) for server.toml
printf 'my-long-random-token\n' | target/debug/ironvault-server hash-token
printf 'my-login-password\n' | target/debug/ironvault-server hash-password

# 3. Optional: generate a repository encryption-at-rest key file and add
#    `encryption_key_file = "/tmp/iv/server.key"` to [server] in server.toml.
target/debug/ironvault-server gen-encryption-key --out /tmp/iv/server.key
```

Write `server.toml` (see `examples/server.toml`) and start:

```bash
target/debug/ironvault-server validate-config --config /tmp/iv/server.toml
target/debug/ironvault-server run --config /tmp/iv/server.toml
```

Write `agent.toml` (see `examples/agent.toml`), then:

```bash
target/debug/ironvault-agent --config /tmp/iv/agent.toml validate-config
target/debug/ironvault-agent --config /tmp/iv/agent.toml backup --job docs
target/debug/ironvault-agent --config /tmp/iv/agent.toml history
target/debug/ironvault-agent --config /tmp/iv/agent.toml browse <snapshot-id>
target/debug/ironvault-agent --config /tmp/iv/agent.toml diff <old-snapshot> <new-snapshot> <path>
target/debug/ironvault-agent --config /tmp/iv/agent.toml restore <snapshot-id> <path> --to /tmp/restore-here
```

## Web configuration interface

Add an admin-scoped login + password credential to `server.toml` (generate the
Argon2id hash with `ironvault-server hash-password`):

```toml
[[agents]]
id = "admin"
login = "admin"
password_hash = "$argon2id$..."   # from hash-password
scopes = ["admin"]
```

Start the server with `run --config /path/to/server.toml` and open
`https://<server>:8443/ui/` (or `/`; `/admin` redirects to `/ui/`). The
embedded UI edits server paths, retention policy, and agent credentials/scopes
and saves validated changes atomically to `server.toml` (mode `0600`); the
config directory must be writable by the server process. Retention and agent
credential changes apply immediately; changes to `[server]` settings
(listen/TLS/mTLS/repository/encryption/revocation list) require a server
restart. `POST /api/v1/admin/reload` or Unix `SIGHUP` reloads agents/retention
after external edits, and config changes/reloads append JSON-line audit events
(no secrets) to sibling `audit.log` mode `0600`. Five consecutive failed
Basic logins for the same login name lock that login for 5 minutes (`429`).
Read-only recovery and backup/read credentials cannot access the admin API
(`403`). See `docs/protocol.md` for the admin API and security details.

## Backup hooks and filesystem snapshots

Per-job hooks and optional native filesystem snapshot providers add
consistency for applications and mounted filesystems:

```toml
[[jobs]]
name = "postgres-and-dumps"
paths = ["/var/lib/postgresql", "/var/backups/ironvault"]
exclude = ["*.tmp"]
pre_backup = ["timeout 300 pg_dump -Fc --file /var/backups/ironvault/app.dump appdb"]
post_backup = ["rm -f /var/backups/ironvault/app.dump"]

# Optional native snapshot provider: "none" (default), "zfs", "btrfs", or "lvm".
filesystem_snapshot = "zfs"
# Btrfs snapshot target directory (same filesystem, outside source) or LVM
# mount root (defaults to the system temp directory):
# snapshot_temp_dir = "/var/tmp/ironvault-snapshots"
# LVM size for classic snapshots (thin snapshots may omit):
# snapshot_size = "1G"
```

- Hooks run in order via `/bin/sh -c` on Unix and `cmd.exe /C` on Windows with
  the agent's privileges. Environment variables: `IRONVAULT_AGENT_ID`,
  `IRONVAULT_JOB`, `IRONVAULT_RUN_ID`, `IRONVAULT_HOOK`, and
  `IRONVAULT_HOOK_INDEX`.
- A failed `pre_backup` hook aborts the job before snapshot/scan (post hooks
  still run for cleanup). A failed `post_backup` hook after a successful scan
  marks the run partial while preserving any committed snapshot. Hooks have no
  built-in timeout; wrap long-running commands with `timeout` if needed.
- `filesystem_snapshot = "zfs"` snapshots the dataset containing each source
  and reads through `.zfs/snapshot/<name>`, then destroys the temporary
  snapshot.
- `filesystem_snapshot = "btrfs"` requires each source path to be a Btrfs
  subvolume root; it creates a read-only subvolume snapshot (under the source
  parent, or `snapshot_temp_dir` which must be on the same Btrfs filesystem
  outside the source) and deletes it afterward.
- `filesystem_snapshot = "lvm"` locates the mounted block device containing
  each source via `/proc/self/mountinfo`, creates an LVM snapshot LV, mounts it
  read-only under the temp root, maps sources into the mounted snapshot, then
  unmounts and removes the LV.
- Providers require the corresponding tools (`zfs`, `btrfs`, `lvs`/`lvcreate`/
  `lvremove`, `mount`/`umount`) and privileges. Provider setup failures abort
  before scanning; cleanup failures are reported and mark the run partial.
  `use_vss = true` and `filesystem_snapshot` are mutually exclusive.

Local admin CLI operations (not exposed over HTTP; the web UI only reads and
saves `server.toml`):

```bash
target/debug/ironvault-server enforce-retention --config /tmp/iv/server.toml --gc
target/debug/ironvault-server gc --config /tmp/iv/server.toml
target/debug/ironvault-server verify --config /tmp/iv/server.toml
target/debug/ironvault-server list --config /tmp/iv/server.toml
# Offline key rotation (stop server; use new key afterwards in server.toml):
target/debug/ironvault-server rotate-key --config /tmp/iv/server.toml \
    --new-key-file /tmp/iv/new-server.key
# Replicate snapshots/blocks to a second repository directory:
target/debug/ironvault-server mirror --config /tmp/iv/server.toml \
    --to /tmp/iv/offsite-repo
```

## Agent exit codes

| Code | Meaning |
| ---- | ------- |
| 0    | Success |
| 1    | Runtime failure |
| 2    | Backup completed partially (snapshot committed as `partial`) |
| 3    | Configuration error |

## Key design decisions (provisional)

- **SHA-256** for block and whole-file hashes, centralized in
  `crates/core/src/hash.rs`. Alternative: BLAKE3 (faster, but less ubiquitous
  tooling); revisit after benchmarking and interoperability review.
- **FastCDC 2020** content-defined chunking with 64 KiB min / 256 KiB average /
  1 MiB max, so insertions only change nearby blocks.
- **Zstandard** (level 3) on stored blocks; server compresses after verifying
  the plaintext block hash. Compression is an optimization; snapshot format
  does not depend on it. Optional server-side encryption at rest wraps the
  compressed block in XChaCha20-Poly1305 (`IVB1` magic + per-block 24-byte
  nonce) when `server.encryption_key_file` is configured; manifests and paths
  remain unencrypted. `rotate-key` re-encrypts blocks offline into a staging
  directory and swaps atomically after verifying every block;
  `mirror --encryption-key-file` can replicate to a repository with a
  different key.
- **Filesystem repository with atomic renames and an advisory lock** instead
  of SQLite for this first increment. Manifests are complete, immutable JSON
  files; a lock serializes commits, blocks, retention, and GC. SQLite can be
  added later if concurrent multi-process metadata queries need it.
- **Bearer tokens hashed or login + Argon2id password hashes in server
  config**, separate `backup` and `read` scopes, TLS required, optional mTLS
  client certificates (CA-verified with SHA-256 fingerprint revocation list) for
  defense in depth.
- **Deterministic server retention** over committed snapshots (daily window +
  latest complete snapshot per recent month/year) rather than mutable pin
  state. Agents have no delete/modify API.
- **Snapshot-scoped block downloads** so a `read` credential can only fetch
  blocks referenced by a snapshot it owns.

See `docs/architecture.md`, `docs/format.md`, and `docs/protocol.md` for details.
