#!/usr/bin/env bash
set -euo pipefail

# Regression (#19766): a `test-*.php` file is a PHPUnit test only when a PHPUnit
# config or suite declares it. A component with no phpunit.xml(.dist) and no
# wp_codebox_phpunit_config / wp_codebox_phpunit_suites whose plain-PHP test
# harness is named tests/contract/test-runner.php must take the no-PHPUnit path
# without invoking the WP Codebox runner (which may not even be installed on
# the controller). The classic plugin layout, phpunit.xml.dist plus
# tests/test-*.php, must still reach the WP Codebox runner.
#
# Self-contained: every Homeboy runtime helper the router resolves is stubbed
# here, so this runs with no Homeboy environment.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_PATH="$(cd "${SCRIPT_DIR}/../.." && pwd)"
RUNNER="${EXTENSION_PATH}/scripts/test/test-runner.sh"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

fail() {
    local file="$1"
    shift
    echo "FAIL: $*" >&2
    sed 's/^/  /' "$file" >&2
    exit 1
}

runner_prelude="${WORK_DIR}/runner-prelude.sh"
cat > "$runner_prelude" <<'SH'
homeboy_runner_init() {
    COMPONENT_PATH="${HOMEBOY_COMPONENT_PATH:?HOMEBOY_COMPONENT_PATH is required}"
    PLUGIN_PATH="$COMPONENT_PATH"
    EXTENSION_PATH="${HOMEBOY_EXTENSION_PATH:?HOMEBOY_EXTENSION_PATH is required}"
}
SH

settings_helper="${WORK_DIR}/settings.sh"
cat > "$settings_helper" <<'SH'
homeboy_settings_json() {
    local settings_json="${HOMEBOY_SETTINGS_JSON:-}"
    [ -n "$settings_json" ] || settings_json='{}'
    printf '%s' "$settings_json"
}
homeboy_setting() {
    local value
    value=$(homeboy_settings_json | jq -r "${2:-.$1}" 2>/dev/null || true)
    case "$value" in ""|null) printf '%s' "${3:-}" ;; *) printf '%s' "$value" ;; esac
}
homeboy_setting_json() {
    homeboy_settings_json | jq -c "${3:-.$1}" 2>/dev/null || printf '%s' "${2:-null}"
}
homeboy_setting_bool() {
    case "$(homeboy_setting "$1" "${3:-.$1}" "${2:-false}")" in
        true|TRUE|1|yes|YES|on|ON) printf 'true' ;;
        *) printf 'false' ;;
    esac
}
SH

results_writer="${WORK_DIR}/write-test-results.sh"
cat > "$results_writer" <<'SH'
homeboy_write_test_results() {
    jq -n --argjson total "$1" --argjson passed "$2" --argjson failed "$3" --argjson skipped "$4" --arg source "$5" \
        '{total: $total, passed: $passed, failed: $failed, skipped: $skipped, source: $source}' > "$HOMEBOY_TEST_RESULTS_FILE"
}
SH

# Stands in for the WP Codebox PHPUnit runner. It fails loudly so an unwanted
# invocation can never look like a pass.
wp_codebox_stub="${WORK_DIR}/wp-codebox-runner.sh"
cat > "$wp_codebox_stub" <<'SH'
#!/usr/bin/env bash
echo "WP_CODEBOX_RUNNER_INVOKED:${HOMEBOY_WORDPRESS_PHPUNIT_TEST_FILE:-full-suite}"
exit 97
SH
chmod +x "$wp_codebox_stub"

smoke_runner_stub="${WORK_DIR}/host-smoke-wp.sh"
cat > "$smoke_runner_stub" <<'SH'
#!/usr/bin/env bash
echo "HOST_SMOKE_WP_INVOKED:${HOMEBOY_WORDPRESS_HOST_SMOKE_FILES:-${HOMEBOY_WORDPRESS_HOST_SMOKE_FILE:-none}}"
exit 98
SH
chmod +x "$smoke_runner_stub"

run_router() {
    local component="$1"
    shift
    HOMEBOY_RUNTIME_RUNNER_PRELUDE="$runner_prelude" \
    HOMEBOY_RUNTIME_SETTINGS_HELPER="$settings_helper" \
    HOMEBOY_RUNTIME_WRITE_TEST_RESULTS="$results_writer" \
    HOMEBOY_RUNTIME_TEST_RUNNER_WP_CODEBOX="$wp_codebox_stub" \
    HOMEBOY_RUNTIME_TEST_RUNNER_HOST_SMOKE_WP="$smoke_runner_stub" \
    HOMEBOY_TEST_RESULTS_FILE="${WORK_DIR}/results.json" \
    HOMEBOY_EXTENSION_PATH="$EXTENSION_PATH" \
    HOMEBOY_COMPONENT_ID="fixture" \
    HOMEBOY_COMPONENT_PATH="$component" \
    HOMEBOY_COMPONENT_SHAPE="plugin" \
    HOMEBOY_SETTINGS_JSON="${SMOKE_SETTINGS_JSON:-}" \
        bash "$RUNNER" "$@"
}

