# Linux Live Recovery Environment

The recovery environment is a bootable Debian bookworm live image containing
`ironvault-recovery`, a read-only recovery CLI that reuses the shared
IronVault core (`crates/core`) and HTTPS client (`crates/client`):

- same snapshot manifest format and validation,
- same block resolution and SHA-256 integrity verification,
- same restore engine (`ironvault_core::restore`) and text diff,
- read-only credential mapping (`read` scope, mapped to the backup agent
  identity on the server),
- both a terminal CLI (`ironvault-recovery`) and a graphical recovery console
  (`ironvault-recovery-gui`, Tkinter/ttk) that launches automatically on the
  VGA console (tty1). Serial consoles (ttyS0) keep a normal text login and CLI
  for scripting/troubleshooting.

## Included components

```text
apps/live-recovery/src/main.rs        ironvault-recovery CLI
apps/live-recovery/image/             live-build auto/config, package list,
                                      recovery.toml example, console README,
                                      GUI + session/auto-mount scripts, Xorg
                                      vesa config, Openbox window manager
Dockerfile.live                       recovery-builder, iso-builder, qemu-tester
scripts/build-live-iso.sh             builds dist/live/ironvault-recovery.iso
scripts/test-live-iso-qemu.sh         boots the ISO in QEMU/KVM and checks
                                      kernel + userspace/login on serial
scripts/test-live-recovery-e2e.sh     boots ISO, logs in on serial, talks to
                                      a host test server, restores a file and
                                      a whole-disk image in the live VM
scripts/live-qemu-driver.py           serial/monitor automation helper
```

Live image packages include live-boot/live-config plus user-setup and sudo
(live-config creates the live user `user` with password `live` and
passwordless `sudo` for mounting and disk restore), firmware-linux and
firmware-misc-nonfree, filesystem tools (e2fsprogs, xfsprogs, btrfs-progs,
ntfs-3g, exfatprogs, dosfstools), cryptsetup/lvm2/mdadm, NVMe/SATA tooling
(nvme-cli, hdparm, smartmontools, pciutils, usbutils), NetworkManager/wifi,
Xorg (vesa/fbdev, libinput/evdev, xinit, xserver-xorg-legacy), Openbox,
DejaVu fonts, Python 3 + Tkinter, and standard diagnostics.

## Graphical recovery console (GUI)

On the VGA console (tty1) the live session automatically logs in and starts
Xorg + Openbox + `ironvault-recovery-gui`. The window manager shows a
full-size staged interface with a dark sidebar:

1. **Connect** — recovery.toml path, Browse, Scan media, Load & Connect,
   connection status and safety notice.
2. **Recovery Points** — snapshot table (snapshot ID, time, job, status,
   files, disks, size) with Refresh; selecting a snapshot loads its entries.
3. **Restore Files** — snapshot picker, browsable entry list (click a row to
   fill the snapshot path), target mount-point directory, overwrite/preserve
   options, and `Restore Files`.
4. **Diff / Compare** — choose older/newer snapshots and a snapshot-relative
   file path to view a read-only diff (same CLI diff engine; structured
   JSON/CSV/XML summaries and text unified diff).
5. **Disks & Mounts** — read-only block device/partition discovery, mount a
   selected device at a chosen mount point, list mounted filesystems, unmount,
   and send a selected mount/device to file restore or disk restore.
6. **Disk Restore** — snapshot/disk-image/partition selectors, target device,
   read-only **Plan restore** showing target identity and the generated
   confirmation code, then an explicit confirmation-code entry and **Confirm &
   Write Target** button. The GUI enforces the same `--plan`/`--confirm`
   workflow and refuses mismatched codes before calling the CLI.
7. **Activity Log** — every CLI command and its full output, mirrored to
   `~/.ironvault-recovery-gui.log`.

The session helper (`ironvault-find-config-media`) looks for
`/etc/ironvault/recovery.toml`, `/mnt/config/recovery.toml`, or a
`recovery.toml` on an optical/removable medium (mounted read-only at
`/mnt/config`), then auto-connects and loads the latest recovery point. If no
configuration is present the Connect page offers Browse and Scan media.

## Build the ISO

Requires Docker with privileged container support because Debian `live-build`
uses chroot/mounts:

