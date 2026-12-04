#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
exec bash "$root/../scripts/lib/trace-workload.sh" "$root/scripts/trace/trace-runner.sh" "$@"
