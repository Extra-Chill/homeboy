#!/usr/bin/env bash
set -euo pipefail

# A declared validation dependency that cannot be resolved must fail the
# resolver, and the export used by the test/trace/autoload runners must
# propagate that failure.
#
# Before this contract, an unresolved dependency was a `Warning:` and the run
# continued with a partial plugin graph. Every test touching the missing
# plugin then failed for reasons unrelated to the code under test — on
# extrachill-users this produced 109 phantom failures and Homeboy stamped the
# evidence `invalid_evidence` while still reporting a fake pass/fail count.
#
# The same file also covers the composer-install failure path: the full
# composer error must be surfaced, not a one-line warning, because the
# composer output is the only thing that says *why* (e.g. `requires php
# >=8.4` on a runner that got PHP 8.3 because setup-php was skipped).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HELPER="${SCRIPT_DIR}/../scripts/lib/validation-dependencies.sh"
TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

# shellcheck source=/dev/null
source "$HELPER"

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

COMPONENT_DIR="${TMPDIR}/component"
mkdir -p "${COMPONENT_DIR}/present-dep"
cat > "${COMPONENT_DIR}/present-dep/present-dep.php" <<'PHP'
<?php
/**
 * Plugin Name: Present Dep
 */
PHP

export _HOMEBOY_DEP_PLUGIN_PATH="$COMPONENT_DIR"

# Stub the settings source so the resolver sees two declared dependencies:
# one that exists as a plugin-shaped sibling and one that does not exist
# anywhere. Stub the entry resolver so the missing slug never reaches the
# GitHub clone fallback (keeps the smoke offline and deterministic).
homeboy_get_validation_dependencies_raw() {
    printf '%s\n' '["present-dep", "does-not-exist-anywhere"]'
}

_homeboy_resolve_validation_dependency_entry_path() {
    local dependency="${1:-}"
    case "$dependency" in
        present-dep) printf '%s\n' "${COMPONENT_DIR}/present-dep" ;;
        *) return 1 ;;
    esac
}

homeboy_get_requires_plugins_from_header() {
    return 0
}

# 1. Resolver returns non-zero and names the dependency.
set +e
resolver_output=$(homeboy_resolve_validation_dependency_paths "$COMPONENT_DIR" 2>&1)
resolver_exit=$?
set -e

[ "$resolver_exit" -ne 0 ] || fail "resolver must fail when a declared dependency is unresolved (exit ${resolver_exit})"
grep -F "Could not resolve WordPress validation dependency 'does-not-exist-anywhere'" <<< "$resolver_output" >/dev/null \
    || fail "resolver should name the unresolved dependency: ${resolver_output}"
grep -F "Refusing to continue with a partial dependency graph" <<< "$resolver_output" >/dev/null \
    || fail "resolver should explain why it refused: ${resolver_output}"
if grep -F 'Warning: Could not resolve' <<< "$resolver_output" >/dev/null; then
    fail "unresolved dependency must be an Error, not a Warning: ${resolver_output}"
fi

# 2. The export used by the runners propagates the failure and does not
#    export a partial HOMEBOY_WORDPRESS_DEPENDENCY_PATHS.
unset HOMEBOY_WORDPRESS_DEPENDENCY_PATHS
set +e
export_output=$(homeboy_export_validation_dependency_paths "$COMPONENT_DIR" 2>&1)
export_exit=$?
set -e

[ "$export_exit" -eq 2 ] || fail "export must report a setup failure (exit ${export_exit}): ${export_output}"
[ -z "${HOMEBOY_WORDPRESS_DEPENDENCY_PATHS:-}" ] \
    || fail "export must not publish a partial dependency list: ${HOMEBOY_WORDPRESS_DEPENDENCY_PATHS}"

