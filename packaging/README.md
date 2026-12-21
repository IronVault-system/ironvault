# IronVault distribution packages

These scripts build OS-native packages around the same release binaries and
`ironvault-setup` configuration helper used by `scripts/install-linux-server.sh`
and the FreeBSD tarball installer. Packages are unsigned test/local-build
artifacts; production distribution requires signing and repository hosting.

## Package layout

Binary packages install:

- Linux: `/usr/sbin/ironvault-server`, `/usr/sbin/ironvault-agent`,
  `/usr/libexec/ironvault/install-linux-server.sh`,
  `/usr/sbin/ironvault-setup`, `/usr/lib/systemd/system/ironvault.service`,
  example configs under `/usr/share/doc/ironvault/examples/`, and
  `/usr/share/doc/ironvault/README.md`.
- FreeBSD: `/usr/local/sbin/ironvault-server`,
  `/usr/local/sbin/ironvault-agent`, `/usr/local/sbin/ironvault-setup`,
  `/usr/local/etc/rc.d/ironvault`,
  `/usr/local/libexec/ironvault/install.sh`, example configs under
  `/usr/local/share/examples/ironvault/`, and
  `/usr/local/share/doc/ironvault/README.md`.

Packages do **not** contain a ready `server.toml`, TLS keys, or credentials.
Run the setup helper after installing the package to generate development TLS
certificates, `server.toml` with an agent token and web-admin login/password,
`agent.token`, `admin.password`, matching `agent.toml`, and start the service.
For production, place a complete real PKI certificate set in
`/etc/ironvault/tls/` (Linux) or `/usr/local/etc/ironvault/tls/` (FreeBSD)
before setup; setup preserves existing certificate sets.

## Build packages

From the repository root (release binaries in `target/release` are built
automatically if missing):

```bash
./scripts/package-deb.sh
# -> dist/linux/ironvault_0.1.0_amd64.deb (+ .sha256)

./scripts/package-rpm.sh
# -> dist/linux/ironvault-0.1.0-1.<dist>.x86_64.rpm (+ .sha256)
# Uses local rpmbuild if installed, otherwise a Fedora container via Docker
# to install rpm-build and build the RPM.

# On a FreeBSD host (with pkg available):
sh scripts/package-freebsd.sh
# -> dist/freebsd/ironvault-0.1.0.pkg (+ .sha256)
```

## Install and configure

Debian/Ubuntu:

```bash
sudo apt install ./ironvault_0.1.0_amd64.deb   # or: sudo dpkg -i ...
sudo ironvault-setup
systemctl status ironvault
sudo cat /etc/ironvault/admin.password
```

Fedora/RHEL:

```bash
sudo rpm -ivh ironvault-0.1.0-1.<dist>.x86_64.rpm
sudo ironvault-setup
systemctl status ironvault
sudo cat /etc/ironvault/admin.password
```

FreeBSD:

```bash
sudo pkg add ./ironvault-0.1.0.pkg
sudo ironvault-setup
service ironvault status
sudo cat /usr/local/etc/ironvault/admin.password
```

`ironvault-setup` accepts the same options as
`scripts/install-linux-server.sh` (Linux) or the FreeBSD `install.sh`
(`--host`, `--listen`, `--agent-id`, `--agent-token`, `--admin-login`,
`--admin-password`, `--encrypt`, `--force-config`, `--no-start`, etc.).
On Linux the web UI is at `https://<server>:8443/ui/`; on FreeBSD it is the
same path on the configured listener.

## CI

`.github/workflows/ci.yml` runs formatting, clippy, and workspace tests, and
builds the Debian package, RPM package, and FreeBSD server tarball on GitHub
Actions. The FreeBSD `.pkg` is built/tested on a FreeBSD host or VM (see
`docs/linux-freebsd-testing.md`).
