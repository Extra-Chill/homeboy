#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
REPOSITORY_ROOT="$(cd "${EXTENSION_DIR}/../.." && pwd)"
export HOMEBOY_CORE_DIR="${HOMEBOY_CORE_DIR:-$REPOSITORY_ROOT}"
# shellcheck source=/dev/null
source "${REPOSITORY_ROOT}/extensions/scripts/lib/runtime-helper-resolver.sh"
WRITE_RESULTS_HELPER="$(homeboy_runtime_helper "${REPOSITORY_ROOT}/extensions" HOMEBOY_RUNTIME_WRITE_TEST_RESULTS write-test-results.sh)"

FIXTURE="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-node-failures.XXXXXX")"
trap 'rm -rf "$FIXTURE"' EXIT
mkdir -p "$FIXTURE/packages/vitest/tests" "$FIXTURE/packages/node/tests"
git init -q "$FIXTURE"

run_fixture() {
    local name="$1" status=0
    shift
    HOMEBOY_EXTENSION_PATH="$EXTENSION_DIR" \
        HOMEBOY_COMPONENT_PATH="$FIXTURE/packages/$name" \
        HOMEBOY_COMPONENT_ID="node-failure-sidecar-smoke" \
        HOMEBOY_RUNTIME_WRITE_TEST_RESULTS="$WRITE_RESULTS_HELPER" \
        HOMEBOY_TEST_RESULTS_FILE="$FIXTURE/$name-results.json" \
        HOMEBOY_TEST_FAILURES_FILE="$FIXTURE/$name-failures.json" \
        bash "${SCRIPT_DIR}/test-runner.sh" "$@" > "$FIXTURE/$name.log" 2>&1 || status=$?
    if [ "$status" -ne 1 ] || [ ! -s "$FIXTURE/$name-failures.json" ]; then
        echo "$name: expected exit 1 and a failure sidecar; got exit $status" >&2
        cat "$FIXTURE/$name.log" >&2
        exit 1
    fi
}

printf '%s\n' '{"private":true,"scripts":{"test":"vitest run"},"devDependencies":{"vitest":"3.2.6"}}' \
    > "$FIXTURE/packages/vitest/package.json"
(cd "$FIXTURE/packages/vitest" && npm install --no-audit --no-fund)
cat > "$FIXTURE/packages/vitest/tests/example.test.mjs" <<'JS'
import { describe, expect, test } from 'vitest';
describe('outer', () => {
    test('passes', () => expect(1).toBe(1));
    describe('inner', () => test('fails', () => expect(1).toBe(2)));
});
JS
run_fixture vitest tests/example.test.mjs

printf '%s\n' '{"private":true}' > "$FIXTURE/packages/node/package.json"
cat > "$FIXTURE/packages/node/tests/example.test.cjs" <<'JS'
const { describe, test } = require('node:test');
const assert = require('node:assert/strict');
describe('outer', () => {
    test('fails', () => assert.fail('first assertion'));
    describe('inner', () => test('fails', () => assert.fail('second assertion')));
    test('passes', () => {});
});
JS
run_fixture node

node - "$FIXTURE" <<'JS'
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const fixture = process.argv[2];
const read = (name) => JSON.parse(readFileSync(`${fixture}/${name}.json`, 'utf8'));

function check(runner, file, tests) {
    const failures = read(`${runner}-failures`);
    assert.equal(failures.length, tests.length);
    for (const [name, message] of tests) {
        const id = `${file}::${name}`;
        const failure = failures.find((record) => record.test_id === id);
        assert.ok(failure, `missing failure ${id}`);
        assert.equal(failure.test_name, name);
        assert.equal(failure.file, file);
        assert.match(failure.message, message);
        assert.match(failure.fingerprint, /^[a-f0-9]{64}$/);
    }
    assert.deepEqual(read(`${runner}-results`), {
        total: tests.length + 1, passed: 1, failed: tests.length, skipped: 0,
    });
}
check('vitest', 'packages/vitest/tests/example.test.mjs', [
    ['outer inner fails', /expected 1 to be 2/],
]);
check('node', 'packages/node/tests/example.test.cjs', [
    ['outer > fails', /first assertion/],
    ['outer > inner > fails', /second assertion/],
]);
JS

echo 'nodejs failure sidecar smoke passed'
