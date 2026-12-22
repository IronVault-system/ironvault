# Windows testing via WinApps (experiment in progress)

The Windows agent/GUI is not implemented yet, so a Windows test environment was
prepared with [WinApps](https://github.com/winapps-org/winapps) (Docker +
`ghcr.io/dockur/windows` with KVM) to evaluate Windows runs and later host the
Windows agent/GUI build.

## Host setup performed

- Host Prerequisites checked: `/dev/kvm` accessible, Docker + Compose
  (`v5.8.1`), X11 desktop session, 15 GiB RAM, ~795 GiB free disk.
- Cloned WinApps to `/home/mkikets/winapps`.
- Started the WinApps Docker Compose stack (`docker compose -f
  compose.yaml up -d`):
  - container `WinApps`, `ghcr.io/dockur/windows:latest`
  - Windows 11 download/install into Docker volume `winapps_data`
  - VNC web console on `http://127.0.0.1:8006`
  - RDP forwarding on `127.0.0.1:3389`
  - default VM credentials in `compose.yaml`: `MyWindowsUser` /
    `MyWindowsPassword`, 4 GiB RAM, 4 CPU cores, 64 GiB disk
  - host `${HOME}` mounted into Windows as `\\host.lan\Data` (shared folder)
- Wrote `~/.config/winapps/winapps.conf` with the matching Docker/RDP settings.
- Host lacked system FreeRDP/dialog/notify-send packages and passwordless
  sudo is not available. Debian packages were downloaded with
  `apt-get download` and unpacked locally under
  `~/.local/opt/winapps-deps`, with wrapper scripts in `~/.local/bin/`
  (`xfreerdp3`, `dialog`, `notify-send`) setting `LD_LIBRARY_PATH`.
  `xfreerdp3 /version` reports FreeRDP 3.15.0.

## Accessing/stopping the Windows VM

```bash
# Web VNC / noVNC console (Windows installation/desktop):
#   http://127.0.0.1:8006

# Start/stop VM container later
docker compose --file /home/mkikets/winapps/compose.yaml start
docker compose --file /home/mkikets/winapps/compose.yaml stop

# Logs
docker logs -f WinApps
```

## Status and current limits

Verified:

- Windows 11 installation completed automatically and the VM reached the
  Windows 11 desktop logged in as `MyWindowsUser` (observed via the noVNC
  console at `http://127.0.0.1:8006`). The `Shared` desktop folder
  (`\\host.lan\Data`) maps to the Linux home directory.
- `PATH="$HOME/.local/bin:$PATH" ./bin/winapps windows` launched a FreeRDP
  desktop session against the VM and stayed connected until manually killed
  after a 15-second test window (no connection error).
- Cross-compilation:
  `./scripts/build-windows-agent.sh` produces
  `dist/windows/ironvault-agent.exe` (15 MB PE32+ x86-64 executable), visible
  inside Windows via the shared folder as
  `\\host.lan\Data\Documents\ironvault\dist\windows\ironvault-agent.exe`.
- **End-to-end test inside the Windows 11 VM passed** against the Linux
  `ironvault-server` on the host (`https://172.19.0.1:18443`, dev CA cert and
  token file read from the shared folder):
  - `validate-config` passed.
  - `backup --job docs` on `C:\Users\MyWindowsUser\ironvault-src` backed up
    files/directories (excluding `*.tmp`) and mapped paths as
    `C/Users/MyWindowsUser/ironvault-src/...`; second backup reused all blocks.
  - `browse` listed the Windows snapshot tree.
  - `diff` produced a unified text diff between two snapshots with
    older/newer labels.
  - `restore ... --to C:\Users\MyWindowsUser\ironvault-restore` restored the
    earlier file content to an alternate location.
  - `restore ... --overwrite` restored the earlier version to its **original
    Windows location** (`C:\Users\...`) and preserved the previous version as
    `a.txt.ironvault-backup-<timestamp>`.
  - `status` reported the last successful run; server-side
    `ironvault-server verify` confirmed all referenced blocks verified.
- Windows-specific fixes made during this test: drive-letter snapshot path
  mapping (`C:\...` -> `C/...`), `RestoreTarget::Original` with Windows drive
  roots, Windows mtime extraction, Windows symlink restore implementation,
  writable-handle sync for preserved backups (Windows rejects flushing a
  read-only handle), and non-atomic replacement fallback when Windows denies
  atomic overwrite.
