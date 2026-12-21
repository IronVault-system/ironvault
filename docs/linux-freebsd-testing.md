# Linux distribution, Docker container, and FreeBSD server tests

Results recorded on 2026-12-21 (UTC). These are integration tests against the
real binaries, real HTTPS server, and real OS/container environments; they are
not yet automated in CI.

## Test environment

- Host: Debian GNU/Linux 13 (trixie), kernel `6.12.121+deb13-amd64`, x86_64,
  KVM enabled.
- Docker `29.10.2` (build `57d3ebd`), Docker Compose `v5.8.1`.
- QEMU `7.2.22` run inside the `ironvault-qemu-test` container with
  `-enable-kvm -cpu host`.
- Test HTTPS server: host release `ironvault-server` on
  `https://127.0.0.1:18445` with a development CA and per-agent bearer tokens.
- Linux VM and Docker-container tests used the `ironvault-agent` release binary
  built for Debian bookworm (glibc 2.36) in the `ironvault-disk-test`
  container, so the same binary could be copied into each guest. The FreeBSD
  server test also ran a host-release Linux agent as a cross-platform client.
- Artifacts/logs were kept locally under `/home/mkikets/vm-tests/` (not part of
  the repository): `images/`, `vms/{debian,arch,fedora,freebsd}/`, `docker/`.

## Bare Linux cloud VMs

Each Linux guest was booted from the upstream cloud qcow2 image with a QEMU
user-network SSH port forward and a cloud-init NoCloud `cidata` seed providing
the `tester` account and SSH key.

| Guest | Image | Kernel | Result |
| --- | --- | --- | --- |
| Debian 12 (bookworm) | `debian-12-genericcloud-amd64.qcow2` | `6.1.0-59-cloud-amd64` | pass |
| Fedora Linux 44 (Cloud Edition) | `Fedora-Cloud-Base-Generic-44-1.7.x86_64.qcow2` | `6.19.10-300.fc44.x86_64` | pass |
| Arch Linux | `Arch-Linux-x86_64-cloudimg.qcow2` | `7.3.8-arch1-1` | pass |

For each guest the same test job backed up `/tmp/ivtest/data` (two files,
excluding `*.tmp`):

1. `ironvault-agent --config agent.toml validate-config`
2. First backup, then modify `hello.txt`, then second backup
3. `history --json`, `browse <snap1> --json` and check `skip.tmp` is absent
4. `diff <snap1> <snap2> .../hello.txt` and check the `-`/`+` lines
5. `restore <snap1> .../hello.txt --to /tmp/ivtest/restore --overwrite` and
   verify the restored file content
6. `status`

Observed snapshots (both committed by the host server):

| Guest | Snapshot 1 | Snapshot 2 |
| --- | --- | --- |
| Debian 12 | `20261221T065217Z-8c06e52482061b62` | `20261221T065217Z-c10e548cab2972af` |
| Fedora 44 | `20261221T065508Z-6d0a0ecba19228e5` | `20261221T065508Z-d0269056a4cdc2cb` |
| Arch Linux | `20261221T065433Z-61153d39e8d6d418` | `20261221T065433Z-4fb00e9c67ee76d6` |

Each guest ended with `DEBIAN_VM_TEST_OK`, `FEDORA_VM_TEST_OK`, or
`ARCH_VM_TEST_OK` and the expected restored string (`hello from debian`,
`hello from fedora`, `hello from arch`).

## Linux host with Docker containers

Two real containers ran under Docker Compose (`nginx:alpine` and
`redis:7-alpine`) on a user-defined bridge network `iv-docker-net`, with
published localhost ports `18080 -> 80` and `16379 -> 6379`.

- `iv-docker-nginx` mounted bind-backed configuration
  (`data/nginx/conf/default.conf`) and static content
  (`data/nginx/html/index.html`, `assets/info.txt`) read-only. The custom
  nginx config adds `X-IronVault-Test: restored-config`.
