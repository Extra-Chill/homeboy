#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUNNER="${SCRIPT_DIR}/test-runner.sh"
EXTENSION_PATH="$(cd "$SCRIPT_DIR/../.." && pwd)"
RUNTIME_DIR="${EXTENSION_PATH}/../../crates/homeboy-core/src/extension/runtime"
export HOMEBOY_RUNTIME_RUNNER_PRELUDE="${RUNTIME_DIR}/runner-prelude.sh"
export HOMEBOY_RUNTIME_SETTINGS_HELPER="${RUNTIME_DIR}/settings.sh"
TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

PLUGIN_PATH="${TMPDIR}/fixture-plugin"
FAKE_WP_CODEBOX="${TMPDIR}/wp-codebox.js"
CAPTURED_OPTIONS="${TMPDIR}/options.json"
mkdir -p "${PLUGIN_PATH}/tests/legacy"

printf '<?php
class FixtureBootstrapModeTest extends WP_UnitTestCase {}
' > "${PLUGIN_PATH}/tests/FixtureBootstrapModeTest.php"
printf '<?php
require getenv("WP_TESTS_DIR") . "/includes/bootstrap.php";
' > "${PLUGIN_PATH}/tests/legacy/bootstrap.php"
cat > "${PLUGIN_PATH}/phpunit.xml.dist" <<'XML'
<?xml version="1.0"?>
<phpunit bootstrap="tests/legacy/bootstrap.php">
  <testsuites>
    <testsuite name="fixture">
      <directory>tests</directory>
    </testsuite>
  </testsuites>
</phpunit>
XML

cat > "$FAKE_WP_CODEBOX" <<'NODE'
#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');
const args = process.argv.slice(2);
const value = (flag) => args[args.indexOf(flag) + 1];
if (args[0] === '--version') { process.stdout.write('0.21.0\n'); process.exit(0); }
if (args.slice(-3).join(' ') === 'runtime descriptor --json') {
  process.stdout.write(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } }));
  process.exit(0);
}
if (args[0] === 'recipe' && args[1] === 'build') {
  fs.copyFileSync(value('--options'), process.env.CAPTURED_OPTIONS);
  fs.writeFileSync(value('--output'), '{"schema":"wp-codebox/workspace-recipe/v1"}');
  process.exit(0);
}
const artifacts = value('--artifacts');
const files = path.join(artifacts, 'runtime-fixture', 'files');
fs.mkdirSync(files, { recursive: true });
fs.writeFileSync(path.join(artifacts, 'latest-runtime.json'), JSON.stringify({ paths: { runtimeDirectory: 'runtime-fixture' } }));
fs.writeFileSync(path.join(files, 'test-results.json'), JSON.stringify({
  schema: 'wp-codebox/test-results/v1', status: 'passed', summary: { total: 1, passed: 1, failed: 0, skipped: 0 },
}));
process.stdout.write(JSON.stringify({
  success: true,
  executions: [{ command: 'wordpress.phpunit', exitCode: 0, stdout: 'OK (1 test, 1 assertion)\n', stderr: '' }],
}) + '\n');
NODE
chmod +x "$FAKE_WP_CODEBOX"

run_case() {
    local settings_json="$1"
    shift

    rm -f "$CAPTURED_OPTIONS"
    HOMEBOY_WP_CODEBOX_BIN="$FAKE_WP_CODEBOX" \
        HOMEBOY_EXTENSION_PATH="$EXTENSION_PATH" \
        HOMEBOY_COMPONENT_PATH="$PLUGIN_PATH" \
        HOMEBOY_COMPONENT_ID="fixture-plugin" \
        HOMEBOY_COMPONENT_SHAPE="plugin" \
        HOMEBOY_SETTINGS_JSON="$settings_json" \
        CAPTURED_OPTIONS="$CAPTURED_OPTIONS" \
        bash "$RUNNER" --file tests/FixtureBootstrapModeTest.php "$@" >/dev/null

    if [ ! -f "$CAPTURED_OPTIONS" ]; then
        echo "Expected fake WP Codebox to capture the recipe build options" >&2
        exit 1
    fi
}

assert_recipe_options() {
    local expected_mode="$1"
    local expected_project_bootstrap="$2"
    local expected_filter="$3"
    local expected_test_file="$4"

    node - "$CAPTURED_OPTIONS" "$expected_mode" "$expected_project_bootstrap" "$expected_filter" "$expected_test_file" <<'NODE'
const assert = require('node:assert/strict');
const fs = require('node:fs');

const [, , optionsPath, expectedMode, expectedProjectBootstrap, expectedFilter, expectedTestFile] = process.argv;
const options = JSON.parse(fs.readFileSync(optionsPath, 'utf8'));
assert.equal(options.bootstrapMode, expectedMode);
assert.equal(options.projectBootstrap || '', expectedProjectBootstrap);
assert.equal(options.selectedTestFile, expectedTestFile);
assert.deepEqual(options.phpunitArgs, ['--filter', expectedFilter]);
assert.match(options.phpunitXml, /phpunit\.xml\.dist$/);
NODE
}

run_case '{}' --filter FixtureBootstrapModeTest::test_auto
assert_recipe_options project '' FixtureBootstrapModeTest::test_auto tests/FixtureBootstrapModeTest.php

# Explicit modes must stay in the sandbox even with a standalone bootstrap.
printf '<?php\nfunction is_admin() { return false; }\n' > "${PLUGIN_PATH}/tests/legacy/bootstrap.php"
run_case '{"wp_codebox_phpunit_bootstrap_mode":"managed"}' --filter FixtureBootstrapModeTest::test_managed
assert_recipe_options managed '' FixtureBootstrapModeTest::test_managed tests/FixtureBootstrapModeTest.php

run_case '{"wp_codebox_phpunit_bootstrap_mode":"project","wp_codebox_phpunit_project_bootstrap":"tests/legacy/bootstrap.php"}' --filter FixtureBootstrapModeTest::test_project
assert_recipe_options project tests/legacy/bootstrap.php FixtureBootstrapModeTest::test_project tests/FixtureBootstrapModeTest.php

echo "WP Codebox project bootstrap mode smoke passed"