- **Windows Task Scheduler integration verified** via the new agent commands:
  - `ironvault-agent --config ... install-task --job docs --daily-at 03:15`
    created task `IronVault\winvm\docs` (Status: Ready, daily 03:15) running
    `ironvault-agent.exe --config ... backup --job docs`.
  - `task-status --job docs` reported the installed task; `remove-task --job
    docs` removed it; `task-status` then correctly failed with task-not-found.
- **Native Windows GUI (`dist/windows/ironvault-gui.exe`) verified inside the
  VM** (Win32, ~14 MB COM-free GUI-subsystem binary; presentation only, calling
  `crates/agent-ops` and `ironvault-core`):
  - staged, modernized UI for ordinary users: dark branded sidebar with
    numbered **Connect -> Backup -> Restore -> Compare -> Disk** stages (owner-drawn
    active pills), accent blue primary buttons, white content cards, Segoe
    UI/Consolas fonts, embedded Common Controls v6 visual-styles manifest via
    `windres` (`build.rs`, `ironvault.manifest`), and a bottom status bar.
    Each stage has a focused page: Connect (two sign-in methods + connection
    status + Continue), Backup (jobs, Backup Now, Refresh Status, Last Run
    card, Activity Log), Restore (recovery point list, file list with
    click-to-fill path, destination, overwrite/preserve, result panel), and
    Compare (checkable snapshot list, file path, Compare Files, diff output);
  - **two sign-in methods** on Connect:
    - *Configuration file*: load an `agent.toml` path (token or login/password
      credentials).
    - *Server URL + login & password*: enter Server URL (`https://...`),
      Login, Password (masked), optional CA certificate file, optional Backup
      job name + Backup folder (blank folder = Restore/Compare only), then
      Sign In. The app validates the fields, checks `/api/v1/whoami` with
      HTTP Basic credentials, resolves the mapped agent identity, verifies
      connectivity/history, keeps the password only in memory, and reports
      agent/server/jobs/CA/state and the number of recovery points;
  - **server password authentication**: server config credentials accept
    either `token_sha256` or `login` + Argon2id `password_hash`
    (`ironvault-server hash-password`), verified through Basic auth with a
    short in-memory verification cache; `/api/v1/whoami` returns the mapped
    agent identity and scopes;
  - verified in the VM: login/password sign-in (`https://172.19.0.1:18443`,
    login `winvm`, password, shared-folder CA path) succeeded and showed
    `Method: Server URL + login & password`, `Jobs: (none - Restore and
    Compare only)`, and local state under `%LOCALAPPDATA%\IronVault\state`;
    file-based sign-in still works;
  - config discovery supports `--config`, `%APPDATA%\IronVault\agent.toml`,
    or a portable `agent.toml` next to the executable;
  - verified in the VM: staged pages render/fit cleanly; Connect shows
    connected agent/server/jobs counts (8 recovery points); Restore page lists
    snapshots, Browse Snapshot fills the file list, clicking a file row fills
    the path; Compare page shows checkable snapshots and diff panel; earlier
    flows verified Backup Now (new snapshot
    `20261220T191250Z-b241d0a427fe8397`, server count 7 -> 8; history and Last
    Run auto-refreshed) and tick-two-snapshots Compare (unified diff
    `-hello version one` / `+hello version two`);
  - earlier GUI build also verified **Restore** to
    `\\host.lan\Data\win-test\gui-restore` (2 files/2 dirs/35 bytes; restored
    `a.txt` verified as `hello version one`);
  - worker-thread operations keep the window responsive; operations share the
    agent job lock and run-report logic.
  - **GUI polish added and rendered/verified in the VM** (updated screenshot
    at `dist/windows/ironvault-gui-screenshot.jpg`): native folder-picker
    buttons (`SHBrowseForFolderW`) for the backup folder and restore
    destination, a Windows Task Scheduler pane on the Backup page (daily
    HH:MM time field + Install Schedule / Remove / Status buttons calling
    shared `agent-ops` task functions + result field), and an indeterminate
    marquee progress bar in the status bar while background operations run.
    The underlying Task Scheduler install/status/remove commands were verified
    in the VM earlier; the new GUI schedule buttons and progress visuals were
    verified rendering in the VM, while full automated clicking through the
    new schedule buttons in the VM is still pending (WinApps shared-folder/
    security-prompt automation was flaky during this round).