```bash
./scripts/build-live-iso.sh
```

The script builds the recovery binary in a Debian bookworm Rust image (so its
glibc matches the live image), runs `lb build`, verifies the binary inside the
built live rootfs with `chroot ... ironvault-recovery --help`, and copies the
ISO to `dist/live/ironvault-recovery.iso`.

## Boot test with QEMU

```bash
./scripts/test-live-iso-qemu.sh
```

This builds the `qemu-tester` stage (QEMU + OVMF), boots the ISO with KVM and
`-serial file:dist/live/qemu-serial.log`, sends Enter through the QEMU monitor
to accept the live boot menu, and checks that userspace reached a login prompt
on the serial console. The serial log is kept in `dist/live/qemu-serial.log`.

Verified in this workspace:

- ISO built: `dist/live/ironvault-recovery.iso` (865 MB).
- `ironvault-recovery --help` executed successfully inside the built live
  chroot during the ISO build (binary + libraries present in the live rootfs).
- QEMU/KVM boot test (`scripts/test-live-iso-qemu.sh`) passed: the serial
  console showed `Debian GNU/Linux 12 debian ttyS0` and `debian login:`.
- Interactive in-VM end-to-end test (`scripts/test-live-recovery-e2e.sh`)
  passed inside the booted live VM against a host test server reachable at
  `10.0.2.2`: live user `user`/`live` logged in with passwordless `sudo`,
  mounted a read-only config ISO, validated config, queried `disks`, listed
  `history`, browsed file and disk snapshots, restored a file tree into a
  tmpfs mount with SHA-256 verification, rejected a wrong disk restore
  confirmation code, ran `restore-disk --plan`, restored the whole-disk image
  to `/dev/vda` using the printed `--confirm` code, and verified both the
  guest-side `/dev/vda` SHA-256 and the host-side `target.img` SHA-256 match
  the source disk image byte-for-byte.
- The same e2e run verifies that Xorg + the graphical recovery console
  auto-started on tty1, auto-mounted the config ISO, loaded snapshot history
  and browsed the selected snapshot (checked via running processes and the GUI
  log), and captures the live VGA `live-gui.png` screenshot.
- Artifacts under `dist/live/e2e/`: `serial-driver.log` (interactive serial
  transcript), `live-boot.png` (early VGA boot screen), and `live-gui.png`
  (VGA screenshot of the running graphical recovery console connected to the
  test server and showing recovery points). Supplemental GUI page previews
  from host Xvfb interaction tests (clicking Restore Files, Plan restore, and
  Confirm & Write Target with a regular-file target, SHA-256 verified) are
  `gui-restore-files.png`, `gui-disk-plan.png`, and
  `gui-disk-restore-done.png`.
- Graphical console interaction also verified on the host under Xvfb:
  auto-connect/history/browse, file restore with SHA-256 check, and disk
  restore Plan/Confirm with a confirmation code extracted from the GUI log
  producing a byte-identical target image.
- Not yet verified: physical hardware boot and Secure Boot. The recovery
  binary's server/restore flow is separately covered on the host by
  `apps/live-recovery/tests/recovery.rs`.

## Interactive QEMU end-to-end test (showcase)

`scripts/test-live-recovery-e2e.sh` demonstrates the live environment doing a
real recovery against a host test server:

1. Builds a local HTTPS server (dev CA/SAN `10.0.2.2`), a backup identity and
   a separate read-only recovery credential.
2. Creates a file-tree snapshot and a raw `backup-disk` snapshot of a
   deterministic 4 MiB disk image.
3. Builds a small read-only config ISO with `ca.pem`, `recovery.token`, and
   `recovery.toml` (served at `/mnt/config` in the guest).
4. Boots the live ISO in QEMU/KVM with user networking, the config ISO, and a
   blank 4 MiB target disk attached as `/dev/vda`.
5. Drives the serial console (`user` / `live` login), then inside the booted
   live VM runs `ironvault-recovery validate-config`, `disks`, `history`,
   `browse`, restores a file into a mounted tmpfs, verifies refusal of a wrong
   disk restore confirmation code, runs `restore-disk --plan`, confirms with
   the printed code, and restores the whole-disk image to `/dev/vda`.
