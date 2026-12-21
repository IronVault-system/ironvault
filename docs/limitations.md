# Known limitations and follow-up work

This is an initial coherent increment, not a production-ready release.

## Not implemented yet

- **File ownership (uid/gid)**: snapshot manifests record file type, mode,
  mtime, size, and content hashes, but not numeric uid/gid ownership. Restore
  runs as the invoking user and creates files owned by that user with the
  stored mode. This is usually fine for user data and `0644` files, but
  root-owned or container-UID-owned files with restrictive modes may be
  unreadable by a non-root agent during backup, and after restore require a
  matching UID or an administrator `chown` (for example, a rootless-style
  Redis container running as UID 1000 matching the host user worked in the
  Docker test; a default UID 999 container writing `0600` files was not
  readable by the non-root host agent).
- **FreeBSD distribution scope**: `apps/freebsd-server` provides a cross-built
  tarball plus `install/install.sh` and an rc.d service; on FreeBSD,
  `scripts/package-freebsd.sh` builds an unsigned `ironvault-0.1.0.pkg` that
  installed and ran through `pkg add` + `ironvault-setup` in a FreeBSD 15.2
  VM (`pkg create` requires a FreeBSD host/VM). There is no hosted `pkg`
  repository or package signing. The FreeBSD tests (see
  `docs/linux-freebsd-testing.md`) covered file
  backup/browse/diff/restore, hooks, verify, service lifecycle, a Linux
  client, and the `.pkg` flow; raw-disk probing/backup, Linux/Windows-specific
  scheduling helpers, and Live Recovery remain Linux/Windows-specific (Linux
  sysfs partition probing is not available on FreeBSD, and Live Recovery is a
  Debian image).
  Private keys/encryption keys must be readable by the `ironvault` service
  user; the installer makes the `tls` directory owned by `ironvault`, but
  files generated separately as root still need `chown`.
- **Web configuration interface scope**: an embedded web UI at `/ui/`
  (`/` also serves it; `/admin` redirects there) edits `server.toml` settings:
  listen/TLS/repository/encryption/mTLS paths, revoked certificate
  fingerprints, retention policy, and agent credentials/scopes. It requires an
  `admin`-scoped `login` + `password` credential (Basic auth over HTTPS, no
  cookies or server-side sessions) and never exposes stored token/password
  hashes or plaintext secrets. Tokens are hashed with existing SHA-256 and
  passwords with Argon2id; updates are validated and written atomically with
  mode `0600`, preserving existing hashes when secret fields are left blank.
  Agent and retention changes apply immediately after save; `[server]`
  setting changes (listen/TLS/mTLS/repository/encryption/revocation list)
  require a restart. `POST /api/v1/admin/reload` and Unix `SIGHUP` reload
  agents/retention from `server.toml` on disk (invalid files are rejected;
  server settings still require restart). The server must be started with
  `--config` and be able to write the config directory; configuration
  changes/reloads append JSON-line audit events (no secrets) to sibling
  `audit.log` mode `0600`. Failed Basic logins are rate-limited per login in
  memory (5 failures/5 minutes -> 5-minute lockout, `429`; resets on restart;
  no IP-wide/distributed limiter). The UI is configuration-only: it does not
  browse/restore/delete snapshots, run GC, verify, rotate keys, or issue
  certificates; those remain CLI/server operations. `backup`/`read`
  credentials and read-only recovery credentials receive `403` on admin
  endpoints. Configuration files are still plain TOML on disk for external
  management tooling; external edits are only picked up by reload/SIGHUP or a
  restart, and external writes are not coordinated with the server's save lock
  beyond atomic file replacement.
