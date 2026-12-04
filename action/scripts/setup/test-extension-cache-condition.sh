#!/usr/bin/env bash

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ACTION_FILE="${ROOT_DIR}/action.yml"
INSTALL_BLOCK="$(awk '
  /^    - name: Install extension$/ { in_block = 1 }
  in_block { print }
  in_block && /^    - name: Capture tooling metadata$/ { exit }
' "${ACTION_FILE}")"

if ! grep -q "if: steps.provisioning.outputs.reuse != 'true' && inputs.prepare-only != 'true' && steps.read-config.outputs.portable-extension != ''" <<<"${INSTALL_BLOCK}"; then
  echo "FAIL: configured extensions install for execution, while binary-only preparation skips them" >&2
  exit 1
fi

if grep -q "steps.cache-homeboy.outputs.cache-hit != 'true'" <<<"${INSTALL_BLOCK}"; then
  echo "FAIL: Install extension step must not be gated on the Homeboy cache hit" >&2
  exit 1
fi

assert_before() {
  local before after
  before="$(grep -nFx "    - name: $1" "${ACTION_FILE}" | cut -d: -f1)"
  after="$(grep -nFx "    - name: $2" "${ACTION_FILE}" | cut -d: -f1)"
  if [[ -z "${before}" || -z "${after}" || "${before}" -ge "${after}" ]]; then
    echo "FAIL: '$1' must run before '$2'" >&2
    exit 1
  fi
}

assert_before 'Restore Homeboy cache' 'Install extension'
assert_before 'Install extension' 'Detect runtime environment'
assert_before 'Setup PHP' 'Set up extension'
assert_before 'Setup Node.js' 'Set up extension'
assert_before 'Enable declared package manager' 'Set up extension'
assert_before 'Set up extension' 'Save Homeboy cache'
assert_before 'Save Homeboy cache' 'Run Homeboy commands'
assert_before 'Save Homeboy cache' 'Run operations (deploy/git)'

echo "Extension cache and setup order checks passed."
