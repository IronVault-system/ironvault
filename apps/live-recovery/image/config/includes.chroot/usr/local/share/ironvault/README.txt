IronVault Live Recovery
========================

A bootable Debian Linux recovery environment that connects to the IronVault
backup server and restores files/directories and whole-disk/partition images
using the same snapshot format, integrity verification, and restore engine as
the regular agents.

Graphical console
-----------------
The VGA console (tty1) automatically starts Xorg + Openbox and the graphical
recovery console (`ironvault-recovery-gui`) as the live user `user`:

  * Connect       - load recovery.toml (Browse or Scan media)
  * Recovery Points - list immutable snapshots visible to the read-only token
  * Restore Files - browse entries and restore into a mounted target
  * Diff / Compare - compare a text-like file between two snapshots
  * Disks & Mounts - discover block devices, mount/unmount target filesystems
  * Disk Restore  - Plan (read-only) then Confirm with the printed code
  * Activity Log  - all CLI commands and output

If a removable/optical medium contains `recovery.toml`, it is mounted
read-only at /mnt/config and loaded automatically. The serial console (ttyS0)
keeps a normal text login for the `ironvault-recovery` CLI and scripting.

Quick start (CLI)
-----------------
1. Networking (NetworkManager):
       nmcli device status
       nmcli device wifi connect "<SSID>" password "<password>"

2. Create /etc/ironvault/recovery.toml from the example, or place
   recovery.toml + CA certificate + read-only token file on removable media.

3. Validate and list:
       ironvault-recovery validate-config
       ironvault-recovery history
       ironvault-recovery browse <snapshot-id>
       ironvault-recovery diff <older> <newer> <snapshot/path>

4. Restore files into a mounted target:
       ironvault-recovery disks
       mkdir -p /mnt/target
       mount /dev/<partition> /mnt/target
       ironvault-recovery restore <snapshot-id> <snapshot/path> \
           --to /mnt/target --overwrite
   A target directory must be a mount point unless --allow-unmounted-target is
   given. Existing files are preserved by default as
   <name>.ironvault-backup-<timestamp>.

5. Whole-disk / partition restore (destructive):
       ironvault-recovery restore-disk <snapshot-id> disks/<name> \
           --to /dev/<target> --plan
       # review target identity, then confirm with the printed code:
       ironvault-recovery restore-disk <snapshot-id> disks/<name> \
           --to /dev/<target> --confirm <code>
   Mounted targets and regular file targets (without --allow-file-target) are
   refused. Every block hash and the whole-image hash are verified.

Important safety notes
----------------------
- The recovery credential is read-only and cannot upload, delete, or change
  retention.
- Before destructive disk writes, identify the target disk by path, model,
  serial, size, and partitions and require the explicit confirmation code.
- The live environment has no persistence; supply configuration from a
  removable volume or type it per boot.
