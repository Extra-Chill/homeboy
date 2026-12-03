#!/usr/bin/env bash
# Use the same shell suite as Action CI.
exec bash "$(dirname "${BASH_SOURCE[0]}")/../scripts/run-tests.sh" "$@"