# --- Case 1: undeclared test- prefix, plain-PHP harness ----------------------
undeclared="${WORK_DIR}/undeclared"
mkdir -p "${undeclared}/tests/contract"
cat > "${undeclared}/tests/contract/test-runner.php" <<'PHP'
<?php
// Plain PHP test harness (calls proc_open); not a PHPUnit test.
PHP
cat > "${undeclared}/tests/run.php" <<'PHP'
<?php
require __DIR__ . '/contract/test-runner.php';
PHP

set +e
run_router "$undeclared" > "${WORK_DIR}/undeclared.out" 2>&1
status=$?
set -e
if grep -Fq "WP_CODEBOX_RUNNER_INVOKED" "${WORK_DIR}/undeclared.out"; then
    fail "${WORK_DIR}/undeclared.out" "an undeclared tests/contract/test-runner.php must not invoke the WP Codebox PHPUnit runner"
fi
[ "$status" -eq 0 ] || fail "${WORK_DIR}/undeclared.out" "expected exit 0 for a component with no PHPUnit tests, got ${status}"
grep -Fq "Skipping PHPUnit: no canonical test files were discovered." "${WORK_DIR}/undeclared.out" \
    || fail "${WORK_DIR}/undeclared.out" "expected the no-PHPUnit-tests report"

# An explicitly requested undeclared test- file is not classified as PHPUnit either.
set +e
run_router "$undeclared" --file tests/contract/test-runner.php > "${WORK_DIR}/undeclared-file.out" 2>&1
status=$?
set -e
if grep -Fq "WP_CODEBOX_RUNNER_INVOKED" "${WORK_DIR}/undeclared-file.out"; then
    fail "${WORK_DIR}/undeclared-file.out" "--file on an undeclared test- file must not invoke the WP Codebox PHPUnit runner"
fi
[ "$status" -eq 2 ] || fail "${WORK_DIR}/undeclared-file.out" "expected an unclassified-file error (exit 2), got ${status}"

# A *Test.php file still signals PHPUnit without any config.
printf '%s\n' '<?php // PHPUnit test.' > "${undeclared}/tests/ContractTest.php"
set +e
run_router "$undeclared" > "${WORK_DIR}/suffix.out" 2>&1
set -e
grep -Fq "WP_CODEBOX_RUNNER_INVOKED:full-suite" "${WORK_DIR}/suffix.out" \
    || fail "${WORK_DIR}/suffix.out" "*Test.php must still reach the WP Codebox PHPUnit runner"
rm -f "${undeclared}/tests/ContractTest.php"

# A declared suite setting opts test- files in even without a config on disk.
set +e
SMOKE_SETTINGS_JSON='{"wp_codebox_phpunit_config":"tests/phpunit.xml"}' run_router "$undeclared" > "${WORK_DIR}/setting.out" 2>&1
set -e
grep -Fq "WP_CODEBOX_RUNNER_INVOKED:full-suite" "${WORK_DIR}/setting.out" \
    || fail "${WORK_DIR}/setting.out" "a declared wp_codebox_phpunit_config must opt test- files into PHPUnit"

# --- Case 2: classic plugin layout, phpunit.xml.dist + tests/test-foo.php -----
classic="${WORK_DIR}/classic"
mkdir -p "${classic}/tests"
cat > "${classic}/phpunit.xml.dist" <<'XML'
<?xml version="1.0"?>
<phpunit>
  <testsuites>
    <testsuite name="default">
      <directory prefix="test-" suffix=".php">./tests/</directory>
    </testsuite>
  </testsuites>
</phpunit>
XML
printf '%s\n' '<?php class Test_Foo extends WP_UnitTestCase {}' > "${classic}/tests/test-foo.php"

set +e
run_router "$classic" > "${WORK_DIR}/classic.out" 2>&1
set -e
grep -Fq "WP_CODEBOX_RUNNER_INVOKED:full-suite" "${WORK_DIR}/classic.out" \
    || fail "${WORK_DIR}/classic.out" "a declared phpunit.xml.dist with tests/test-*.php must invoke the WP Codebox PHPUnit runner"

set +e
run_router "$classic" --file tests/test-foo.php > "${WORK_DIR}/classic-file.out" 2>&1
set -e
grep -Fq "WP_CODEBOX_RUNNER_INVOKED:tests/test-foo.php" "${WORK_DIR}/classic-file.out" \
    || fail "${WORK_DIR}/classic-file.out" "--file on a declared test- file must invoke the WP Codebox PHPUnit runner"

echo "Undeclared test- prefix routing smoke passed"
