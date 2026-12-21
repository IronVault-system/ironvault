#!/usr/bin/env python3
"""Drive a booted IronVault Live Recovery QEMU VM over its serial console.

The VM shares a working directory with the host (/logs inside the QEMU
container) containing:
  serial.sock     QEMU serial unix socket (bidirectional console)
  monitor.sock    QEMU human monitor unix socket (sendkey/screendump/quit)

The driver connects to the serial socket before boot, accepts the live boot
menu, logs in as the Debian live user (`user` / `live`), transfers and runs an
interactive recovery script, checks markers in the serial transcript, takes a
VGA screenshot via `screendump`, and powers off the VM. It is intended to be
run by scripts/test-live-recovery-e2e.sh.
"""

import argparse
import os
import socket
import sys
import threading
import time


def log(msg: str) -> None:
    print(f"[live-driver] {msg}", flush=True)


def connect_unix(path: str, timeout: float = 30.0) -> socket.socket:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(path):
            try:
                sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                sock.connect(path)
                sock.settimeout(2.0)
                return sock
            except OSError:
                pass
        time.sleep(0.2)
    raise RuntimeError(f"timed out connecting to unix socket {path}")


class SerialConsole:
    """Bidirectional serial console with a live, flushed transcript."""

    def __init__(self, sock_path: str, transcript_path: str) -> None:
        self.sock = connect_unix(sock_path)
        self.sock.settimeout(0.5)
        self.transcript_path = transcript_path
        self._fh = open(transcript_path, "w", encoding="utf-8", errors="replace")
        self._lock = threading.Lock()
        self._text = ""
        self._stop = False
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_loop(self) -> None:
        while not self._stop:
            try:
                data = self.sock.recv(4096)
            except socket.timeout:
                continue
            except OSError:
                break
            if not data:
                break
            chunk = data.decode("utf-8", errors="replace")
            with self._lock:
                self._text += chunk
                self._fh.write(chunk)
                self._fh.flush()

    def snapshot(self) -> str:
        with self._lock:
            return self._text

    def send(self, data: str, delay: float = 0.0) -> None:
        self.sock.sendall(data.encode())
        if delay:
            time.sleep(delay)

    def close(self) -> None:
        self._stop = True
        try:
            self.sock.close()
        except OSError:
            pass
        try:
            self._fh.flush()
            self._fh.close()
        except OSError:
            pass

    def wait_for(self, needles, timeout: float, description: str) -> str:
        if isinstance(needles, str):
            needles = [needles]
        deadline = time.time() + timeout
        while time.time() < deadline:
            text = self.snapshot()
            lowered = text.lower()
            if any(n.lower() in lowered for n in needles):
                return text
            time.sleep(0.2)
        raise RuntimeError(
            f"timed out waiting for {description} ({needles!r}); last serial output:\n"
            + self.snapshot()[-3000:]
        )


def monitor_cmd(mon: socket.socket, command: str) -> None:
    try:
        mon.sendall((command + "\n").encode())
    except OSError as exc:
        log(f"monitor send failed for {command!r}: {exc}")