- `iv-docker-redis` persisted to `data/redis` with AOF enabled and
  `SAVE` producing `dump.rdb`. It ran as container UID/GID `1000:1000` (matching
  the host test user, a rootless-style configuration) so the host agent could
  read the `0600` Redis files. See the ownership limitation in
  `docs/limitations.md`.
- Initial Redis state: `app:session=docker-test-session-42`,
  `app:user:1=alice`, `app:queue=[job-1, job-2, job-3]`.

The host agent (`id = "dockerhost"`, job `docker-data`, path
`/home/mkikets/vm-tests/docker/data`, exclude `*.tmp`) took two snapshots:

| Snapshot | Contents | Blocks |
| --- | --- | --- |
| `20261221T070704Z-072dba5420d85387` | 7 files, 7 dirs, 1077 bytes (initial state) | 7 new, 0 reused |
| `20261221T070706Z-55299a7592d1dcb4` | 8 files, 7 dirs, 1230 bytes (after adding `assets/extra.txt` and Redis key `app:post_snapshot`) | 3 new, 5 reused |

Disaster/recovery steps:

1. `docker compose down --remove-orphans` removed both containers and the
   network; verified nginx no longer served HTTP and the Redis container was not
   running; `rm -rf data` removed all persistent data (0 files left).
2. Restored the **first** snapshot to its original location:
   `ironvault-agent restore 20261221T070704Z-072dba5420d85387 home/mkikets/vm-tests/docker/data --to / --overwrite`
   restored 7 files, 7 directories, 1077 bytes; file modes were restored
   (`nginx` files `0664`, directories `0775`, Redis `appendonlydir` `0700`,
   Redis files `0600`).
3. Recreated both containers with `docker compose up -d`. Verification after
   recovery:
   - nginx returned HTTP 200 with header `X-IronVault-Test: restored-config`,
     the page contained `iv-docker-v1`, `assets/info.txt` matched the original
     text, and the post-snapshot `assets/extra.txt` returned HTTP 404.
   - Redis returned `app:session=docker-test-session-42`,
     `app:user:1=alice`, `app:queue` = `job-1, job-2, job-3`, no
     `app:post_snapshot`, and `DBSIZE=3`.
4. `docker compose restart` and repeated the HTTP/Redis checks: recovered state
   persisted across container restart.

Result marker: `DOCKER_CONTAINERS_TEST_OK` (two containers, restore from the
earlier of two snapshots).

## Linux server easy-installer test

`scripts/install-linux-server.sh` was tested as root inside a Debian bookworm
container (`ironvault-disk-test`) with bookworm-built release binaries mounted
from `/prebuilt` (`IRONVAULT_SERVER_BIN` / `IRONVAULT_AGENT_BIN`), because the
test workstation user has no sudo/root access on the host:

1. Default configuration (`sh scripts/install-linux-server.sh --no-start`,
   with `IRONVAULT_LISTEN=127.0.0.1:18452`):
   - created system user `ironvault` (uid 999 in the container), installed
     binaries to `/usr/local/sbin`, examples and config under `/etc/ironvault`,
     repository under `/var/lib/ironvault/repository`, and
     `/etc/systemd/system/ironvault.service`;
   - `/etc/ironvault`, `/etc/ironvault/tls`, `/var/lib/ironvault`, and the
     repository were owned by `ironvault:ironvault` mode `0700`;
     `server.toml` was `ironvault:ironvault` mode `0600`; `admin.password` and
     `agent.token` were root-owned mode `0600`;
   - `validate-config` reported 2 valid agents (`linux-agent` token +
     `admin` login/Argon2id hash);
   - the generated systemd unit had `User=ironvault`, `ExecStart` server/run
     with the generated config, restart-on-failure, and installed target.
2. Started the server manually as `ironvault` (no systemd in the container):
   health returned `{"ok":true}`; `/ui/` returned `200 text/html`; admin login
   returned `200` for `GET /api/v1/admin/config`; the agent token got `403`;
   saving retention `daily_days = 45` via admin `PUT` succeeded and rewrote
   `/etc/ironvault/server.toml` as `ironvault:ironvault` mode `0600`.
