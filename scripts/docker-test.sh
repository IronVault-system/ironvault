#!/usr/bin/env bash
# Build the test image and run the full workspace test suite in a container.
set -euo pipefail
cd "$(dirname "$0")/.."
docker build --target test -t ironvault-test .
docker run --rm ironvault-test
