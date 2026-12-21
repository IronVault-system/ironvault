#!/usr/bin/env bash
# Cross-compile the existing CLI agent for Windows (test build only) and place
# the executable in dist/windows/ so it is accessible to a Windows VM via a
# shared folder.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
mkdir -p dist/windows
docker build -f Dockerfile.windows-cross -t ironvault-windows-cross .
CID="$(docker create ironvault-windows-cross)"
trap 'docker rm -f "$CID" >/dev/null 2>&1 || true' EXIT
docker cp "$CID:/src/target/x86_64-pc-windows-gnu/release/ironvault-agent.exe" dist/windows/ironvault-agent.exe
docker cp "$CID:/src/target/x86_64-pc-windows-gnu/release/ironvault-gui.exe" dist/windows/ironvault-gui.exe
ls -lh dist/windows/ironvault-agent.exe dist/windows/ironvault-gui.exe
file dist/windows/ironvault-agent.exe dist/windows/ironvault-gui.exe 2>/dev/null || true