3. Generated local agent config worked: backup committed snapshot
   `20261221T134659Z-d74ad9f277384f10` (12 files, 3 dirs, 8759 bytes, 11 new
   blocks, 1 reused block, 0 errors); restore returned the 33-byte file with
   matching content; `verify` passed.
4. Re-running with `--no-start` preserved `server.toml`, `admin.password`, and
   `agent.token` hashes unchanged.
5. Fresh container with options `--encrypt --admin-login webadmin
   --admin-password new-admin-pass-789 --agent-id custom-agent
   --agent-token custom-token-123 --no-start`: generated `server.key`
   (`ironvault:ironvault`, `0600`), validated 2 agents, and wrote
   `admin.password`/`agent.token` with the supplied values. After manual start
   as `ironvault`: health `200`, `admin:admin` `401`,
   `webadmin:new-admin-pass-789` `200`, and
   `custom-token-123` `whoami` returned
   `{"agent_id":"custom-agent","scopes":["backup","read"]}`. Encrypted agent
   backup committed snapshot `20261221T134714Z-85240f0e96bc0e0c` (13 files,
   3 dirs, 8817 bytes, 12 new blocks, 1 reused block, 0 errors), restore
   matched 37 bytes, `verify` passed, and 12 block files contained `IVB1`.
6. The generated unit passed `systemd-analyze verify` (with the ExecStart path
   substituted to `/bin/true` on the host for verification). The script's
   enable/start branch was exercised in a container with a mock `systemctl`
   (`daemon-reload`, `enable ironvault`, `is-active`, `restart ironvault`,
   `--no-pager --full status ironvault` all called); a real booted systemd host
   activation was not available in this environment, so on systems without
   active systemd the script installs the unit and warns instead of claiming
   it started.

## Backup hooks and filesystem snapshot provider tests

- Agent CLI e2e tests (`apps/agent/tests/e2e.rs`):
  - `backup_hooks_run_before_and_after_scan_and_receive_environment` verifies
    hooks run before/after scan, receive `IRONVAULT_*` environment variables,
    and files created by a pre-hook are included while post-hook changes are
    not.
  - `failed_pre_hook_aborts_backup_and_runs_post_cleanup` verifies a non-zero
    pre-hook exits 1 with no snapshot committed, while post cleanup still runs.
  - `failed_post_hook_marks_committed_backup_partial` verifies the snapshot is
    committed and the command exits 2 with the hook error reported.
- Agent-ops unit tests (`crates/agent-ops/src/snapshot.rs`) inject fake
  `zfs`, `btrfs`, `lvs`, `lvcreate`, `lvremove`, `mount`, `umount`, and
  mountinfo inputs:
  - ZFS snapshot mapping through `.zfs/snapshot/...`, command sequence, and
    cleanup destroy.
  - Btrfs snapshot mapping, read-only snapshot creation, deletion, and cleanup
    when a later source fails.
  - Btrfs rejection of `snapshot_temp_dir` inside the source tree.
  - LVM snapshot lookup via mountinfo, `lvcreate --snapshot`, read-only mount,
    source-to-mount mapping, unmount, and `lvremove -f`.
- FreeBSD 15.2 VM check with the latest package: fresh install configured
  2 agents (`freebsd-agent`, `admin`); appending `pre_backup`/`post_backup`
  hooks to the generated FreeBSD `agent.toml` and running the FreeBSD agent
  committed snapshot `20261221T141327Z-6d77e7f1de35f7eb` (35 files, 14 dirs,
  60632 bytes, 33 new blocks, 2 reused blocks, 0 errors). The file created by
  the pre-hook was present in the snapshot, the post marker existed, restore
  returned the 8-byte content with matching text, and `verify` passed.