- **Windows whole-disk raw backup and live Linux restore verified**:
  - new agent CLI commands: `list-disks [--json]` enumerates Windows physical
    drives via PowerShell `Get-Disk`; `backup-disk --job <name> --device
    "\\.\PhysicalDriveN"` captures a raw physical disk;
  - core `probe_disk` recognizes `\\.\PhysicalDriveN` / `\\?\PhysicalDriveN`
    paths, queries device size via `DeviceIoControl(IOCTL_DISK_GET_LENGTH_INFO)`,
    and reads through a 1 MiB sector-aligned `BufReader` limited to the exact
    device size (Windows raw-device reads need aligned offsets/lengths and can
    return `ERROR_SECTOR_NOT_FOUND` rather than EOF past the end);
  - Windows GUI has a **Disk** stage with Refresh, physical-disk list, and
    **Backup Whole Disk**, calling the same `agent-ops` disk-job path; the new
    page/sidebar is included in the cross-compiled `dist/windows/ironvault-gui.exe`
    (CLI workflow below was exercised in the VM);
  - verified in the Windows 11 VM with a 32 MiB File-Backed Virtual disk
    (`Msft Virtual Disk`, NTFS partition with `hello.txt` and `note2.txt`):
    `list-disks --json` reported `\\.\PhysicalDrive2` (33554432 bytes, MBR);
    `backup-disk --job system --device "\\.\PhysicalDrive2"` committed
    snapshot `20261221T045507Z-36abe5932b470dee` (1 disk image, 33,554,432
    bytes, 33 blocks, 0 errors, entry `disks/PhysicalDrive2`, whole-image
    content hash `1c52595f710f5411b727e03556068d1c44345cd88395732000dbc1c2d1d3a335`);
  - restored that Windows snapshot inside the booted **Live Recovery** ISO in
    QEMU/KVM to a 32 MiB target disk (`/dev/vda`) using `restore-disk --plan`
    then `--confirm`: 33,554,432 bytes / 33 verified blocks; host target image
    SHA-256 matched the manifest content hash exactly, and the restored NTFS
    partition was mounted read-only with `ntfs-3g` inside the live VM, reading
    `hello.txt` (`IRONVAULT WINDOWS WHOLE DISK TEST`) and `note2.txt`
    (`backed up from a Windows physical disk`);
  - Windows-captured disk entries currently have `partitions = []` (sysfs
    partition probing is Linux-only), so whole-disk restore is supported while
    `--partition` restore works for images captured on Linux block devices.
- **2 GiB near-full randomized-disk storage test** (2026-12-22, see
  `docs/windows-2gb-disk-test.md`): a fresh 2 GiB Windows VHD/PhysicalDrive3
  was filled with 24 mixed-type high-entropy files (2,010 MiB, ~21 MiB free)
  and backed up with `backup-disk --job opt2g`. Snapshot
  `20261222T134023Z-acd8a9943337569e` committed 6,635 new + 28 reused blocks
  (0 errors, 240.77 s) and stored 2,059,036,035 bytes total (1.918 GiB, 95.9%
  of the 2 GiB disk) in an empty plaintext repository; `ironvault-server
  verify` reported "all referenced blocks verified". Live Recovery
  `restore-disk` restored the image to a 2 GiB target in QEMU/KVM: whole-disk
  SHA-256 matched the manifest content hash and all 24 restored NTFS file
  SHA-256 values matched the host manifest. Because the payloads were random,
  compression/dedup saved only ~4.1% (84.35 MiB), as expected for this
  worst-case test.
