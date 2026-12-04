#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
exec bash "$root/../scripts/lib/bench-workload.sh" "$root/scripts/bench/bench-runner.sh" "$@"