- These provider tests validate command orchestration and path mapping with
  fake tools; live ZFS/Btrfs/LVM volumes were not available in this
  environment, so real-filesystem provider execution remains untested.

## FreeBSD 15.2 server distribution

### Package and install

`scripts/build-freebsd-server.sh` cross-built `ironvault-server` and
`ironvault-agent` for `x86_64-unknown-freebsd` (FreeBSD 14.5 ABI) using
`cross 0.2.5` and the FreeBSD cross image, then packaged:

- `dist/freebsd/ironvault-freebsd-amd64.tar.gz` (6.9 MB) and `.sha256`
- `dist/freebsd/ironvault-freebsd-amd64/` staged tree

The guest was FreeBSD 15.2-RELEASE amd64 (`BASIC-CLOUDINIT` UFS qcow2) under
QEMU/KVM with 2 GiB RAM / 2 vCPUs. FreeBSD 15.2 uses `nuageinit` rather than
cloud-init; a NoCloud `cidata` seed created `tester` and installed SSH keys,
and a `runcmd` copied the key to `/root/.ssh` for root installation commands.

### Automated installer + web configuration test (fresh FreeBSD 15.2 VM, latest package)

The installer performs all standard server configuration by default: TLS dev
cert generation (or preserving an existing complete cert set), `server.toml`
with a hashed agent token plus an `admin` login/Argon2 password credential,
`agent.token`, `admin.password`, matching local `agent.toml`, validation,
`sysrc ironvault_enable=YES`, and service start/restart. Options include
`--host`, `--listen`, `--agent-id`, `--agent-token`, `--admin-login`,
`--admin-password`, `--encrypt`, `--force-config`, and `--no-start`.

On a fresh FreeBSD 15.2 VM with the latest tarball (SHA-256
`9ca150a95ef68b92e3d487d5aa1d8ed2a2bbd745ffe78b600228a035d48b639d`):

1. `sha256sum -c ironvault-freebsd-amd64.tar.gz.sha256` -> `OK`; extracted and
   ran `sh install/install.sh` with no arguments.
2. Installer output showed dev certificates generated for
   `127.0.0.1 localhost iv-freebsd`, `configuration is valid (2 agent(s))`,
   `Starting ironvault service...`, `ironvault is running as pid 1979`, and
   `web interface: https://<server>:8443/ui/`. On disk:
   - `/usr/local/etc/ironvault` and `/usr/local/etc/ironvault/tls` are owned
     by `ironvault:ironvault` mode `0700`; `server-key.pem` is `0600`.
   - `server.toml` (`ironvault:ironvault`, `0600`) contains agent
     `freebsd-agent` (`backup`, `read`, SHA-256 token hash) and agent `admin`
     (`login = "admin"`, Argon2id `password_hash`, scopes `["admin"]`).
   - `agent.token` and `admin.password` are root-owned mode `0600`; local
     `agent.toml` points at `https://127.0.0.1:8443`.
   - `service ironvault status` was running and `sockstat` showed `*:8443`.
3. Host-side HTTPS checks against the VM through QEMU hostfwd `18448 -> 8443`
   using the generated CA:
   - `/ui/`, `/`, `/ui/app.css`, `/ui/app.js` returned `200` with expected
     HTML/CSS/JS content types, `Cache-Control: no-store`, `X-Frame-Options:
     DENY`, nosniff, and strict CSP `default-src 'self'; script-src 'self'; ...`
     (HTML 6455 bytes, CSS 6116 bytes, JS 16928 bytes).
   - `GET /api/v1/admin/config` without credentials -> `401`; with the
     `freebsd-agent` bearer token -> `403`; with `admin` Basic login -> `200`.
     The JSON view listed 2 agents and sanitized flags, with no token/password
     hashes or plaintext secrets.
   - An invalid `PUT` (unknown scope `delete`) -> `400` and `server.toml` hash
     was unchanged.
   - A valid `PUT` changed retention to `daily_days = 45`, `monthly_months = 6`,
     `yearly_years = 2` and added read-only agent `webui-read` mapped to
     `freebsd-agent` with token `webui-read-token-123`; response was `saved:
     true`, `restart_required: true`. `server.toml` remained
     `ironvault:ironvault` mode `0600`, contained the new retention and agent
     id, and did not contain the plaintext token. `GET` reflected the saved
     values before restart.
   - `service ironvault restart` succeeded; `validate-config` reported 3
     agents; `admin` login remained `200`; `webui-read` `whoami` returned
     `{"agent_id":"freebsd-agent","scopes":["read"]}` and its admin config
     request returned `403`.