- **MySQL 8.4.7 structured-data storage test** (2026-12-22, see
  `docs/windows-mysql-storage-test.md`): MySQL Community Server 8.4.7 was
  installed on Windows, a five-table `shopdb` database with 14.9 million rows
  was populated on a 4 GiB VHD/PhysicalDrive4, and `mysqldump` produced a
  2,120,065,100-byte `shopdb.sql` dump on a near-full 2 GiB
  VHD/PhysicalDrive5 (9.16 MiB free). Both disks were backed up with
  `backup-disk` into the same fresh plaintext repository:
  - dump snapshot `20261222T143428Z-b8abbcadc29f8f97` (`mysqldump2g`) stored
    288,266,808 bytes (274.91 MiB, 13.423% of the 2 GiB disk; 86.577% saved,
    7.45x), 5,997 block references / 5,980 unique blocks, 0 errors;
  - data snapshot `20261222T144707Z-5aefbacd1a3bfee6` (`mysqldata2g`) stored
    708,076,416 bytes (675.27 MiB, 16.486% of the 4 GiB disk; 83.514% saved,
    6.07x) in 510.05 s, 9,437 references / 9,172 unique blocks, 0 errors;
  - combined repository storage for both snapshots: 996,343,174 bytes
    (950.19 MiB) for 6 GiB raw disk (84.535% saved); `ironvault-server
    verify` reported "all referenced blocks verified".
  - Live Recovery `restore-disk` restored both disk snapshots in QEMU/KVM.
    For the 2 GiB dump disk (212 s), whole-disk SHA-256 matched the manifest
    content hash and the restored `shopdb.sql` SHA-256 matched the Windows
    source dump hash. For the 4 GiB InnoDB data disk (150 s / 2m 30s,
    9,437 verified blocks), whole-disk SHA-256 matched the manifest content
    hash and all 180 restored `mysql-data` files (4,140,529,079 bytes)
    matched the source SHA-256 list.
- **Windows VSS backup consistency** (`use_vss = true` on a job, opt-in):
  `crates/core` supports mapped `(logical, actual)` backup sources so
  snapshot paths keep the original drive-letter paths while files are read
  through a shadow copy. On Windows, `agent-ops` creates a ClientAccessible
  shadow copy per source volume via WMI `Win32_ShadowCopy.Create`, maps source
  paths to `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN`, and deletes the
  shadow copies on drop. If creation fails, the job fails (no silent fallback
  to live reads). Verified in the Windows 11 VM (elevated High-integrity
  process): a `use_vss = true` backup committed snapshot
  `20261220T234535Z-37edae5ffabb3d56` with exit 0, and a normal backup also
  succeeded (`64f26e9157074d1d`). Non-elevated failure handling is implemented
  but not separately automated in the VM.
- **Locked-file restore fallback**: when normal Windows replacement fails
  because a destination is locked, the restore engine calls
  `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_DELAY_UNTIL_REBOOT)` and
  reports the path as pending reboot in CLI/GUI output. Cross-compiled for
  Windows; normal restore behavior remains covered by earlier VM tests, while
  an actual reboot-time replacement was not exercised in the VM.

Current limits:

- The Windows GUI is a functional first increment (config/job selection,
  backup, snapshot history, browse, diff, restore to original or directory
  with preserve/overwrite, folder pickers, schedule pane, indeterminate
  progress, local status); it still lacks a tree-view browser, real
  percentage/cancel controls, and installer/code signing.
- Not implemented yet: privileged helper/service separation, Windows service
  packaging, and code signing; automatic elevation for VSS or raw physical-disk
  access (the agent/process must already be elevated); partition-level restore
  from Windows-captured images (whole-disk restore works); physical-disk backup
  is byte-level and not VSS-coordinated, so quiesced volumes are recommended;
  restoring a bootable Windows OS to different hardware/BitLocker configurations
  was not tested; however the restored 64 GiB Windows system disk (from a live
  disk-C raw backup) **was booted successfully in QEMU/KVM with OVMF** using a
  snapshot overlay: Windows 11 reached the MyWindowsUser sign-in screen,
  accepted the password, and displayed the desktop (screenshots under
  `/home/mkikets/win-test/c64-test/boot-*.png`). Boot test used the same
  virtio-scsi/QEMU hardware profile as the source VM.
- Symlink backup/restore on Windows is implemented but not exercised (requires
  `SeCreateSymbolicLinkPrivilege` / Developer Mode); snapshot paths with
  Windows prefixes other than drive letters (UNC/verbatim sources) are
  rejected, though config/token/CA/restore-target network paths worked in
  testing.
- WinApps' interactive setup wizard (`setup.sh --user`) was not run; seamless
  per-application RemoteApp launchers and host application shortcuts are not
  configured. The VM itself works through VNC/RDP, and the WinApps CLI/config
  are in place.
- `compose.yaml` uses example credentials; do not expose ports beyond
  `127.0.0.1` as configured.
- To stop/pause the VM run
  `docker compose --file /home/mkikets/winapps/compose.yaml stop` (or
  `pause`); to show it again open `http://127.0.0.1:8006`.