# Drive the full test runner. The missing explicit path keeps resolution offline.
mkdir -p "${COMPONENT_DIR}/tests"
printf '%s\n' '<?php echo "SMOKE_RAN\n";' > "${COMPONENT_DIR}/tests/dependency-smoke.php"
printf '%s\n' '<?php // Fixture PHPUnit selection.' > "${COMPONENT_DIR}/tests/FixtureTest.php"
printf '%s\n' '<phpunit><testsuites><testsuite name="fixture"><directory>tests</directory></testsuite></testsuites></phpunit>' > "${COMPONENT_DIR}/phpunit.xml"
printf '%s\n' '#!/usr/bin/env bash' 'echo PHPUNIT_RAN' > "${TMPDIR}/phpunit-backend.sh"
chmod +x "${TMPDIR}/phpunit-backend.sh"
settings=$(jq -nc --arg dependency "${TMPDIR}/missing-dependency" '{validation_dependencies: [{path: $dependency, plugin_slug: "does-not-exist-anywhere"}], standalone_php_test_paths: ["tests/dependency-smoke.php"]}')
runner_exit=0
runtime_helpers="${SCRIPT_DIR}/../../../crates/homeboy-core/src/extension/runtime"
runner_output=$(HOMEBOY_RUNTIME_RUNNER_PRELUDE="${runtime_helpers}/runner-prelude.sh" \
    HOMEBOY_RUNTIME_SETTINGS_HELPER="${runtime_helpers}/settings.sh" \
    HOMEBOY_EXTENSION_PATH="${SCRIPT_DIR}/.." \
    HOMEBOY_COMPONENT_ID=component HOMEBOY_COMPONENT_PATH="$COMPONENT_DIR" \
    HOMEBOY_COMPONENT_SHAPE=plugin HOMEBOY_SETTINGS_JSON="$settings" \
    HOMEBOY_RUNTIME_TEST_RUNNER_WP_CODEBOX="${TMPDIR}/phpunit-backend.sh" \
    bash "${SCRIPT_DIR}/../scripts/test/test-runner.sh" 2>&1) || runner_exit=$?
[ "$runner_exit" -eq 2 ] || fail "test runner must report a setup failure (exit ${runner_exit}): ${runner_output}"
grep -Fq "Could not resolve WordPress validation dependency '${TMPDIR}/missing-dependency'" <<< "$runner_output" \
    || fail "test runner should retain the resolver error: ${runner_output}"
if grep -Eq 'SMOKE_RAN|PHPUNIT_RAN' <<< "$runner_output"; then
    fail "test runner must not run either backend after dependency setup fails: ${runner_output}"
fi

# A smoke that fails with exit 2 is a test failure, and PHPUnit still runs.
printf '%s\n' '<?php exit(2);' > "${COMPONENT_DIR}/tests/dependency-smoke.php"
settings=$(jq -nc '{standalone_php_test_paths: ["tests/dependency-smoke.php"]}')
runner_exit=0
runner_output=$(HOMEBOY_RUNTIME_RUNNER_PRELUDE="${runtime_helpers}/runner-prelude.sh" \
    HOMEBOY_RUNTIME_SETTINGS_HELPER="${runtime_helpers}/settings.sh" \
    HOMEBOY_EXTENSION_PATH="${SCRIPT_DIR}/.." \
    HOMEBOY_COMPONENT_ID=component HOMEBOY_COMPONENT_PATH="$COMPONENT_DIR" \
    HOMEBOY_COMPONENT_SHAPE=plugin HOMEBOY_SETTINGS_JSON="$settings" \
    HOMEBOY_RUNTIME_TEST_RUNNER_WP_CODEBOX="${TMPDIR}/phpunit-backend.sh" \
    bash "${SCRIPT_DIR}/../scripts/test/test-runner.sh" 2>&1) || runner_exit=$?
[ "$runner_exit" -eq 1 ] || fail "a smoke exiting 2 must stay a test failure (exit ${runner_exit}): ${runner_output}"
grep -Fq PHPUNIT_RAN <<< "$runner_output" || fail "PHPUnit must run after a failed smoke: ${runner_output}"

# 3. With every declared dependency resolvable, the resolver succeeds and the
#    strict path is not triggered.
homeboy_get_validation_dependencies_raw() {
    printf '%s\n' '["present-dep"]'
}
ok_output=$(homeboy_resolve_validation_dependency_paths "$COMPONENT_DIR" 2>&1) \
    || fail "resolver must succeed when every declared dependency resolves: ${ok_output}"
grep -F "${COMPONENT_DIR}/present-dep" <<< "$ok_output" >/dev/null \
    || fail "resolver should emit the resolved path: ${ok_output}"

# 4. A composer install failure surfaces the composer error, not a one-liner.
if command -v composer >/dev/null 2>&1 && command -v php >/dev/null 2>&1; then
    BROKEN_DEP="${TMPDIR}/broken-composer-dep"
    mkdir -p "$BROKEN_DEP"
    cat > "${BROKEN_DEP}/broken-composer-dep.php" <<'PHP'
