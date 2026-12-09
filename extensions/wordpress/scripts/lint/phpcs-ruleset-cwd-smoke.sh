#!/usr/bin/env bash
#
# Smoke test: the shipped phpcs.xml.dist resolves its path refs relative to the
# ruleset file, not the caller's cwd (issue #20403). Runs phpcs with an absolute
# --standard from an unrelated temp cwd and asserts no referenced sniff is missing.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
PHPCS_BIN="${EXTENSION_DIR}/vendor/bin/phpcs"

if ! command -v php >/dev/null 2>&1; then
	echo "Skipping: php not found on PATH" >&2
	exit 0
fi

if [ ! -x "$PHPCS_BIN" ]; then
	echo "Skipping: $PHPCS_BIN not found (run \`composer install\` in $EXTENSION_DIR)" >&2
	exit 0
fi

TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

set +e
output="$(cd "$TMPDIR" && "$PHPCS_BIN" --standard="${EXTENSION_DIR}/phpcs.xml.dist" -e 2>&1)"
status=$?
set -e

if [ "$status" -ne 0 ] || printf '%s\n' "$output" | grep -q 'Referenced sniff'; then
	echo "FAIL: phpcs.xml.dist did not resolve from an unrelated cwd (exit $status)" >&2
	printf '%s\n' "$output" >&2
	exit 1
fi

echo "PASS: phpcs.xml.dist resolves its refs relative to the ruleset file"
