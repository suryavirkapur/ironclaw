#!/usr/bin/env bash
set -euo pipefail

# Compatibility entry point. Local guest fallback was removed; exercise the
# supported Firecracker guest/tool path instead.
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
exec "${ROOT_DIR}/scripts/smoke-guest-tools-ws.sh" "$@"