- **Linux easy-installer scope**: `scripts/install-linux-server.sh` is a
  local-repository installer (not a distro package or remote bootstrap). It
  requires root/sudo, uses `cargo build --release --locked` when release
  binaries are missing, and generates development TLS certificates unless a
  complete certificate set already exists. It was tested as root in a Debian
  bookworm container with `--no-start`/manual service-user start, plus a mock
  `systemctl` for the enable/start branch and `systemd-analyze verify` for the
  unit; live activation on a booted systemd host was not exercised in this
  environment. On hosts without active systemd it installs the unit/config and
  prints how to start the server manually.
- **Packaging and CI scope**: `scripts/package-deb.sh`, `package-rpm.sh`, and
  `package-freebsd.sh` build unsigned local/test packages (`.deb`, `.rpm`,
  `.pkg`) containing binaries, service files, examples, and `ironvault-setup`.
  There is no hosted package repository, package signing, or automatic
  upgrade/migration mechanism. The `.deb` was tested with `dpkg -i`,
  `ironvault-setup`, real systemd activation/restart, web config save/audit,
  and agent backup/restore on a Debian 12 VM; the RPM was built in a Fedora
  container (rpm-build) and verified by installing/running binaries in a Fedora
  container (no systemd activation test there); the FreeBSD `.pkg` was built
  with `pkg create` on FreeBSD 15.2, installed via `pkg add`, configured with
  `ironvault-setup`, and tested with rc.d start/restart and web/agent checks.
  Package binaries are built for the build environment's libc/ABI (the `.deb`
  used Debian bookworm binaries and declares `libc6 (>= 2.34)`; RPM auto
  dependencies reflect the build host glibc). `.github/workflows/ci.yml` is
  provided for GitHub Actions but was not executed on GitHub in this
  environment; FreeBSD `.pkg` creation remains a FreeBSD-host/VM step.
- **Linux distribution and container coverage**: the 2026-12-21 results in
  `docs/linux-freebsd-testing.md` are integration tests that were run manually
  against upstream cloud images and two Docker containers (bind-backed data,
  rootless Redis UID), not a CI matrix across every distribution, filesystem,
  or container runtime. Linux VM tests did not run Docker inside the VMs, and
  Docker tests did not cover opaque Docker-named volumes or databases requiring
  application-coordinated snapshots.
- **Windows agent and Windows GUI**: work end-to-end in a WinApps Windows 11
  test VM (see `docs/windows-winapps.md`): CLI backup with drive-letter path
  mapping, browse, diff, alternate and original-location restore with
  preservation, status; daily Task Scheduler `install-task`/`task-status`/
  `remove-task`; native Win32 staged GUI (`apps/windows-gui`, thin presentation
  layer over `crates/agent-ops`/`core`) with Connect (configuration file or
  server URL + login & password + optional CA/job folder), Backup, Restore,
  Compare, browse, diff, and restore. Server config supports per-credential
  bearer token hashes, login + Argon2id password hashes, or optional mTLS
  client certificates. Windows-specific additions: optional VSS shadow-copy
  backups (`use_vss = true`), locked-file replacement scheduled for reboot,
  folder-picker buttons, Task Scheduler pane in the GUI, an indeterminate
  progress bar, and raw whole-disk backup (`list-disks` / `backup-disk` of
  `\\.\PhysicalDriveN` and a GUI Disk stage) whose image can be restored from
  Live Recovery (verified in VM with NTFS content and matching whole-disk hash;
  only whole-disk restore is available for Windows-captured images because
  partition metadata probing is Linux-sysfs based). Still missing: automatic
  elevation / privileged helper/service
  separation, installer/service packaging and code signing, real
  percentage/cancel progress, tree-view browser, UNC/verbatim snapshot-source
  path mapping, and physical-hardware verification. VSS is opt-in and requires
  an elevated process with the Volume Shadow Copy service; live-file backups
  remain the default.