def build_vm_script(args) -> str:
    return "\n".join(
        [
            "#!/bin/sh",
            "set -eu",
            "trap 'rc=$?; echo \"LIVE_SCRIPT_EXIT=$rc\"' EXIT",
            "echo '===LIVE-BEGIN==='",
            "id",
            "uname -a",
            "lsblk -o NAME,SIZE,TYPE,MOUNTPOINT",
            "for _i in $(seq 1 45); do",
            "  if pgrep -f '/usr/local/bin/ironvault-recovery-gui' >/dev/null 2>&1 && grep -q 'history --json' \"$HOME/.ironvault-recovery-gui.log\" 2>/dev/null; then break; fi",
            "  sleep 1",
            "done",
            "pgrep -f '/usr/local/bin/ironvault-recovery-gui' >/dev/null && echo GUI_RUNNING=YES || echo GUI_RUNNING=NO",
            "pgrep -x Xorg >/dev/null && echo XORG_RUNNING=YES || echo XORG_RUNNING=NO",
            "grep -q 'history --json' \"$HOME/.ironvault-recovery-gui.log\" 2>/dev/null && echo GUI_HISTORY_LOADED=YES || echo GUI_HISTORY_LOADED=NO",
            "grep -q 'browse ' \"$HOME/.ironvault-recovery-gui.log\" 2>/dev/null && echo GUI_BROWSE_LOADED=YES || echo GUI_BROWSE_LOADED=NO",
            "echo GUI_READY_MARKER",
            "sleep 3",
            "sudo -n true && echo SUDO_NOPASSWD_OK",
            "sudo mkdir -p /mnt/config",
            "if [ ! -f /mnt/config/recovery.toml ] && [ -b /dev/sr1 ]; then sudo mount -o ro /dev/sr1 /mnt/config; fi",
            "test -f /mnt/config/recovery.toml && echo CONFIG_MOUNTED=YES",
            "mount | grep ' /mnt/config '",
            "ironvault-recovery --version",
            "ironvault-recovery --help | head -n 4",
            "CFG=/mnt/config/recovery.toml",
            "ironvault-recovery --config \"$CFG\" validate-config",
            "IFACE=$(ip -o link show | awk -F': ' '{print $2}' | grep -v -E '^(lo|sit)' | head -n 1)",
            "echo \"network interface: $IFACE\"",
            "sudo ip link set \"$IFACE\" up || true",
            "if ! ip -4 addr show dev \"$IFACE\" | grep -q 'inet '; then",
            "  sudo timeout 12 nmcli device connect \"$IFACE\" >/dev/null 2>&1 || true",
            "  sleep 3",
            "fi",
            "if ! ip -4 addr show dev \"$IFACE\" | grep -q 'inet '; then",
            "  sudo ip addr add 10.0.2.15/24 dev \"$IFACE\" || true",
            "  sudo ip route add default via 10.0.2.2 || true",
            "fi",
            "ip -4 addr show dev \"$IFACE\"",
            "ironvault-recovery --config \"$CFG\" disks",
            "ironvault-recovery --config \"$CFG\" history",
            f"ironvault-recovery --config \"$CFG\" browse {args.file_snapshot}",
            f"ironvault-recovery --config \"$CFG\" browse {args.disk_snapshot}",
            "sudo mkdir -p /mnt/restore",
            "sudo mount -t tmpfs tmpfs /mnt/restore",
            f"sudo ironvault-recovery --config \"$CFG\" restore {args.file_snapshot} {args.file_dir} --to /mnt/restore",
            "find /mnt/restore -type f -exec sha256sum {} +",
            f"echo EXPECTED_FILE_SHA={args.file_sha}",
            f"if find /mnt/restore -type f -exec sha256sum {{}} + | grep -q '^{args.file_sha} '; then echo FILE_RESTORE_VERIFIED; else echo FILE_RESTORE_FAILED; exit 1; fi",
            "echo '--- destructive disk restore requires confirmation ---'",
            f"if sudo ironvault-recovery --config \"$CFG\" restore-disk {args.disk_snapshot} {args.disk_entry} --to /dev/vda --confirm 0000000000000000; then",
            "  echo WRONG_CODE_UNEXPECTEDLY_ACCEPTED; exit 1",
            "else",
            "  echo WRONG_CODE_REFUSED",
            "fi",
            f"PLAN=$(sudo ironvault-recovery --config \"$CFG\" restore-disk {args.disk_snapshot} {args.disk_entry} --to /dev/vda --plan)",
            "printf '%s\\n' \"$PLAN\"",
            "CODE=$(printf '%s\\n' \"$PLAN\" | awk '/Required confirmation code:/ {print $4}')",
            "test -n \"$CODE\"",
            f"sudo ironvault-recovery --config \"$CFG\" restore-disk {args.disk_snapshot} {args.disk_entry} --to /dev/vda --confirm \"$CODE\"",
            "sync",
            "sudo blockdev --flushbufs /dev/vda 2>/dev/null || true",
            "sudo sha256sum /dev/vda",
            f"echo EXPECTED_DISK_SHA={args.disk_sha}",
            f"if sudo sha256sum /dev/vda | grep -q '^{args.disk_sha} '; then echo DISK_RESTORE_VERIFIED; else echo DISK_RESTORE_FAILED; exit 1; fi",
            "echo '--- live GUI diff interaction test ---'",
            "XAUTH=$(pgrep -a Xorg | sed -n 's/.* -auth \\([^ ]*\\).*/\\1/p' | head -n 1)",
            "export DISPLAY=:0",
            "if [ -n \"$XAUTH\" ]; then export XAUTHORITY=\"$XAUTH\"; fi",
            "if xdotool search --name 'IronVault Live Recovery' >/dev/null 2>&1; then echo GUI_WINDOW_FOUND=YES; else echo GUI_WINDOW_FOUND=NO; fi",
            "xdotool mousemove 100 322 click 1",
            "sleep 1",
            "xdotool mousemove 730 217 click 1",
            "sleep 0.3",
            f"xdotool type --delay 5 '{args.file_dir}/hello.txt'",
            "sleep 0.3",
            "xdotool mousemove 1145 217 click 1",
            "sleep 3",
            "grep -q ' diff ' \"$HOME/.ironvault-recovery-gui.log\" 2>/dev/null && echo GUI_DIFF_RUN=YES || echo GUI_DIFF_RUN=NO",
            "grep -q 'snapshot version 2' \"$HOME/.ironvault-recovery-gui.log\" 2>/dev/null && echo GUI_DIFF_OUTPUT_VERIFIED=YES || echo GUI_DIFF_OUTPUT_VERIFIED=NO",
            "echo GUI_DIFF_READY=1",
            "sleep 3",
            "echo '===LIVE-END==='",
        ]
    )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--workdir", required=True)
    parser.add_argument("--file-snapshot", required=True)
    parser.add_argument("--file-dir", required=True)
    parser.add_argument("--file-sha", required=True)
    parser.add_argument("--disk-snapshot", required=True)
    parser.add_argument("--disk-entry", required=True)
    parser.add_argument("--disk-sha", required=True)
    parser.add_argument("--boot-timeout", type=float, default=150.0)
    parser.add_argument("--script-timeout", type=float, default=180.0)
    args = parser.parse_args()

    workdir = args.workdir
    serial_path = os.path.join(workdir, "serial.sock")
    monitor_path = os.path.join(workdir, "monitor.sock")
    transcript_path = os.path.join(workdir, "serial-driver.log")

    mon = connect_unix(monitor_path)
    console = None
    try:
        # Attach to the serial console before boot so no early output is lost.
        console = SerialConsole(serial_path, transcript_path)

        # Accept the bootloader menu after it appears (menu timeout is 0).
        time.sleep(5.0)
        monitor_cmd(mon, "sendkey ret")
        time.sleep(1.0)
        monitor_cmd(mon, "sendkey ret")

        console.wait_for("login:", args.boot_timeout, "live login prompt")
        log("booted to login prompt; taking initial VGA screenshot")
        monitor_cmd(mon, "screendump /logs/live-boot.ppm")
        time.sleep(1.0)

        console.send("user\n")
        console.wait_for("Password:", 20.0, "password prompt")
        console.send("live\n")
        console.wait_for(
            ["user@debian", "Login incorrect"], 30.0, "shell prompt"
        )
        if "Login incorrect" in console.snapshot():
            raise RuntimeError("login user/live was rejected")
        log("logged in as live user; uploading recovery script")
        time.sleep(1.0)
        # Disable tty echo so the uploaded script text does not pollute the
        # transcript (markers must only appear when commands actually emit them).
        console.send("stty -echo\n")
        time.sleep(0.3)

        script = build_vm_script(args) + "\n"
        console.send("cat > /tmp/ironvault-e2e.sh <<'IVEOF'\n")
        for line in script.splitlines():
            console.send(line + "\n", delay=0.015)
        console.send("IVEOF\n")
        time.sleep(0.5)
        console.send("chmod +x /tmp/ironvault-e2e.sh && sh /tmp/ironvault-e2e.sh\n")

        console.wait_for("GUI_READY_MARKER", args.script_timeout, "GUI ready marker")
        time.sleep(0.5)
        monitor_cmd(mon, "screendump /logs/live-gui.ppm")
        time.sleep(1.0)

        text = console.wait_for(
            ["GUI_DIFF_READY=1", "LIVE_SCRIPT_EXIT="],
            args.script_timeout,
            "GUI diff completion",
        )
        if "GUI_DIFF_READY=1" in text:
            time.sleep(0.5)
            monitor_cmd(mon, "screendump /logs/live-diff.ppm")
            time.sleep(1.0)
            text = console.wait_for(
                ["LIVE_SCRIPT_EXIT=", "WRONG_CODE_UNEXPECTEDLY_ACCEPTED"],
                args.script_timeout,
                "recovery script completion",
            )
        time.sleep(0.5)
        # Ask the guest to power off cleanly so QEMU flushes the attached disk.
        console.send("sudo poweroff\n")
        time.sleep(1.5)

        if "WRONG_CODE_UNEXPECTEDLY_ACCEPTED" in text:
            log("FAIL: wrong disk restore confirmation code was accepted")
            return 1
        exit_lines = [
            line
            for line in text.splitlines()
            if line.strip().startswith("LIVE_SCRIPT_EXIT=")
        ]
        exit_code = exit_lines[-1].split("=", 1)[1].strip() if exit_lines else "missing"
        if exit_code != "0":
            log(f"FAIL: recovery script exited with {exit_code}")
            print(text[-4000:], flush=True)
            return 1
        required = [
            "SUDO_NOPASSWD_OK",
            "CONFIG_MOUNTED=YES",
            "GUI_RUNNING=YES",
            "XORG_RUNNING=YES",
            "GUI_HISTORY_LOADED=YES",
            "GUI_BROWSE_LOADED=YES",
            "GUI_WINDOW_FOUND=YES",
            "GUI_DIFF_RUN=YES",
            "GUI_DIFF_OUTPUT_VERIFIED=YES",
            "FILE_RESTORE_VERIFIED",
            "WRONG_CODE_REFUSED",
            "DISK_RESTORE_VERIFIED",
            "LIVE_SCRIPT_EXIT=0",
        ]
        missing = [m for m in required if m not in text]
        if missing:
            log(f"FAIL: missing markers in serial transcript: {missing}")
            return 1
        log("PASS: interactive live recovery script completed with all markers")
        return 0
    finally:
        try:
            mon.sendall(b"quit\n")
        except OSError:
            pass
        time.sleep(0.3)
        try:
            mon.close()
        except OSError:
            pass
        if console is not None:
            console.close()


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:  # noqa: BLE001 - print a clear failure reason
        log(f"ERROR: {exc}")
        sys.exit(1)