6. Verifies the restored file hash inside the VM and verifies on the host
   that `dist/live/e2e/target.img` matches the source disk image
   byte-for-byte. VGA screenshots are captured with QEMU `screendump` and
   converted to PNG when ImageMagick `convert` is available.

```bash
./scripts/test-live-recovery-e2e.sh
# Artifacts:
#   dist/live/e2e/serial-driver.log  boot + interactive recovery transcript
#   dist/live/e2e/live-boot.png      early VGA boot screenshot
#   dist/live/e2e/live-gui.png       VGA screenshot of the live GUI
#   dist/live/e2e/live-diff.png      live GUI Diff / Compare screenshot
#   dist/live/e2e/target.img         restored target disk image (verified)
```

## Recovery workflow (inside the live environment)

```bash
# Configure networking
nmcli device status
nmcli device wifi connect "<SSID>" password "<password>"

# Configure a read-only recovery credential (see README in
# /usr/local/share/ironvault/README.txt and
# /etc/ironvault/recovery.toml.example)
ironvault-recovery validate-config
ironvault-recovery history
ironvault-recovery browse <snapshot-id>
ironvault-recovery browse <snapshot-id> --path <snapshot/path>

# Discover disks/partitions read-only, mount target filesystem
ironvault-recovery disks
mkdir -p /mnt/target
mount /dev/<target-partition> /mnt/target

# Restore files/directory into the mounted target
ironvault-recovery restore <snapshot-id> <snapshot/path> \
    --to /mnt/target --overwrite
```

Disk / partition image recovery (added):

```bash
# Capture a whole disk/device image (from any agent host with the CLI):
ironvault-agent --config agent.toml backup-disk --job system --device /dev/sda

# Inside Live Recovery:
ironvault-recovery browse <snapshot-id>          # shows disk entries + partitions
mkdir -p /mnt/target

# Two-step explicit confirmation before any destructive write:
ironvault-recovery restore-disk <snapshot-id> disks/sda --to /dev/sdb --plan
# copy the confirmation code printed by --plan, then:
ironvault-recovery restore-disk <snapshot-id> disks/sda --to /dev/sdb --confirm <code>
# or restore a single recorded partition:
ironvault-recovery restore-disk <snapshot-id> disks/sda --to /dev/sdb2 \
    --partition sda2 --plan
# regular file targets are refused unless --allow-file-target is passed
```

- Whole-disk images include partition table, boot sectors, and filesystems.
- `--plan` prints target identity (path, size, model, serial, sector size) and
  a 16-hex confirmation code derived from those fields; writes require the
  exact code.
- Block-device targets that are mounted (or whose partitions are mounted) are
  refused. Regular file targets require `--allow-file-target` (testing/demo).
- Every block hash and the whole-image SHA-256 content hash are verified while
  streaming. Block-device writes are direct; file targets use a temporary file
  and atomic rename.

Safety behavior:

- `restore` requires `--to` and refuses a directory that is not a mount point
  unless `--allow-unmounted-target` is explicitly given. This prevents
  accidentally restoring into the live RAM overlay when the backing filesystem
  was not mounted.
- Existing files are only replaced with `--overwrite` and are preserved by
  default as `<name>.ironvault-backup-<timestamp>`.
- The recovery credential has `read` scope only; it cannot upload blocks or
  commit snapshots, and the agent API exposes no deletion/retention changes.
- `ironvault-recovery disks` is read-only discovery showing device path, model,
  serial, vendor, size, removable flag, and partitions.

## Limitations of this increment

- Whole-disk images are raw byte images; there is no filesystem-aware
  partition resizing or bootloader reinstallation, and partition metadata is
  only recorded when backing up a real Linux block device (sysfs).
- Secure Boot signing of the live bootloader/ISO is not configured.
- No persistence: configuration/certificates/tokens must be provided at boot
  (e.g. removable media) or typed manually. The e2e test uses a config ISO.
- Tested on QEMU/KVM only; physical hardware driver coverage depends on
  Debian firmware packages and has not been verified on real machines.
- Recovery to replacement hardware and encryption/LUKS unlock flows are not
  automated (cryptsetup is installed for manual use).