- **Live Recovery Environment**: a bootable Debian live prototype exists
  (`docs/live-recovery.md`) with both a recovery CLI and an auto-started
  graphical recovery console (Xorg + Openbox + Tkinter: Connect, Recovery
  Points, Restore Files, Diff / Compare, Disks & Mounts, Disk Restore
  plan/confirm, Activity Log), file/directory restore into a mounted target, read-only disk
  discovery, raw `backup-disk` capture, and whole-disk/partition image
  restore with two-step target identity confirmation, block/whole-image
  verification, and mount refusal. QEMU/KVM boot, GUI auto-start/config-media
  auto-mount, live GUI xdotool interaction (Diff / Compare in the booted VM),
  and an automated serial-console in-VM test (server browse, file restore, and
  whole-disk restore to an attached virtual disk with host-side byte-for-byte
  verification) are verified; physical-hardware testing is not performed.
  Bootloader/partition-table data is covered only as raw bytes inside
  whole-disk images.
- **Not yet implemented**: automated certificate lifecycle (CSR/ACME-style
  enrollment, hot reload, automatic rotation), VSS restore or
  application-aware coordinated backups (databases/VSS writers), Windows
  privileged helper/service separation, code signing/installer, native S3 API
  replication (offsite mirroring works to a local or mounted directory),
  SQLite/PostgreSQL metadata, and real percentage/cancel progress in the
  Windows GUI.
- **Backup consistency mechanisms**: per-job `pre_backup`/`post_backup` hooks
  and native `filesystem_snapshot = "zfs" | "btrfs" | "lvm"` providers are
  implemented. Hooks are verified end-to-end in the agent e2e tests (ordering,
  environment variables, pre-hook abort with post cleanup, post-hook partial
  result). The snapshot providers were tested with injected fake `zfs`/
  `btrfs`/`lvs`/`lvcreate`/`lvremove`/`mount`/`umount` commands (command
  sequences, logical-to-snapshot path mapping, and cleanup/error cleanup);
  they were not exercised against live ZFS/Btrfs/LVM volumes in this
  environment. Provider constraints: Btrfs requires each source to be a
  subvolume root and `snapshot_temp_dir` (if configured) on the same Btrfs
  filesystem outside the source; ZFS snapshots the containing dataset and
  reads through `.zfs/snapshot`; LVM relies on Linux `/proc/self/mountinfo`,
  `/dev` block devices, and `mount -o ro` (classic LVM snapshots need
  `snapshot_size`; thin snapshots can omit it). Hooks run with the agent's
  full privileges via the platform shell, are trusted local configuration (not
  server-supplied), and have no built-in timeout/sandbox. Windows jobs can opt
  into VSS shadow-copy reads (`use_vss = true`); `use_vss` and
  `filesystem_snapshot` are mutually exclusive. Database/application
  consistency is only as good as the configured hooks; there is no built-in
  writer coordination or VSS restore integration. Windows hook execution
  (`cmd.exe /C`) is implemented and Windows binaries cross-compile, but hook
  execution was not re-tested inside the Windows VM in this increment.
- **Transport hardening**: optional mutual TLS is implemented: server
  `client_ca_file` requires CA-signed client certificates (agent/recovery
  `client_cert_file` + `client_key_file`), and
  `revoked_client_cert_sha256` rejects revoked certificate fingerprints at TLS
  handshake time. Client certificates are issued by the admin CLI
  (`issue-client-cert`, using a CA key such as the dev `ca-key.pem`), rotation
  is issue-new -> deploy -> add old fingerprint to the revocation list ->
  restart server. There is no online enrollment protocol, CRL/OCSP, hot config
  reload, or automatic rotation; bearer tokens/passwords can still be replayed
  if stolen (defense in depth is mTLS + credential).
- **Per-source/job authorization**: tokens are scoped to `backup`/`read` for
  the agent identity; finer per-job or per-path restrictions are not enforced.
- **Concurrency limits** are not implemented; upload bandwidth can be limited
  client-side with `bandwidth_limit_kib_per_sec` (throttles after each block
  upload, not a token bucket).