<?php
/**
 * Plugin Name: Broken Composer Dep
 */
PHP
    # An impossible PHP constraint is the same failure class as a dependency
    # that requires a newer PHP than the runner installed.
    cat > "${BROKEN_DEP}/composer.json" <<'JSON'
{
  "name": "homeboy-smoke/broken-composer-dep",
  "require": {
    "php": ">=99.0"
  }
}
JSON

    set +e
    prepare_output=$(_homeboy_prepare_cloned_dependency "$BROKEN_DEP" 2>&1)
    prepare_exit=$?
    set -e

    [ "$prepare_exit" -ne 0 ] || fail "composer failure must fail dependency preparation"
    grep -F "Error: Could not install Composer dependencies" <<< "$prepare_output" >/dev/null \
        || fail "composer failure should be reported as an Error: ${prepare_output}"
    grep -F "Composer output (PHP" <<< "$prepare_output" >/dev/null \
        || fail "composer failure should report the PHP version composer ran under: ${prepare_output}"
    grep -Fi "requires php" <<< "$prepare_output" >/dev/null \
        || fail "composer's own problem report must be surfaced, not swallowed: ${prepare_output}"
else
    echo "composer/php unavailable; skipping composer-failure surface check" >&2
fi

# 5. WordPress.org downloads retry transient failures with backoff, a bounded
#    number of times; a permanent failure stops at once. The final error names
#    the URL and HTTP status. The fake curl plays one "status:exit" per attempt
#    and repeats the last one.
(
    export HOMEBOY_CACHE_DIR="${TMPDIR}/download-cache"
    curl() {
        local count=0 step output=""
        [ ! -f "${TMPDIR}/curl-count" ] || count=$(cat "${TMPDIR}/curl-count")
        printf '%s\n' "$((count + 1))" > "${TMPDIR}/curl-count"
        [ "$count" -lt "${#curl_steps[@]}" ] || count=$((${#curl_steps[@]} - 1))
        step="${curl_steps[$count]}"
        while [ "$#" -gt 0 ]; do
            [ "$1" != "-o" ] || output="$2"
            shift
        done
        : > "$output"
        printf '%s' "${step%%:*}"
        return "${step##*:}"
    }
    unzip() { mkdir -p "$4/demo-plugin"; }
    sleep() { printf '%s\n' "$1" >> "${TMPDIR}/sleeps"; }

    # expected exit, expected attempts, expected backoff, final error, steps...
    check_download() {
        local expected_exit="$1" expected_attempts="$2" expected_sleeps="$3" expected_error="$4"
        shift 4
        curl_steps=("$@")
        rm -rf "$HOMEBOY_CACHE_DIR" "${TMPDIR}/curl-count" "${TMPDIR}/sleeps"
        : > "${TMPDIR}/sleeps"
        local actual_exit=0 error
        _homeboy_materialize_wordpress_org_zip_dependency demo-plugin \
            > "${TMPDIR}/download.out" 2> "${TMPDIR}/download.err" || actual_exit=$?
        error=$(cat "${TMPDIR}/download.err")
        [ "$actual_exit" -eq "$expected_exit" ] || fail "download [$*] exited ${actual_exit}: ${error}"
        [ "$(cat "${TMPDIR}/curl-count")" = "$expected_attempts" ] || fail "download [$*] made $(cat "${TMPDIR}/curl-count") attempts"
        [ "$(paste -sd' ' "${TMPDIR}/sleeps")" = "$expected_sleeps" ] || fail "download [$*] backoff: $(paste -sd' ' "${TMPDIR}/sleeps")"
        if [ -n "$expected_error" ]; then
            grep -F "Error: Could not download WordPress validation dependency from https://downloads.wordpress.org/plugin/demo-plugin.latest-stable.zip: ${expected_error}" <<< "$error" >/dev/null \
                || fail "download [$*] final error: ${error}"
        else
            grep -F "/demo-plugin" "${TMPDIR}/download.out" >/dev/null || fail "download [$*] printed no path"
        fi
    }

    check_download 0 1 "" "" 200:0
    check_download 0 4 "2 4 8" "" 502:22 429:22 000:7 200:0
    check_download 1 5 "2 4 8 16" "HTTP status 502" 502:22
    check_download 1 1 "" "HTTP status 404" 404:22
)

echo "Validation dependency unresolved-fatal smoke passed"