4. After the web save/restart, the local FreeBSD agent config still worked:
   backup committed snapshot `20261221T133933Z-88d3134315d87502` (34 files,
   14 dirs, 60604 bytes, 32 new blocks, 2 reused blocks, 0 errors), restore
   returned the 29-byte file with matching content, and `ironvault-server
   verify` passed.
5. Re-running `sh install/install.sh` with no arguments preserved
   `server.toml` (SHA-256 unchanged), preserved
   `/usr/local/etc/ironvault` ownership, restarted the service (pid 2485), and
   admin login still returned `200`.
6. `sh install/install.sh --force-config --admin-login webadmin
   --admin-password new-admin-pass-789 --agent-id custom-agent
   --agent-token custom-token-123` reused existing TLS, regenerated
   `server.toml`/`agent.toml` (valid, 2 agents), restarted (pid 2807), updated
   `admin.password` and `agent.token`; old `admin` login returned `401`, new
   `webadmin:new-admin-pass-789` returned `200`, and `custom-token-123`
   `whoami` returned `{"agent_id":"custom-agent","scopes":["backup","read"]}`.

Earlier option/encryption test on a previous VM boot (using
`--force-config --encrypt --host backup.example --agent-id custom-agent
--agent-token custom-token-123 --no-start`) also verified: warning and
preservation when `--host` is passed with existing TLS; new dev cert SAN
including `backup.example` after moving the old TLS directory aside; generated
`server.key` (`ironvault`, `0600`); `--no-start` leaving the service stopped;
manual start/status/verify; encrypted backup snapshot
`20261221T131915Z-4db47ef9db57f0f6` (39 files, 15 dirs, 62654 bytes, 37 new
blocks, 2 reused blocks, 0 errors), restore with matching content, 37 block
files containing `IVB1` encryption magic; and the `.lock` permission regression
fix in `crates/core/src/store.rs` (root-run `verify` now leaves `.lock` mode
`0666` inside the repository, and the service user can continue uploading
blocks).

Earlier rc.d fixes retained:

- rc.subr already switches to `${name}_user` (`ironvault`) via `su -m`, so
  passing `daemon -u ironvault` as well made `initgroups` fail. The rc script
  now lets rc.subr drop privileges and runs `daemon -f -S -T ironvault`.
- The daemon pid file path was moved from root-only `/var/run` to the
  `ironvault`-owned state directory, and `procname` was set to the server so
  `service ironvault status/stop` matches the child process.

### Earlier manual-configuration and cross-platform test

On an earlier VM boot, the packaged binaries and rc.d service were tested with
certificates and `server.toml` configured manually. With the FreeBSD server
running as a service, the FreeBSD agent backed up `/home/tester/data`
(excluding `*.tmp`):

- Snapshot `20261221T070403Z-5dbdea73a3abea75` (2 files, 2 dirs, 38 bytes,
  2 new blocks, 0 errors) and snapshot `20261221T070403Z-79f258c934f5f610`
  (2 files, 2 dirs, 41 bytes, 1 new block, 1 reused block, 0 errors).
- `browse` on snapshot 1 listed the two files and did not include `skip.tmp`;
  `diff` showed `-hello from freebsd` / `+hello from freebsd v2`; `restore`
  wrote 1 file (19 bytes) with matching content; `verify` reported all blocks
  verified; history persisted across `service ironvault restart`.