- **Block-level resume/retry**: the client retries idempotent HTTP requests
  with exponential backoff (429/5xx/transient connection errors, respecting
  small Retry-After values). Rerunning an interrupted backup naturally resumes
  because existing blocks are skipped via existence checks; there is no
  persistent checkpoint file for a single run, and orphaned uploaded blocks
  are reclaimed by GC.
- **Snapshot deletion API/admin UX**: retention is enforced via config/CLI and
  automatically after commits; the web configuration UI edits the retention
  policy but does not browse/delete snapshots or run GC.
- **Explicit long-term pin records**: monthly/yearly pins are recomputed
  deterministically; pinning `partial` snapshots is avoided for pins.
- **Repository metadata backup/replication**: `ironvault-server mirror`
  copies committed manifests, snapshot IDs/timestamps, and referenced blocks
  idempotently to another repository directory (mounted offsite/NFS/SMB or
  local disk), optionally re-encrypting for a destination key. It is
  admin-triggered, not a continuous background replication scheduler, and has
  no native S3 SDK integration (use a mounted S3 gateway or sync the mirror
  directory).
- **SQLite/PostgreSQL metadata**: manifests are JSON files; GC and listing
  scan them (fine for small/medium single-node deployments).
- **Manifest size**: large trees produce large JSON manifests (body limit
  64 MiB).
- **Windows path mapping** for snapshot paths is designed but untested.
- **mtime application**: uses `filetime` (deprecated helper) and sets mtime on
  files/dirs; symlink mtimes are not preserved. Directory permissions are
  applied deepest-first to avoid read-only parent issues.
- **Restore atomicity** relies on same-directory rename. On Windows, when the
  destination is locked, replacement is scheduled with
  `MoveFileExW(MOVEFILE_DELAY_UNTIL_REBOOT)` and listed as pending reboot in
  the restore output; actual replacement occurs on the next reboot. Cross-
  filesystem semantics are unchanged.
- **Diff** loads both files fully (limit 1 MiB). Text/UTF-8 files get a unified
  diff; JSON (content detected), CSV/TSV (by extension), and XML (content or
  extension) get structured path/cell/attribute change summaries. No rename
  detection, no streaming diff beyond the 1 MiB limit, and XML parsing is a
  lightweight structural tokenizer (comments/processing instructions skipped;
  namespace-aware/XSD/DTD semantics not modelled).
- **Encryption at rest**: optional server-side block encryption is available
  by setting `server.encryption_key_file` (generate with
  `ironvault-server gen-encryption-key --out server.key`). Blocks are
  compressed then encrypted with XChaCha20-Poly1305 (`IVB1` magic + random
  24-byte nonce + ciphertext). Snapshot manifests, snapshot IDs, file paths,
  and block hashes in manifests are NOT encrypted; the key file must be kept
  secret and backed up separately, and losing it makes blocks unrecoverable.
  This is online server-side encryption, not client-side end-to-end encryption.
  `ironvault-server rotate-key --config ... --new-key-file ...` re-encrypts all
  blocks offline (server should be stopped) via a verified staging-directory
  atomic swap; update `server.encryption_key_file` and restart afterwards.
  `mirror` can write to a destination with a different key or no key (plaintext
  destination is an explicit operator choice).
- **Logs**: server/agent use minimal stdout/stderr output; no structured
  logging or log rotation yet. Client retry/backoff is not currently logged
  with per-attempt detail.

## Security boundaries and honest claims

- A compromised agent can upload unwanted new snapshots and blocks, but cannot
  delete, overwrite, or change retention of already committed snapshots via
  the API.
- Backup upload permission does not imply delete permission. Restore `read`
  scope is separate and limited to snapshots owned by that agent identity.
- **Immutability here is application-level.** A compromised server process or
  server root administrator can modify/delete repository files, and physical
  destruction of the repository loses data. Ransomware-proof claims require
  storage-level immutability, separate admin credentials, and offline/offsite
  copies, which are not provided by this application alone.
- Self-signed/dev certificates from `gen-dev-certs` are for local testing;
  use organizational PKI in any real deployment.
