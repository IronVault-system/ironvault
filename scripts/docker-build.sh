#!/usr/bin/env bash
# Build the runtime container image with server and agent binaries.
set -euo pipefail
cd "$(dirname "$0")/.."
docker build -t ironvault:dev .
echo "Built ironvault:dev (server entrypoint: ironvault-server)"