- Host Linux `ironvault-agent` connected through an SSH local forward to the
  FreeBSD server (adding a `linuxclient` token and restarting), committed
  snapshot `20261221T070424Z-4521b2838974417c` (2 files, 2 dirs, 53 bytes),
  browsed it, and restored `host.txt` with matching content.

## Web configuration interface tests

- Server API integration tests in `apps/server/tests/api.rs`
  (`web_ui_and_admin_config_api_require_admin_scope`,
  `admin_config_put_validates_updates_file_and_reloads_credentials`,
  `basic_login_rate_limiting_locks_out_after_repeated_failures`,
  `admin_reload_applies_external_config_changes_and_audits`,
  `sighup_reloads_agent_credentials_and_audits`) start a real TLS server and
  verify: static UI assets/CSP headers, `401` without credentials, `403` for
  `backup`/`read` tokens and a backup/read login, `403` for read-only recovery
  credentials, sanitized admin config JSON (no hashes/plaintext), rejection of
  unknown scopes and removal of the last admin login without changing the
  file, valid save with SHA-256 token hashing and Argon2id password hashing,
  preservation of unchanged hashes, mode `0600` atomic rewrite, agent and
  retention changes applied live on the running server, audit log lines with
  no secrets and mode `0600`, Basic-login lockout after five failures (`429`,
  reset on success, other logins/tokens unaffected), admin reload of external
  changes (invalid file rejected without replacing active credentials), and
  `SIGHUP` reloading agent credentials from disk with an audit event. A
  restarted server with the saved configuration also accepts new credentials
  while rejecting old ones and keeping read-only credentials read-only.
- The UI JavaScript was also exercised end-to-end against the release HTTPS
  server using jsdom (Node) with the generated CA trusted via
  `NODE_EXTRA_CA_CERTS`: wrong password rejected; admin login loaded the
  config form; changing retention to 45, adding `ui-read` (token, read scope)
  and saving updated `server.toml` without plaintext secrets; an invalid agent
  ID was rejected with an error banner and unchanged file; sign-out returned
  to the login view. Result marker: `UI_JSDOM_TEST_OK`.
- The FreeBSD VM test above exercised the embedded UI assets and admin config
  API over the VM's HTTPS listener, including saving as the unprivileged
  `ironvault` service user, invalid-update rejection, GET-after-save, service
  restart, and read-only credential authorization (`403` on admin API). That
  VM run predates the live-apply/audit/rate-limit hardening; those behaviors
  are covered by the server API tests above and by a later FreeBSD 15.2 VM
  check with the final package: admin `PUT` retention change returned `200`
  with `restart_required=false`, `/usr/local/etc/ironvault/audit.log`
  was created (ironvault, mode `0600`) with a JSON `config_saved` event,
  five wrong admin logins returned `401` and the following correct login
  returned `429`, and `service ironvault restart`/`verify` succeeded.

## Packaging, systemd VM, CI, and website checks

- Debian package (`dist/linux/ironvault_0.1.0_amd64.deb`, SHA-256
  `ff1632fe79e7bf93cc25d62b7a19ee99f032ee42e4b1fd678ee76d8bffc33502`, built
  from Debian bookworm-compatible binaries; `dpkg-deb -I` shows `Depends:
  libc6 (>= 2.34), libgcc-s1, ca-certificates`):
  - On a fresh Debian 12 cloud VM: `sudo dpkg -i` succeeded; binaries report
    `0.1.0` without glibc warnings; `sudo ironvault-setup --host 127.0.0.1
    --listen 0.0.0.0:8443 --admin-password test-admin-pass
    --agent-token test-agent-token` configured TLS/config/agent/admin files
    and started the service.
  - `systemctl is-active ironvault` -> `active`; `systemctl is-enabled` ->
    `enabled`; the unit ran `/usr/sbin/ironvault-server run --config
    /etc/ironvault/server.toml` as `ironvault`.
  - Host HTTPS health returned `{"ok":true}`; `/ui/` returned `200
    text/html`; admin config returned `200` with `linux-agent` and `admin`.
  - Agent `validate-config`, backup, and `verify` passed on the final package
    (snapshot `20261221T144809Z-09c1a292c95fc7f0`, 18 files, 7 dirs, 13228
    bytes, 13 new blocks, 4 reused blocks, 0 errors).
  - An earlier package build test on Debian 12 also verified admin `PUT`
    retention change as the unprivileged service user (`saved=true`,
    `restart_required=false`), `audit.log` mode `0600`, `systemctl restart`,
    and agent backup/restore; that build emitted a weak GLIBC_2.39 warning from
    its Debian-13-built binaries, which is why the final `.deb` is built from
    bookworm binaries with a matching `libc6 (>= 2.34)` dependency.
- RPM package (`dist/linux/ironvault-0.1.0-1.fc45.x86_64.rpm`, SHA-256
  `72182dbdc5dcd95c5868304797fb022f053d5bd3db1442aac1ddaf5aac6cae6e`):
  `scripts/package-rpm.sh` installed `rpm-build` in a Fedora container and ran
  `rpmbuild`; a fresh Fedora container installed the package with
  `rpm -ivh --nosignature`, `rpm -ql` listed binaries/unit/setup/examples/docs,
  binaries ran `--version`, and `ironvault-setup --help` worked. Real systemd
  activation of the RPM was not tested in the container (no systemd); the unit
  is identical to the `.deb` unit except installed binary paths.
- FreeBSD package (`dist/freebsd/ironvault-0.1.0.pkg`, SHA-256
  `faeec5ea80d2d8bb62b2ec6880729df6f77a6b7e5e904934bab5f8f5453b3279`):
  built on FreeBSD 15.2 with `pkg create` via `scripts/package-freebsd.sh`;
  `pkg add` installed binaries, rc.d script, examples, docs, and
  `ironvault-setup`; `ironvault-setup --admin-password test-admin-pass
  --agent-token test-agent-token` configured files and started the rc.d
  service as `ironvault`; host HTTPS health, `/ui/`, admin config, and
  `whoami` succeeded; `service ironvault restart` and `verify` passed.
- CI workflow `.github/workflows/ci.yml` defines fmt/clippy/test plus
  `.deb`, `.rpm`, and FreeBSD cross-build packaging jobs. It was not executed
  on GitHub Actions in this environment; the equivalent local commands and
  package scripts were run.
- Project website: `website/` is its own Git repository
  (`20232bf Initial IronVault project website`) with static `index.html`,
  `docs.html`, `404.html`, CSS/JS/logo assets, and a GitHub Pages workflow.
  Local HTTP preview was checked with the in-app browser: landing and docs
  pages rendered, all internal links/assets resolved, theme toggle worked, the
  unconfigured GitHub link stayed hidden, and there were no browser console
  errors. GitHub Pages deployment itself was not performed (no remote).

## Scope notes

- These tests use real upstream cloud images and containers, but are
  single-node and file-data focused. Linux VMs were not tested with Docker
  inside the guest; the Docker container test ran on the Linux host.
- FreeBSD testing covered the packaged server/agent, rc.d service, web
  configuration interface/admin API, file backup/browse/diff/restore,
  verification, and a cross-platform client. It did not exercise FreeBSD
  raw-disk backup/restore, FreeBSD scheduling helpers, or a FreeBSD Live
  Recovery image (Live Recovery remains Debian-based).
- The web UI was tested as a configuration interface (login, load/edit/save,
  validation errors, sign-out, API authorization, live agent/retention apply,
  reload/SIGHUP, audit logging, rate limiting). It is not a snapshot
  browser/restore console, and `[server]` setting changes (listen/TLS/repo/
  encryption/mTLS) still require a server restart.
- Snapshot manifests record file mode and mtime, not uid/gid ownership; see
  `docs/limitations.md`.
