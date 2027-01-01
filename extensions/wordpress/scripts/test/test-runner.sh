#!/usr/bin/env bash
set -euo pipefail

# Test runner router for WordPress Homeboy extension.
#
# Plugin/theme PHPUnit tests and core-dev checkouts run through the selected
# WordPress runtime backend. PHP smoke scripts can declare a standalone PHP
# environment through the component's homeboy.json extension settings.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED_LIB_DIR="${HOMEBOY_SHARED_LIB_DIR:-}"
if [ -z "$SHARED_LIB_DIR" ] && [ -n "${HOMEBOY_EXTENSION_PATH:-}" ] && [ -d "${HOMEBOY_EXTENSION_PATH}/../scripts/lib" ]; then
    SHARED_LIB_DIR="$(cd "${HOMEBOY_EXTENSION_PATH}/../scripts/lib" && pwd)"
fi
SHARED_LIB_DIR="${SHARED_LIB_DIR:-$(cd "${SCRIPT_DIR}/../../../scripts/lib" && pwd)}"

# shellcheck source=/dev/null
source "${SHARED_LIB_DIR}/runner-harness.sh"
homeboy_runner_harness_init --sidecar-writer --component-alias PLUGIN_PATH
homeboy_runner_harness_load_adapter test-failures-adapter

SMOKE_RUNNER="${HOMEBOY_RUNTIME_TEST_RUNNER_HOST_SMOKE_WP:-${SCRIPT_DIR}/test-runner-host-smoke-wp.sh}"
WP_CODEBOX_RUNNER="${HOMEBOY_RUNTIME_TEST_RUNNER_WP_CODEBOX:-${SCRIPT_DIR}/test-runner-wp-codebox.sh}"
CORE_WP_CODEBOX_RUNNER="${HOMEBOY_RUNTIME_TEST_RUNNER_CORE_WP_CODEBOX:-${SCRIPT_DIR}/test-runner-core-dev-wp-codebox.sh}"
WORDPRESS_TEST_RUNTIME_BACKEND="${HOMEBOY_WORDPRESS_TEST_RUNTIME_BACKEND:-wp-codebox}"

SETTINGS_HELPER="$(homeboy_runner_harness_resolve_helper HOMEBOY_RUNTIME_SETTINGS_HELPER settings.sh)" || exit 1
PROJECT_SCRIPTS_HELPER="${HOMEBOY_RUNTIME_PROJECT_SCRIPTS_HELPER:-${SHARED_LIB_DIR}/project-scripts.sh}"
# shellcheck source=/dev/null
source "$SETTINGS_HELPER"
if [ -f "$PROJECT_SCRIPTS_HELPER" ]; then
    # shellcheck source=/dev/null
    source "$PROJECT_SCRIPTS_HELPER"
fi

# Resolves `wp-scripts` to the extension's own pinned @wordpress/scripts for
# declared JS test scripts (`wp-scripts test-unit-js`) that a component
# invokes without vendoring a local copy (#2870).
WP_SCRIPTS_TOOLCHAIN_HELPER="${HOMEBOY_RUNTIME_WP_SCRIPTS_TOOLCHAIN:-${SCRIPT_DIR}/../lib/wp-scripts-toolchain.sh}"
# shellcheck source=../lib/wp-scripts-toolchain.sh
source "$WP_SCRIPTS_TOOLCHAIN_HELPER"

# Standalone PHP smokes receive WordPress core source from WP Codebox.
WP_CODEBOX_PATHS_HELPER="${HOMEBOY_RUNTIME_WP_CODEBOX_PATHS:-${SCRIPT_DIR}/../lib/wp-codebox-paths.sh}"
# shellcheck source=../lib/wp-codebox-paths.sh
source "$WP_CODEBOX_PATHS_HELPER"

if [ "${HOMEBOY_DEBUG:-}" = "1" ]; then
    echo "DEBUG: Extension path: $EXTENSION_PATH"
    echo "DEBUG: Component: ${HOMEBOY_COMPONENT_ID:-none}"
    echo "DEBUG: Component path: ${COMPONENT_PATH:-$(pwd)}"
fi

# Canonical PHPUnit discovery for the inventory producer. It applies the same
# declaration rule the runtime router does (homeboy_wordpress_declares_phpunit_config):
# without a declared PHPUnit config only `*Test.php` is PHPUnit, so an
# undeclared `test-*.php` script never enters the inventory, and a component
# with no `*Test.php` under its PHPUnit root gets an empty discovery without
# requiring WP Codebox on the controller (#19766).
homeboy_wordpress_discover_phpunit_files() {
    local output_file="$1"
    local discovery_tmp
    local phpunit_root
    local phpunit_status=0
    local declared=0

    homeboy_wordpress_declares_phpunit_config || declared=$?
    if [ "$declared" -ne 0 ]; then
        phpunit_root="$(homeboy_wordpress_full_suite_phpunit_root || true)"
        if [ -n "$phpunit_root" ]; then
            homeboy_wordpress_has_phpunit_tests "$phpunit_root" || phpunit_status=$?
            if [ "$phpunit_status" -gt 1 ]; then
                echo "ERROR: unable to inspect PHPUnit test root: ${phpunit_root}" >&2
                return 1
            fi
            if [ "$phpunit_status" -eq 1 ]; then
                printf '%s\n' '{"schema":"wp-codebox/phpunit-discovery/v1","files":[]}' > "$output_file"
                return 0
            fi
        fi
    fi

    discovery_tmp="$(mktemp)" || return 1
    if ! HOMEBOY_WORDPRESS_PHPUNIT_DISCOVERY_ONLY=1 bash "$WP_CODEBOX_RUNNER" > "$discovery_tmp"; then
        rm -f "$discovery_tmp"
        echo "ERROR: WP Codebox canonical PHPUnit discovery failed." >&2
        return 1
    fi
    if ! jq -e '.schema == "wp-codebox/phpunit-discovery/v1" and (.files | type == "array")' "$discovery_tmp" >/dev/null 2>&1; then
        rm -f "$discovery_tmp"
        echo "ERROR: WP Codebox returned an invalid canonical PHPUnit discovery result." >&2
        return 1
    fi
    if [ "$declared" -ne 0 ]; then
        if ! jq -c '.files |= map(select(split("/") | last | endswith("Test.php")))' "$discovery_tmp" > "$output_file"; then
            rm -f "$discovery_tmp"
            echo "ERROR: could not filter the canonical PHPUnit discovery result." >&2
            return 1
        fi
        rm -f "$discovery_tmp"
        return 0
    fi
    mv "$discovery_tmp" "$output_file"
}

# PHPUnit declaration helpers live above the inventory-only branch: the
# inventory producer must apply the same "is this PHPUnit?" rule the runtime
# router does (#19766).
homeboy_wordpress_resolve_wp_codebox_sandbox_path() {
    local sandbox_path="$1"
    local settings_json="${HOMEBOY_SETTINGS_JSON:-}"
    [ -n "$settings_json" ] || settings_json="{}"

    if [ -e "$sandbox_path" ]; then
        printf '%s\n' "$sandbox_path"
        return 0
    fi

    printf '%s' "$settings_json" | jq -r --arg sandboxPath "$sandbox_path" '
        (.wp_codebox_phpunit_mounts // [])[]
        | select((.source // "") != "" and (.target // "") != "")
        | (.target | rtrimstr("/")) as $target
        | (.source | rtrimstr("/")) as $source
        | select($sandboxPath == $target or ($sandboxPath | startswith($target + "/")))
        | $source + ($sandboxPath | sub("^" + ($target | gsub("([][\\.^$*+?{}|()-])"; "\\\\\\1")); ""))
    ' 2>/dev/null | while IFS= read -r candidate; do
        if [ -e "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
}

homeboy_wordpress_full_suite_phpunit_root() {
    local configured_root
    local resolved_root

    configured_root="$(homeboy_setting wp_codebox_phpunit_test_root '.wp_codebox_phpunit_test_root' '')"
    if [ -z "$configured_root" ]; then
        printf '%s\n' "${PLUGIN_PATH}/tests"
        return 0
    fi

    resolved_root="$(homeboy_wordpress_resolve_wp_codebox_sandbox_path "$configured_root" || true)"
    [ -n "$resolved_root" ] || return 1
    printf '%s\n' "$resolved_root"
}

# Whether the component declares a PHPUnit config or suite: a component
# phpunit.xml(.dist), phpunit.<N>.xml(.dist), wp_codebox_phpunit_config, or
# wp_codebox_phpunit_suites. The adapter selects a compatible version after
# dependencies are materialized; the router only needs the declaration.
# Only a declared config can opt `test-*.php` files into PHPUnit (the classic
# WordPress plugin layout); without one, `test-*.php` is just a script name
# (for example a plain-PHP test harness) and only `*Test.php` signals PHPUnit,
# matching the managed-bootstrap default suite the WP Codebox adapter
# synthesizes (<directory suffix="Test.php">tests</directory>).
homeboy_wordpress_declares_phpunit_config() {
    local candidate
    local settings_json="${HOMEBOY_SETTINGS_JSON:-}"
    [ -n "$settings_json" ] || settings_json="{}"

    for candidate in "$PLUGIN_PATH"/phpunit.xml "$PLUGIN_PATH"/phpunit.xml.dist "$PLUGIN_PATH"/phpunit.*.xml "$PLUGIN_PATH"/phpunit.*.xml.dist; do
        if [ -f "$candidate" ] && [[ "${candidate##*/}" =~ ^phpunit(\.[1-9][0-9]*)?\.xml(\.dist)?$ ]]; then
            return 0
        fi
    done
    printf '%s' "$settings_json" | jq -e '
        ((.wp_codebox_phpunit_config // "") | type == "string" and length > 0)
        or ((.wp_codebox_phpunit_suites // []) | type == "array" and length > 0)
    ' >/dev/null 2>&1
}

homeboy_wordpress_has_phpunit_tests() {
    local test_root="$1"
    local test_file
    local name_filter=(-name '*Test.php')

    [ -d "$test_root" ] || return 1
    if homeboy_wordpress_declares_phpunit_config; then
        name_filter+=(-o -name 'test-*.php')
    fi
    if ! test_file="$(find "$test_root" -type f \( "${name_filter[@]}" \) -print -quit)"; then
        return 2
    fi
    [ -n "$test_file" ]
}

# Test environment declarations. These helpers live above the
# inventory-only branch because inventory mode must enumerate the same declared
# standalone PHP suite the full-suite selector runs, without executing any of
# it; everything below consumes them at runtime only.

# Components declare per-file test environments in their homeboy.json extension
# settings; there is no other consumer-repo declaration file.
#
#   standalone_php_test_paths  executable PHP scripts that run on host PHP with
#                              no booted WordPress. Absent means the convention
#                              default ["tests/**/*-smoke.php"]; present
#                              replaces it, so [] selects none.
#   wordpress_test_paths       PHP smokes that need a booted WordPress.
#                              Full-suite runs execute them through the
#                              host-smoke backend.
#   test_path_excludes         fixtures/helpers removed from both lists.
#
# test_path_resolver.py is the only implementation of these globs; the
# inventory producer imports the same module. A file matching both lists is a
# booted-WordPress test. The selection resolves once per run and caches.
homeboy_wordpress_resolve_test_paths() {
    local resolved environment path

    [ -z "${HOMEBOY_WORDPRESS_TEST_PATHS_RESOLVED+x}" ] || return 0
    resolved="$(python3 "${SCRIPT_DIR}/test_path_resolver.py" "$PLUGIN_PATH")" || return 2

    HOMEBOY_WORDPRESS_STANDALONE_PHP_TEST_FILES=""
    HOMEBOY_WORDPRESS_WORDPRESS_TEST_FILES=""
    while IFS=$'\t' read -r environment path; do
        [ -n "$path" ] || continue
        case "$environment" in
            standalone-php) HOMEBOY_WORDPRESS_STANDALONE_PHP_TEST_FILES+="${HOMEBOY_WORDPRESS_STANDALONE_PHP_TEST_FILES:+$'\n'}${path}" ;;
            wordpress) HOMEBOY_WORDPRESS_WORDPRESS_TEST_FILES+="${HOMEBOY_WORDPRESS_WORDPRESS_TEST_FILES:+$'\n'}${path}" ;;
        esac
    done <<< "$resolved"
    HOMEBOY_WORDPRESS_TEST_PATHS_RESOLVED=1
}

# Membership in a newline-delimited resolved list. Returns 2 when the settings
# are invalid so callers fail closed instead of silently dropping tests.
homeboy_wordpress_in_resolved_test_files() {
    local list_var="$1"
    local test_file="$2"

    homeboy_wordpress_resolve_test_paths || return 2
    [[ $'\n'"${!list_var}"$'\n' == *$'\n'"${test_file}"$'\n'* ]]
}

homeboy_wordpress_is_declared_wordpress_test_file() {
    homeboy_wordpress_in_resolved_test_files HOMEBOY_WORDPRESS_WORDPRESS_TEST_FILES "$1"
}

homeboy_wordpress_is_declared_standalone_php_test_file() {
    homeboy_wordpress_in_resolved_test_files HOMEBOY_WORDPRESS_STANDALONE_PHP_TEST_FILES "$1"
}

# Resolve the environment a selected PHP smoke runs in: standalone-php when the
# resolved standalone selection holds it, otherwise booted WordPress.
homeboy_wordpress_test_environment() {
    local test_file="$1"
    local declared_status

    if homeboy_wordpress_is_declared_standalone_php_test_file "$test_file"; then
        printf '%s\n' "standalone-php"
        return 0
    else
        declared_status=$?
        [ "$declared_status" -eq 1 ] || return "$declared_status"
    fi
    printf '%s\n' "wordpress"
}

homeboy_wordpress_collect_full_suite_standalone_php_files() {
    local test_rel candidates

    homeboy_wordpress_resolve_test_paths || return 2
    FULL_SUITE_STANDALONE_PHP_FILES="$HOMEBOY_WORDPRESS_STANDALONE_PHP_TEST_FILES"
    FULL_SUITE_STANDALONE_PHP_SELECTED=0
    while IFS= read -r test_rel; do
        [ -n "$test_rel" ] || continue
        FULL_SUITE_STANDALONE_PHP_SELECTED=$((FULL_SUITE_STANDALONE_PHP_SELECTED + 1))
        echo "FULL_SUITE_STANDALONE_PHP_ROUTE:${test_rel}:runner=host-php-smoke"
    done <<< "$FULL_SUITE_STANDALONE_PHP_FILES"
    FULL_SUITE_STANDALONE_PHP_ROUTED="$FULL_SUITE_STANDALONE_PHP_SELECTED"
    # Every other component PHP file keeps its PHPUnit/support-file
    # classification; the ledger counts it as excluded from this suite.
    candidates="$(find "$PLUGIN_PATH" -type f -name '*.php' -print | wc -l)"
    FULL_SUITE_STANDALONE_PHP_EXCLUDED=$((candidates - FULL_SUITE_STANDALONE_PHP_SELECTED))
}

# Regenerate the current test inventory without running any of it: canonical
# PHPUnit discovery plus the resolved standalone PHP suite, exactly the suite
# full-suite execution would run, bound to the fingerprints core re-derives.
# Inventory-only mode writes the plan-time document with this; shard replay
# regenerates with it to prove an assigned shard still matches the current
# suite.
homeboy_wordpress_regenerate_test_inventory() {
    local output_file="$1"
    local runner="$2"
    local discovery_tmp

    # Fail closed on invalid test-path settings before asking WP Codebox for
    # discovery; the producer resolves the same selection through the shared
    # resolver module.
    homeboy_wordpress_resolve_test_paths || return 2
    discovery_tmp="$(mktemp)" || return 1
    if ! homeboy_wordpress_discover_phpunit_files "$discovery_tmp"; then
        rm -f "$discovery_tmp"
        return 2
    fi
    if ! python3 "${SCRIPT_DIR}/test-inventory.py" \
        --project "$PLUGIN_PATH" \
        --extension-path "$EXTENSION_PATH" \
        --runner "$runner" \
        --package "${HOMEBOY_COMPONENT_ID:-wordpress}" \
        --discovery-file "$discovery_tmp" \
        --output "$output_file"; then
        rm -f "$discovery_tmp"
        return 2
    fi
    rm -f "$discovery_tmp"
}

# Inventory-only mode enumerates the suite without running any of it, so that
# Homeboy can plan bounded shards. It must return before any runner is selected:
# a producer that executed tests would defeat the point, and core deliberately
# withholds the changed-scope environment here because an inventory is a
# complete enumeration rather than a changed-test execution.
#
# The enumerated suite is the one full-suite execution runs: WP Codebox
# canonical PHPUnit discovery plus the resolved standalone PHP suite. Empty
# PHPUnit discovery is valid when the standalone selection is non-empty, because a
# component's default release suite may be entirely standalone (#2719).
#
# The document is written by a Python producer, not by this shell, because the
# `inventory_fingerprint` contract is literally Python's
# `json.dumps(..., sort_keys=True, separators=(",", ":"))` byte layout, which
# core reproduces by hand when it re-derives the fingerprint. (#12394)
if [ "${HOMEBOY_TEST_INVENTORY_ONLY:-}" = "1" ]; then
    if [ -z "${HOMEBOY_TEST_INVENTORY_FILE:-}" ]; then
        echo "Error: HOMEBOY_TEST_INVENTORY_ONLY is set without HOMEBOY_TEST_INVENTORY_FILE." >&2
        exit 2
    fi
    INVENTORY_TOOL="${SCRIPT_DIR}/test-inventory.py"
    if [ ! -f "$INVENTORY_TOOL" ]; then
        echo "Error: WordPress test inventory producer is missing: ${INVENTORY_TOOL}" >&2
        exit 2
    fi
    inventory_data="$(mktemp)" || {
        echo "Error: could not create temporary WordPress test inventory." >&2
        exit 1
    }
    if ! homeboy_wordpress_regenerate_test_inventory "$inventory_data" "${HOMEBOY_WORDPRESS_INVENTORY_RUNNER:-wordpress}"; then
        rm -f "$inventory_data"
        exit 1
    fi
    if ! cp "$inventory_data" "$HOMEBOY_TEST_INVENTORY_FILE"; then
        rm -f "$inventory_data"
        exit 1
    fi
    cat "$inventory_data"
    rm -f "$inventory_data"
    exit 0
fi

# Keep a parent around all routing/exec paths so child PHP processes inherit
# the same ini and every route is merged before returning the suite status.
if [ "${HOMEBOY_COVERAGE:-}" = "1" ] && [ "${HOMEBOY_PHP_COVERAGE_ACTIVE:-}" != "1" ]; then
    php_bin="${HOMEBOY_PHP_BIN:-php}"
    # Probe override is intentionally probe-only (also supports missing-driver smokes).
    pcov_probe="${HOMEBOY_PCOV_PROBE_BIN:-$php_bin}"
    coverage_load=""
    if ! "$pcov_probe" -r 'exit(extension_loaded("pcov") ? 0 : 1);' 2>/dev/null; then
        coverage_load="extension=pcov"
        if ! "$pcov_probe" -d extension=pcov -r 'exit(extension_loaded("pcov") ? 0 : 1);' 2>/dev/null; then
            php_version="$("$php_bin" -r 'echo PHP_MAJOR_VERSION, ".", PHP_MINOR_VERSION;')"
            echo "ERROR: Coverage requires pcov: install pcov for PHP ${php_version} on runner $(hostname), and ensure php -d extension=pcov can load it." >&2
            exit 1
        fi
    fi
    coverage_tmp="$(mktemp -d)"
    trap 'rm -rf "$coverage_tmp"' EXIT
    mkdir -p "$coverage_tmp/ini" "$coverage_tmp/maps"
    coverage_source="${PLUGIN_PATH}/src"
    [ -d "$coverage_source" ] || coverage_source="$PLUGIN_PATH"
    coverage_summary="${HOMEBOY_COVERAGE_FILE:-${PLUGIN_PATH}/coverage.json}"
    coverage_artifacts="$(dirname "$coverage_summary")"
    mkdir -p "$coverage_artifacts"
    printf '%s\npcov.enabled=1\npcov.directory="%s"\nauto_prepend_file="%s"\n' \
        "$coverage_load" "$coverage_source" "${SCRIPT_DIR}/coverage-collector.php" > "$coverage_tmp/ini/coverage.ini"
    coverage_status=0
    PHP_INI_SCAN_DIR=":${coverage_tmp}/ini" \
    HOMEBOY_PHP_COVERAGE_ACTIVE=1 HOMEBOY_PCOV_MAP_DIR="${coverage_tmp}/maps" \
        bash "$0" "$@" || coverage_status=$?
    "$php_bin" "${SCRIPT_DIR}/merge-coverage.php" "$coverage_tmp/maps" "$coverage_source" \
        "$PLUGIN_PATH" "$coverage_artifacts" || exit 1
    "$php_bin" "${SCRIPT_DIR}/parse-coverage.php" "$coverage_artifacts/coverage.xml" "$PLUGIN_PATH" > "$coverage_summary" || exit 1
    if ! "$php_bin" -r '
        $data = json_decode(file_get_contents($argv[1]), true);
        $pct = $data["totals"]["lines"]["pct"];
        echo "Coverage: {$pct}% lines\n";
        if ($argv[2] !== "" && (!is_numeric($argv[2]) || $pct < (float) $argv[2])) {
            fwrite(STDERR, "COVERAGE FAILED: {$pct}% is below minimum {$argv[2]}%\n");
            exit(1);
        }
    ' "$coverage_summary" "${HOMEBOY_COVERAGE_MIN:-}"; then
        exit 1
    fi
    exit "$coverage_status"
fi

# WordPress tests run through the selected runtime backend against real
# WordPress. The default suite is PHPUnit plus the resolved standalone PHP and
# wordpress_test_paths selections. Any smoke can also be selected explicitly
# with --file, --host-smoke-file, or the HOMEBOY_WORDPRESS_HOST_SMOKE_FILES
# scope environment.

# Standalone smokes read a sibling by its checkout path, so a prepared copy
# elsewhere is not enough: lend the prepared vendor tree to the checkout while
# the smokes run. The prepared tree has no dev packages and an authoritative
# classmap, so it must not stay behind as the checkout's own vendor directory.
# Each stage directory holds the displaced vendor tree, if any, and names the
# marker that identifies the lent one.
STANDALONE_LENT_VENDOR_STAGES=()

homeboy_wordpress_lend_standalone_vendor() {
    local dependency_path="$1" prepared_path="$2" stage

    stage="$(mktemp -d "${dependency_path}/.homeboy-vendor.XXXXXX")" || return 1
    STANDALONE_LENT_VENDOR_STAGES+=("$stage")
    cp -a "${prepared_path}/vendor" "${stage}/prepared" || return 1
    : > "${stage}/prepared/${stage##*/}" || return 1
    if [ -e "${dependency_path}/vendor" ] || [ -L "${dependency_path}/vendor" ]; then
        mv "${dependency_path}/vendor" "${stage}/original" || return 1
    fi
    mv "${stage}/prepared" "${dependency_path}/vendor"
}

homeboy_wordpress_return_standalone_vendors() {
    local stage vendor

    for stage in ${STANDALONE_LENT_VENDOR_STAGES[@]+"${STANDALONE_LENT_VENDOR_STAGES[@]}"}; do
        vendor="${stage%/*}/vendor"
        if [ -e "${vendor}/${stage##*/}" ]; then
            rm -rf -- "$vendor"
        fi
        if [ -e "${stage}/original" ] || [ -L "${stage}/original" ]; then
            # Keep the stage if its vendor tree cannot go back.
            { [ ! -e "$vendor" ] && mv "${stage}/original" "$vendor"; } || continue
        fi
        rm -rf -- "$stage"
    done
    STANDALONE_LENT_VENDOR_STAGES=()
}

# Resolve declared validation dependencies into the same environment contract
# the booted-WordPress backend publishes: a JSON roster plus one variable per
# dependency slug. A standalone smoke that needs a cross-plugin checkout can
# then read it from the declaration instead of an ambient caller-supplied path.
homeboy_wordpress_standalone_dependency_environment() {
    local helper="${HOMEBOY_RUNTIME_VALIDATION_DEPENDENCIES:-${SCRIPT_DIR}/../lib/validation-dependencies.sh}"

    STANDALONE_DEPENDENCY_ROOTS_JSON="{}"
    STANDALONE_DEPENDENCY_ENV_NAMES=()
    STANDALONE_DEPENDENCY_ENV_VALUES=()

    if ! type homeboy_export_validation_dependency_paths >/dev/null 2>&1; then
        # shellcheck source=/dev/null
        source "$helper" || return $?
    fi
    # No backend can produce a suite verdict with an unresolved dependency.
    homeboy_export_validation_dependency_paths "$PLUGIN_PATH" || exit $?
    [ -n "${HOMEBOY_WORDPRESS_DEPENDENCY_PATHS:-}" ] || return 0

    local dependency_path dependency_slug legacy_name
    local artifacts_dir="" prepared_path dependency_index
    local -a unhydrated_paths=() prepared_paths=()
    if type homeboy_hydrate_validation_dependency_for_smoke >/dev/null 2>&1; then
        homeboy_runner_harness_append_exit_trap "trap -- 'homeboy_wordpress_return_standalone_vendors' EXIT"
        homeboy_runner_harness_temp_dir artifacts_dir || return 1
    fi
    while IFS= read -r dependency_path; do
        [ -n "$dependency_path" ] || continue
        [ -d "$dependency_path" ] || continue
        if type homeboy_get_validation_dependency_slug >/dev/null 2>&1; then
            dependency_slug="$(homeboy_get_validation_dependency_slug "$dependency_path" || basename "$dependency_path")"
        else
            dependency_slug="$(basename "$dependency_path")"
        fi
        case "$dependency_slug" in
            ''|*[!A-Za-z0-9._-]*) continue ;;
        esac
        if [ -n "$artifacts_dir" ]; then
            prepared_path="$(homeboy_hydrate_validation_dependency_for_smoke "$dependency_path" "$dependency_slug" "$artifacts_dir")" || return 1
            case "$prepared_path" in
                "$dependency_path"|"$dependency_path"/*) ;;
                *)
                    unhydrated_paths+=("$dependency_path")
                    prepared_paths+=("$prepared_path")
                    ;;
            esac
        fi
        STANDALONE_DEPENDENCY_ROOTS_JSON="$(jq -nc --argjson roots "$STANDALONE_DEPENDENCY_ROOTS_JSON" --arg slug "$dependency_slug" --arg root "$dependency_path" '$roots + {($slug): $root}')"
        legacy_name="$(printf '%s' "$dependency_slug" | tr '[:lower:]' '[:upper:]' | tr -c 'A-Z0-9_' '_')_PATH"
        case "$legacy_name" in
            PATH_*|_PATH|PATH) continue ;;
        esac
        STANDALONE_DEPENDENCY_ENV_NAMES+=("$legacy_name")
        STANDALONE_DEPENDENCY_ENV_VALUES+=("$dependency_path")
    done <<< "$HOMEBOY_WORDPRESS_DEPENDENCY_PATHS"

    # Lend only after every dependency is prepared: preparation copies and
    # fingerprints the whole repository, which siblings share.
    for dependency_index in "${!unhydrated_paths[@]}"; do
        if ! homeboy_wordpress_lend_standalone_vendor "${unhydrated_paths[$dependency_index]}" "${prepared_paths[$dependency_index]}"; then
            echo "Error: WordPress validation dependency hydration failed: could not place vendor in '${unhydrated_paths[$dependency_index]}'." >&2
            return 1
        fi
    done
    homeboy_runner_harness_cleanup_path directory "$artifacts_dir"
}

# Standalone smokes run with host PHP and no booted WordPress, but some load
# core source files directly (for example wp-includes/html-api). Resolve the
# core tree once per run through WP Codebox, matching the version query the
# WP Codebox runners use. By default resolution failure only warns: smokes that
# need core fail with their own message, and smokes that do not are unaffected.
# A component whose standalone smokes cannot run without core declares
# `standalone_php_requires_wordpress_core: true`; then an unresolved source fails
# the step up front, naming the reason, instead of running every smoke without
# the core tree it needs.
homeboy_wordpress_standalone_core_root() {
    [ -z "${STANDALONE_WORDPRESS_CORE_ROOT_RESOLVED+x}" ] || return 0
    STANDALONE_WORDPRESS_CORE_ROOT_RESOLVED=1
    STANDALONE_WORDPRESS_CORE_ROOT=""
    STANDALONE_WORDPRESS_CORE_VERSION=""
    STANDALONE_WORDPRESS_CORE_ERROR=""

    if homeboy_wp_codebox_wordpress_source "${HOMEBOY_SETTINGS_JSON:-}"; then
        STANDALONE_WORDPRESS_CORE_ROOT="$HOMEBOY_WP_CODEBOX_WORDPRESS_SOURCE_ROOT"
        STANDALONE_WORDPRESS_CORE_VERSION="${HOMEBOY_WP_CODEBOX_WORDPRESS_SOURCE_VERSION:-unknown}"
    else
        STANDALONE_WORDPRESS_CORE_ERROR="${HOMEBOY_WP_CODEBOX_WORDPRESS_SOURCE_ERROR:-unknown error}"
        if [ "$(homeboy_setting_bool standalone_php_requires_wordpress_core false)" != "true" ]; then
            echo "WARNING: WordPress core source unavailable for standalone smokes: ${STANDALONE_WORDPRESS_CORE_ERROR}" >&2
        fi
    fi
}

homeboy_wordpress_require_standalone_core_root() {
    [ -z "$STANDALONE_WORDPRESS_CORE_ROOT" ] || return 0
    [ "$(homeboy_setting_bool standalone_php_requires_wordpress_core false)" = "true" ] || return 0
    echo "ERROR: WordPress core source could not be resolved, and standalone_php_requires_wordpress_core is set: ${STANDALONE_WORDPRESS_CORE_ERROR}" >&2
    echo "  Standalone PHP smokes were not run: they need HOMEBOY_WORDPRESS_CORE_ROOT from 'wp-codebox wordpress-source --json'." >&2
    return 1
}

homeboy_wordpress_standalone_wp_cli_override() {
    local php_bin="$1" shim_root_var="$2" wp_cli="$3"
    local wp_php first_line

    wp_php="$(type -P -- "$php_bin")" || return 1
    # Smokes can change directories before invoking wp.
    [[ "$wp_php" = /* ]] || wp_php="${PWD}/${wp_php}"
    [[ "$wp_cli" = /* ]] || wp_cli="${PWD}/${wp_cli}"

    local wp_temp_root
    homeboy_runner_harness_temp_dir wp_temp_root || return 1
    printf -v "$shim_root_var" '%s' "$wp_temp_root"
    # Keep the harness ownership marker off PATH.
    local shim_dir="${wp_temp_root}/bin"
    mkdir "$shim_dir" || return 1
    IFS= read -r -n 128 first_line < "$wp_cli" || true
    {
        printf '%s\n' '#!/usr/bin/env bash'
        case "$first_line" in
            '<?php'*|'#!'*php*)
                # PHP/PHAR overrides need the interpreter explicitly.
                printf 'exec %q %q "$@"\n' "$wp_php" "$wp_cli"
                ;;
            *)
                # WP-CLI's shell launcher honors WP_CLI_PHP.
                printf 'export WP_CLI_PHP=%q\nexec %q "$@"\n' "$wp_php" "$wp_cli"
                ;;
        esac
    } > "${shim_dir}/wp" || return 1
    chmod +x "${shim_dir}/wp"
}

# Print the first line that names why a smoke failed, bounded and valid UTF-8.
# The streams are captured separately, so there is no reliable order between
# them: stderr goes first because PHP logs fatals there.
homeboy_wordpress_standalone_php_failure_cause() {
    python3 - "$@" <<'PY'
import re
import sys

for path in sys.argv[1:]:
    with open(path, encoding="utf-8", errors="replace") as stream:
        for line in stream:
            if re.match(r"\s*(?:(?:PHP )?Fatal error\b|FAIL:)", line):
                sys.stdout.buffer.write(line.replace("\0", "").strip()[:500].encode("utf-8"))
                sys.exit(0)
PY
}

# Print whole lines from the end of a capture. The record redacts and then
# bounds its excerpts, so leave it more than it keeps and never a partial line.
homeboy_wordpress_standalone_php_output_tail() {
    local file="$1" limit=65536

    if [ "$(wc -c < "$file")" -gt "$limit" ]; then
        tail -c "$limit" "$file" | sed 1d
    else
        cat "$file"
    fi | tr -d '\0'
}

homeboy_wordpress_record_standalone_php_failure() {
    local rel_path="$1"
    local exit_code="$2"
    local cause="$3"
    local stdout_file="$4"
    local stderr_file="$5"
    local failure_json stdout_tail stderr_tail

    homeboy_test_failures_enabled || return 0
    stdout_tail="$(homeboy_wordpress_standalone_php_output_tail "$stdout_file")" || return 1
    stderr_tail="$(homeboy_wordpress_standalone_php_output_tail "$stderr_file")" || return 1
    # parse-test-failures.php rebuilds this message and fingerprint from the log.
    failure_json="$(homeboy_test_failure_record_json standalone-php "$rel_path" "" "$rel_path" "" "standalone PHP smoke exited ${exit_code}${cause:+: ${cause}}" test_failure "$stdout_tail" "$stderr_tail")" || return 1
    homeboy_test_failure_emit_record_json "$failure_json"
}

# Job control gives each attempt its own process group, including any PHP
# children (such as WP-CLI). The parent can interrupt a wait and reap the
# attempts before the harness removes their captures and returns lent vendors.
homeboy_wordpress_interrupt_standalone_php_smokes() {
    local status="$1" pid pids
    trap '' HUP INT TERM
    pids="$(jobs -p)"
    for pid in $pids; do
        kill -KILL -- "-$pid" 2>/dev/null || true
    done
    for pid in $pids; do
        wait "$pid" 2>/dev/null || true
    done
    exit "$status"
}

homeboy_wordpress_capture_standalone_php_smoke() {
    local rel_path="$1" stdout_file="$2" stderr_file="$3"
    local command=(env ${core_env[@]+"${core_env[@]}"} "${smoke_env[@]}" "$php_bin" "${PLUGIN_PATH}/${rel_path}")
    if [ "$4" = buffered ]; then
        exec "${command[@]}" </dev/null > "$stdout_file" 2> "$stderr_file"
    fi
    # One-at-a-time runs keep their live output, as before.
    {
        "${command[@]}" </dev/null 2>&1 1>&3 3>&- | tee "$stderr_file" >&2 3>&-
        exit "${PIPESTATUS[0]}"
    } 3>&1 | tee "$stdout_file"
    return "${PIPESTATUS[0]}"
}

homeboy_wordpress_run_standalone_php_smoke_files() {
    local smoke_files_raw="$1"
    local php_bin="${HOMEBOY_PHP_BIN:-php}"
    local smoke_file rel_path exit_code cause
    local capture_dir="" smoke_stdout smoke_stderr
    local passed=0
    local failed=0
    local last_failure_exit=0

    echo "Running standalone PHP smoke tests..."
    echo "  Component: ${HOMEBOY_COMPONENT_ID:-$(basename "$PLUGIN_PATH")} (${PLUGIN_PATH})"
    echo "  Backend: standalone-php"

    homeboy_wordpress_standalone_dependency_environment || return $?
    local smoke_env=()
    local dependency_index
    for dependency_index in "${!STANDALONE_DEPENDENCY_ENV_NAMES[@]}"; do
        smoke_env+=("${STANDALONE_DEPENDENCY_ENV_NAMES[$dependency_index]}=${STANDALONE_DEPENDENCY_ENV_VALUES[$dependency_index]}")
        echo "  Dependency: ${STANDALONE_DEPENDENCY_ENV_NAMES[$dependency_index]}=${STANDALONE_DEPENDENCY_ENV_VALUES[$dependency_index]}"
    done
    smoke_env+=("HOMEBOY_WORDPRESS_DEPENDENCY_ROOTS_JSON=${STANDALONE_DEPENDENCY_ROOTS_JSON}")

    # The runner owns HOMEBOY_WORDPRESS_CORE_ROOT: set it from the resolved
    # tree, otherwise keep an inherited value out of the smoke environment.
    homeboy_wordpress_standalone_core_root
    if ! homeboy_wordpress_require_standalone_core_root; then
        local unrun_count
        unrun_count="$(printf '%s\n' "$smoke_files_raw" | grep -c . || true)"
        echo "PHP_SMOKE_SUMMARY:passed=0 failed=${unrun_count}"
        WORDPRESS_STANDALONE_PHP_SMOKE_PASSED=0
        WORDPRESS_STANDALONE_PHP_SMOKE_FAILED="$unrun_count"
        return 1
    fi
    local core_env=(-u HOMEBOY_WORDPRESS_CORE_ROOT)
    if [ -n "$STANDALONE_WORDPRESS_CORE_ROOT" ]; then
        core_env=()
        smoke_env+=("HOMEBOY_WORDPRESS_CORE_ROOT=${STANDALONE_WORDPRESS_CORE_ROOT}")
        echo "  WordPress core: ${STANDALONE_WORDPRESS_CORE_ROOT} (${STANDALONE_WORDPRESS_CORE_VERSION})"
    fi
    local shim_root="" wp_override="${HOMEBOY_WP_CLI_BIN:-}"
    local bundled_bin="${EXTENSION_PATH}/vendor/bin" wp_php
    [[ "$bundled_bin" = /* ]] || bundled_bin="${PWD}/${bundled_bin}"
    if [ -n "$wp_override" ] && { [ ! -f "$wp_override" ] || [ ! -r "$wp_override" ]; }; then
        echo "WARNING: WP-CLI override missing or unreadable: ${wp_override}. Trying the bundled WP-CLI instead." >&2
        wp_override=""
    fi
    if [ -n "$wp_override" ]; then
        if ! homeboy_wordpress_standalone_wp_cli_override "$php_bin" shim_root "$wp_override"; then
            echo "ERROR: could not set up the WP-CLI override for standalone smokes." >&2
            homeboy_runner_harness_cleanup_path directory "$shim_root"
            return 1
        fi
        smoke_env+=("PATH=${shim_root}/bin${PATH:+:${PATH}}")
    elif [ -f "${bundled_bin}/wp" ] && [ -x "${bundled_bin}/wp" ]; then
        smoke_env+=("PATH=${bundled_bin}${PATH:+:${PATH}}")
        if wp_php="$(type -P -- "$php_bin")"; then
            [[ "$wp_php" = /* ]] || wp_php="${PWD}/${wp_php}"
            smoke_env+=("WP_CLI_PHP=${wp_php}")
        fi
    else
        echo "WARNING: Bundled WP-CLI missing or not executable: ${bundled_bin}/wp. Using host PATH for standalone smokes." >&2
    fi
    # Probe in the same environment that PHP and its subprocesses inherit.
    # shellcheck disable=SC2016
    env ${core_env[@]+"${core_env[@]}"} "${smoke_env[@]}" sh -c '
        if wp_path=$(command -v wp); then
            wp_version=$(wp --version 2>/dev/null) || wp_version="version unavailable"
        else
            wp_path="not found"
            wp_version="version unavailable"
        fi
        printf "  WP-CLI: %s (%s)\n" "$wp_path" "${wp_version:-version unavailable}"
    ' || true

    local -a files=() pids=() statuses=()
    local file_count=0
    while IFS= read -r smoke_file; do
        [ -n "$smoke_file" ] || continue
        if ! rel_path="$(homeboy_wordpress_rel_test_file "$smoke_file")"; then
            echo "ERROR: requested standalone PHP smoke file not found or outside the component: ${smoke_file}" >&2
            homeboy_runner_harness_cleanup_path directory "$shim_root"
            return 2
        fi
        files[$file_count]="$rel_path"
        file_count=$((file_count + 1))
    done <<< "$smoke_files_raw"

    local slots=1
    if [ "$file_count" -gt 1 ]; then
        slots="$("${HOMEBOY_NODE_BIN:-node}" --input-type=module -e '
            import { pathToFileURL } from "node:url";
            const { jobCpuAllowance } = await import(pathToFileURL(process.argv[1]));
            console.log(Math.min(4, await jobCpuAllowance()));
        ' "${SCRIPT_DIR}/phpunit-parallel-parts.mjs")" || return 1
    fi
    if ! homeboy_runner_harness_temp_dir capture_dir; then
        echo "ERROR: could not create the standalone smoke output captures." >&2
        homeboy_runner_harness_cleanup_path directory "$shim_root"
        return 1
    fi

    trap 'homeboy_wordpress_interrupt_standalone_php_smokes 129' HUP
    trap 'homeboy_wordpress_interrupt_standalone_php_smokes 130' INT
    trap 'homeboy_wordpress_interrupt_standalone_php_smokes 143' TERM
    set -m
    local i index next=0 active=0 mode=buffered
    if [ "$slots" -eq 1 ]; then mode=live; fi
    for (( i=0; i<file_count; i++ )); do
        if [ "$mode" = buffered ]; then
            # Poll only the active jobs (Bash 3.2 has no wait -n). Refill free
            # slots before checking the next result in output order.
            while :; do
                for index in "${!pids[@]}"; do
                    if kill -0 "${pids[$index]}" 2>/dev/null; then continue; fi
                    statuses[index]=0
                    wait "${pids[$index]}" 2>/dev/null || statuses[index]=$?
                    unset 'pids[index]'
                    active=$((active - 1))
                done
                while [ "$active" -lt "$slots" ] && [ "$next" -lt "$file_count" ]; do
                    (set +m; homeboy_wordpress_capture_standalone_php_smoke "${files[$next]}" "$capture_dir/$next.out" "$capture_dir/$next.err" buffered) &
                    pids[next]=$!
                    next=$((next + 1))
                    active=$((active + 1))
                done
                # Success can print now; a failure must wait for the pool
                # to drain before its isolated confirmation can print.
                if [ "${statuses[$i]:-}" = 0 ] || [ "$active" -eq 0 ]; then break; fi
                sleep 0.01
            done
        fi

        rel_path="${files[$i]}"
        smoke_stdout="$capture_dir/$i.out"
        smoke_stderr="$capture_dir/$i.err"
        echo "PHP_SMOKE_BEGIN:${rel_path}"
        exit_code=0
        if [ "$mode" = buffered ]; then exit_code="${statuses[$i]}"; fi
        if [ "$mode" = live ] || [ "$exit_code" -ne 0 ]; then
            (set +m; homeboy_wordpress_capture_standalone_php_smoke "$rel_path" "$smoke_stdout" "$smoke_stderr" "$mode") &
            exit_code=0
            wait "$!" 2>/dev/null || exit_code=$?
            if [ "$mode" = buffered ] && [ "$exit_code" -eq 0 ]; then
                echo "PHP_SMOKE_PARALLEL_ONLY_FAILURE:${rel_path}"
            fi
        fi
        if [ "$mode" = buffered ]; then cat "$smoke_stdout"; fi
        # Neither stream may run into the next file or its markers.
        if [ -n "$(tail -c 1 "$smoke_stdout" | tr -d '\0')" ]; then echo; fi
        if [ "$mode" = buffered ]; then cat "$smoke_stderr" >&2; fi
        if [ -n "$(tail -c 1 "$smoke_stderr" | tr -d '\0')" ]; then echo >&2; fi
        if [ "$exit_code" -eq 0 ]; then
            echo "PHP_SMOKE_OK:${rel_path}"
            passed=$((passed + 1))
        else
            cause="$(homeboy_wordpress_standalone_php_failure_cause "$smoke_stderr" "$smoke_stdout")" || cause=""
            [ -z "$cause" ] || echo "PHP_SMOKE_CAUSE:${rel_path}:${cause}"
            echo "PHP_SMOKE_FAIL:${rel_path}:exit=${exit_code}"
            # Record the final verdict under the inventory member ID. If
            # writing the record fails, the test's status still stands.
            homeboy_wordpress_record_standalone_php_failure "$rel_path" "$exit_code" "$cause" "$smoke_stdout" "$smoke_stderr" || true
            failed=$((failed + 1))
            last_failure_exit="$exit_code"
        fi
    done
    set +m
    trap - HUP INT TERM
    # The router can exec a PHPUnit backend, bypassing the EXIT trap.
    homeboy_runner_harness_cleanup_path directory "$shim_root"
    homeboy_runner_harness_cleanup_path directory "$capture_dir"
    homeboy_wordpress_return_standalone_vendors

    echo "PHP_SMOKE_SUMMARY:passed=${passed} failed=${failed}"
    if [ "$failed" -gt 0 ] && [ -n "$STANDALONE_WORDPRESS_CORE_ERROR" ]; then
        # A smoke that loads core files fails without the tree; keep the
        # resolution failure next to the smoke failures, not only up top.
        echo "NOTE: WordPress core source was unavailable for these smokes (HOMEBOY_WORDPRESS_CORE_ROOT unset): ${STANDALONE_WORDPRESS_CORE_ERROR}" >&2
    fi
    WORDPRESS_STANDALONE_PHP_SMOKE_PASSED="$passed"
    WORDPRESS_STANDALONE_PHP_SMOKE_FAILED="$failed"
    # Exit 2 means setup failed; a smoke that chose it still failed as a test.
    [ "$last_failure_exit" -ne 2 ] || last_failure_exit=1
    [ "$failed" -eq 0 ] || return "$last_failure_exit"
}

show_usage() {
    cat <<'EOF'
Usage: homeboy review test <component-id> [-- --file <path>]
       homeboy review test <component-id> [-- --host-smoke-file <tests/...-smoke.php>]

Options passed after `--` are handled by the WordPress extension runner:
  --file <path>             Run one test file, routed by file type.
  --host-smoke-file <path>  Run one real-WordPress host smoke through the same
                            WordPress runtime harness used by CI.
                            The file must match tests/**/*-smoke.php.
  --help                    Show this help.

Runtime backend:
  HOMEBOY_WORDPRESS_TEST_RUNTIME_BACKEND selects the real-WordPress runtime
  backend for PHPUnit and core-dev tests. Supported: wp-codebox (default).

Real-WordPress host smokes preserve the HOST_SMOKE_BEGIN,
HOST_SMOKE_PROGRESS, HOST_SMOKE_OK, HOST_SMOKE_FAIL, and
HOST_SMOKE_SUMMARY markers for machine parsing.
EOF
}

homeboy_wordpress_runtime_runner() {
    case "$WORDPRESS_TEST_RUNTIME_BACKEND" in
        wp-codebox)
            printf '%s\n' "$WP_CODEBOX_RUNNER"
            ;;
        *)
            echo "ERROR: unsupported WordPress test runtime backend: ${WORDPRESS_TEST_RUNTIME_BACKEND}" >&2
            echo "  Supported backends: wp-codebox" >&2
            return 2
            ;;
    esac
}

homeboy_wordpress_core_runtime_runner() {
    case "$WORDPRESS_TEST_RUNTIME_BACKEND" in
        wp-codebox)
            printf '%s\n' "$CORE_WP_CODEBOX_RUNNER"
            ;;
        *)
            echo "ERROR: unsupported WordPress core-dev test runtime backend: ${WORDPRESS_TEST_RUNTIME_BACKEND}" >&2
            echo "  Supported backends: wp-codebox" >&2
            return 2
            ;;
    esac
}

TARGET_FILE=""
TARGET_HOST_SMOKE_FILE=""
PASSTHROUGH_ARGS=()
while [ "$#" -gt 0 ]; do
    case "$1" in
        --help|-h)
            show_usage
            exit 0
            ;;
        --file)
            shift
            if [ "$#" -eq 0 ] || [ -z "${1:-}" ]; then
                echo "ERROR: --file requires a path" >&2
                exit 2
            fi
            TARGET_FILE="$1"
            ;;
        --file=*)
            TARGET_FILE="${1#--file=}"
            ;;
        --host-smoke-file)
            shift
            if [ "$#" -eq 0 ] || [ -z "${1:-}" ]; then
                echo "ERROR: --host-smoke-file requires a path" >&2
                exit 2
            fi
            TARGET_HOST_SMOKE_FILE="$1"
            ;;
        --host-smoke-file=*)
            TARGET_HOST_SMOKE_FILE="${1#--host-smoke-file=}"
            ;;
        *)
            PASSTHROUGH_ARGS+=("$1")
            ;;
    esac
    shift
done

if [ -n "$TARGET_FILE" ] && [ -n "$TARGET_HOST_SMOKE_FILE" ]; then
    echo "ERROR: use either --file or --host-smoke-file, not both" >&2
    exit 2
fi

COMPONENT_SHAPE="${HOMEBOY_COMPONENT_SHAPE:-}"
if [ -z "$COMPONENT_SHAPE" ]; then
    DETECT_COMPONENT_HELPER="${HOMEBOY_RUNTIME_DETECT_COMPONENT:-${SCRIPT_DIR}/../lib/detect-component.sh}"
    # shellcheck source=../lib/detect-component.sh
    source "${DETECT_COMPONENT_HELPER}"
    if homeboy_detect_component "${COMPONENT_PATH:-$(pwd)}"; then
        COMPONENT_SHAPE="$HOMEBOY_COMPONENT_TYPE"
    fi
fi

if [ "$COMPONENT_SHAPE" = "core-dev" ]; then
    if [ -n "${HOMEBOY_TEST_SHARD_MANIFEST:-}" ]; then
        echo "ERROR: WordPress core-dev shard replay is unsupported; refusing to ignore HOMEBOY_TEST_SHARD_MANIFEST." >&2
        exit 2
    fi
    CORE_WORDPRESS_RUNTIME_RUNNER="$(homeboy_wordpress_core_runtime_runner)" || exit $?
    if [ -n "$TARGET_FILE" ]; then
        HOMEBOY_WORDPRESS_CORE_PHPUNIT_TEST_FILE="$TARGET_FILE" exec bash "$CORE_WORDPRESS_RUNTIME_RUNNER" "${PASSTHROUGH_ARGS[@]}"
    fi
    exec bash "$CORE_WORDPRESS_RUNTIME_RUNNER" "${PASSTHROUGH_ARGS[@]}"
fi

homeboy_wordpress_rel_test_file() {
    local raw_path="$1"
    local abs_path

    if [ -z "$raw_path" ]; then
        return 1
    fi

    if [ "${raw_path#/}" != "$raw_path" ]; then
        abs_path="$raw_path"
    else
        abs_path="${PLUGIN_PATH}/${raw_path}"
    fi

    if [ ! -f "$abs_path" ] && [[ "$raw_path" == wordpress/* ]]; then
        abs_path="${PLUGIN_PATH}/${raw_path#wordpress/}"
    fi

    if [ ! -f "$abs_path" ] && [ "${raw_path#/}" != "$raw_path" ]; then
        abs_path=$(homeboy_wordpress_resolve_wp_codebox_sandbox_path "$raw_path" || true)
    fi

    if [ ! -f "$abs_path" ]; then
        return 1
    fi

    case "$abs_path" in
        "${PLUGIN_PATH}"/*)
            printf '%s\n' "${abs_path#"${PLUGIN_PATH}/"}"
            ;;
        *)
            return 1
            ;;
    esac
}

homeboy_wordpress_configured_phpunit_test_root() {
    local settings_json="${HOMEBOY_SETTINGS_JSON:-}"
    local test_root
    [ -n "$settings_json" ] || settings_json="{}"

    test_root=$(printf '%s' "$settings_json" | jq -r '.wp_codebox_phpunit_test_root // empty' 2>/dev/null || true)
    [ -n "$test_root" ] || return 1

    homeboy_wordpress_resolve_wp_codebox_sandbox_path "$test_root"
}

homeboy_wordpress_is_configured_phpunit_file() {
    local target_rel="$1"
    local test_root
    local target_abs="${PLUGIN_PATH}/${target_rel}"

    test_root=$(homeboy_wordpress_configured_phpunit_test_root || true)
    [ -n "$test_root" ] || return 1

    case "$target_abs" in
        "${test_root%/}"/*.php|"${test_root%/}"/*/*.php|"${test_root%/}"/*/*/*.php|"${test_root%/}"/*/*/*/*.php)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

homeboy_wordpress_handle_no_phpunit_tests() {
    local policy
    policy="$(homeboy_setting phpunit_no_tests '.phpunit_no_tests' 'skipped')"

    case "$policy" in
        skip|skipped)
            echo "Skipping PHPUnit: no canonical test files were discovered."
            # Core treats a zero-count run as failed unless the extension
            # writes positive, nonce-bound no-tests evidence. Only this branch
            # (skipped policy, zero selected tests) may write it.
            if [ -n "${HOMEBOY_NO_TESTS_APPLICABLE_FILE:-}" ]; then
                jq -n \
                    --arg extension_id "${HOMEBOY_NO_TESTS_APPLICABLE_EXTENSION_ID:-}" \
                    --arg nonce "${HOMEBOY_NO_TESTS_APPLICABLE_NONCE:-}" \
                    '{schema: "homeboy/no-tests-applicable/v1", extension_id: $extension_id, step: "test", nonce: $nonce, reason: "no PHPUnit suite, standalone PHP, or smoke tests declared"}' \
                    > "$HOMEBOY_NO_TESTS_APPLICABLE_FILE" || return 1
            fi
            return 0
            ;;
        fail)
            echo "ERROR: no canonical PHPUnit test files were discovered." >&2
            return 1
            ;;
        *)
            echo "ERROR: unsupported phpunit_no_tests policy: ${policy}" >&2
            return 2
            ;;
    esac
}

homeboy_wordpress_run_js_smoke_files() {
    local smoke_files_raw="$1"
    local node_bin="${HOMEBOY_NODE_BIN:-node}"
    local smoke_files=()
    local smoke_file
    local smoke_abs
    local rel_path
    local passed=0

    while IFS= read -r smoke_file; do
        [ -n "$smoke_file" ] || continue
        if ! smoke_abs="$(homeboy_wordpress_rel_test_file "$smoke_file")"; then
            echo "ERROR: requested JS smoke file not found or outside the component: ${smoke_file}" >&2
            exit 2
        fi
        smoke_files+=("${PLUGIN_PATH}/${smoke_abs}")
    done <<< "$smoke_files_raw"

    if [ "${#smoke_files[@]}" -eq 0 ]; then
        echo "ERROR: no JS smoke files were selected" >&2
        exit 2
    fi

    echo "Running host JS smoke tests..."
    echo "  Component: ${HOMEBOY_COMPONENT_ID:-$(basename "$PLUGIN_PATH")} (${PLUGIN_PATH})"
    echo "  Backend: host-js-smoke"
    echo "  Files: ${#smoke_files[@]}"
    echo ""

    for smoke_file in "${smoke_files[@]}"; do
        rel_path="${smoke_file#"${PLUGIN_PATH}/"}"
        echo "JS_SMOKE_BEGIN:${rel_path}"
        if "$node_bin" "$smoke_file"; then
            echo "JS_SMOKE_OK:${rel_path}"
            passed=$((passed + 1))
        else
            exit_code=$?
            echo "JS_SMOKE_FAIL:${rel_path}:exit=${exit_code}"
            echo ""
            echo "JS smoke test failed: ${rel_path}"
            exit "$exit_code"
        fi
    done

    echo ""
    echo "JS_SMOKE_SUMMARY:passed=${passed} failed=0"
    echo "Host JS smoke test run complete."
}

homeboy_wordpress_is_js_smoke_file() {
    case "$1" in
        tests/*-smoke.js|tests/*/*-smoke.js|tests/*/*/*-smoke.js|tests/*/*/*/*-smoke.js|wordpress/tests/*-smoke.js|wordpress/tests/*/*-smoke.js|wordpress/tests/*/*/*-smoke.js|wordpress/tests/*/*/*/*-smoke.js)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

homeboy_wordpress_is_node_test_file() {
    case "$1" in
        *.test.js|*.test.cjs|*.test.mjs|*.test.jsx|*.test.ts|*.test.tsx)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

# A `*.test.js` suffix says nothing about which framework owns the file. A
# WordPress package that declares `wp-scripts test-unit-js` runs Jest, whose
# `describe`/`it`/`expect` globals, transforms, setup files, and test
# environment come from the package configuration. Narrowing a run to changed
# files must narrow the declared runner, never replace it.
#
# Resolution order, most explicit first:
#   1. HOMEBOY_WORDPRESS_JS_TEST_SCRIPT
#   2. settings wordpress_js_test_script / js_test_script
#   3. the first declared package script from
#      HOMEBOY_WORDPRESS_JS_TEST_SCRIPT_CANDIDATES
#
homeboy_wordpress_js_package_owner() {
    local rel_path="$1"
    local current="${PLUGIN_PATH}/$(dirname "$rel_path")"
    local component_root="${PLUGIN_PATH%/}"

    while :; do
        if [ -f "${current}/package.json" ]; then
            printf '%s\n' "$current"
            return 0
        fi
        [ "$current" != "$component_root" ] || break
        current="$(dirname "$current")"
    done
    printf '%s\n' "$component_root"
}

# Sets JS_TEST_SCRIPT and JS_TEST_SCRIPT_SOURCE for the package in
# HOMEBOY_PROJECT_ROOT. Returns 0 when a runner is declared, 1 when none is
# declared, and 2 when an explicitly declared script or package contract is
# missing.
homeboy_wordpress_resolve_js_test_script() {
    local package_root="$1"
    local configured candidate package_rel

    JS_TEST_SCRIPT=""
    JS_TEST_SCRIPT_SOURCE=""

    configured="${HOMEBOY_WORDPRESS_JS_TEST_SCRIPT:-}"
    if [ -z "$configured" ]; then
        configured="$(homeboy_setting wordpress_js_test_script '.wordpress_js_test_script // .js_test_script // empty')"
    fi

    if [ ! -f "${package_root}/package.json" ] || ! type homeboy_project_init >/dev/null 2>&1; then
        if [ -n "$configured" ]; then
            echo "ERROR: declared JavaScript test script '${configured}' requires an owning package manifest at ${package_root}/package.json" >&2
            return 2
        fi
        return 1
    fi

    if ! homeboy_project_init --ecosystem nodejs --path "$package_root" >/dev/null 2>&1; then
        if [ -n "$configured" ]; then
            echo "ERROR: could not resolve the Node.js project contract for owning package ${package_root}" >&2
            return 2
        fi
        return 1
    fi

    if [ -n "$configured" ]; then
        if ! homeboy_project_has_script "$configured"; then
            echo "ERROR: declared JavaScript test script '${configured}' is not defined in owning package ${package_root}/package.json" >&2
            return 2
        fi
        JS_TEST_SCRIPT="$configured"
        package_rel="${package_root#"${PLUGIN_PATH%/}/"}"
        [ "$package_rel" != "$package_root" ] || package_rel=""
        JS_TEST_SCRIPT_SOURCE="${package_rel:+${package_rel}/}package.json scripts.${configured}"
        return 0
    fi

    for candidate in ${HOMEBOY_WORDPRESS_JS_TEST_SCRIPT_CANDIDATES:-test:unit test:unit:js test:js test}; do
        if homeboy_project_has_script "$candidate"; then
            JS_TEST_SCRIPT="$candidate"
            package_rel="${package_root#"${PLUGIN_PATH%/}/"}"
            [ "$package_rel" != "$package_root" ] || package_rel=""
            JS_TEST_SCRIPT_SOURCE="${package_rel:+${package_rel}/}package.json scripts.${candidate}"
            return 0
        fi
    done

    return 1
}

# True when the file itself imports Node's built-in test runner, which is the
# only extension-independent evidence that `node --test` is the right backend.
homeboy_wordpress_is_native_node_test_file() {
    local rel_path="$1"
    local test_path="$rel_path"
    if [ "${rel_path#/}" = "$rel_path" ]; then
        test_path="${PLUGIN_PATH}/${rel_path}"
    fi
    grep -qE "(require\(|from[[:space:]]+|import[[:space:]]*\()[[:space:]]*['\"]node:test['\"]" "$test_path" 2>/dev/null
}

homeboy_wordpress_run_declared_js_test_files() {
    local package_root="$1"
    local test_files_raw="$2"
    local test_file rel_path run_command exit_code
    local selected=()

    while IFS= read -r test_file; do
        [ -n "$test_file" ] || continue
        selected+=("$test_file")
    done <<< "$test_files_raw"

    if [ "${#selected[@]}" -eq 0 ]; then
        echo "ERROR: no JavaScript test files were selected" >&2
        return 2
    fi

    if ! run_command="$(homeboy_project_run_script_command "$JS_TEST_SCRIPT")"; then
        echo "ERROR: could not resolve the package runner command for script '${JS_TEST_SCRIPT}' in owning package ${package_root}" >&2
        return 2
    fi

    if ! homeboy_project_ensure_dependencies; then
        echo "ERROR: could not hydrate dependencies for owning package ${package_root}; install its lockfile dependencies before running '${JS_TEST_SCRIPT}'" >&2
        return 2
    fi

    # Hand `wp-scripts` off to the extension's pinned copy when the owning
    # package has none of its own. No-op when a local
    # node_modules/.bin/wp-scripts already exists (#2870).
    homeboy_wordpress_apply_extension_wp_scripts_toolchain "$package_root" "$EXTENSION_PATH"

    echo "Running declared JavaScript tests..."
    echo "  Component: ${HOMEBOY_COMPONENT_ID:-$(basename "$PLUGIN_PATH")} (${PLUGIN_PATH})"
    echo "  Package: ${package_root}"
    echo "  Backend: package-script"
    echo "  Contract: ${JS_TEST_SCRIPT_SOURCE}"
    echo "  Command: ${run_command} -- ${selected[*]}"
    for rel_path in "${selected[@]}"; do
        echo "JS_TEST_BEGIN:${rel_path}"
    done

    # Declared runners report their terminal counts in human output, and Jest
    # and wp-scripts write that summary to stderr. Tee both streams so the run
    # stays visible in logs while a copy remains parseable for structured
    # counts. Without those counts the phase reports zero executed tests and a
    # passing JavaScript-only scope is graded as a failure (#2778).
    local capture
    capture="$(mktemp "${TMPDIR:-/tmp}/homeboy-js-test.XXXXXX")"

    exit_code=0
    # Jest and wp-scripts write their summary to stderr, so both streams are
    # merged into one pipe. A `tee` into process substitution would race the
    # read below, so this pipes through `tee` and recovers the runner's real
    # status from PIPESTATUS instead of tee's.
    # shellcheck disable=SC2086
    (cd "$package_root" && $run_command -- "${selected[@]}") 2>&1 | tee -a "$capture"
    exit_code="${PIPESTATUS[0]}"

    if [ "$exit_code" -eq 0 ]; then
        echo "JS_TEST_SUMMARY:backend=package-script script=${JS_TEST_SCRIPT} files=${#selected[@]} status=ok"
    else
        echo "JS_TEST_SUMMARY:backend=package-script script=${JS_TEST_SCRIPT} files=${#selected[@]} status=failed exit=${exit_code}"
    fi

    homeboy_wordpress_write_declared_js_results "$capture" "$exit_code" "${#selected[@]}"
    rm -f "$capture"
    return "$exit_code"
}

# Normalize declared-script JavaScript results into structured counts.
#
# The generic parser resolves counts from adapters or a `passed=N failed=N`
# summary line. JS_TEST_SUMMARY carries neither, so a passing run parsed to
# zero counts and the phase failed with no failing test (#2778). Prefer exact
# counts from the runner's own summary; fall back to file-granularity only when
# the declared runner reports nothing parseable.
homeboy_wordpress_write_declared_js_results() {
    local capture="$1"
    local exit_code="$2"
    local file_count="$3"

    if ! type homeboy_write_test_results >/dev/null 2>&1 \
        && [ -n "${HOMEBOY_RUNTIME_WRITE_TEST_RESULTS:-}" ] \
        && [ -f "$HOMEBOY_RUNTIME_WRITE_TEST_RESULTS" ]; then
        # shellcheck source=/dev/null
        source "$HOMEBOY_RUNTIME_WRITE_TEST_RESULTS"
    fi
    type homeboy_write_test_results >/dev/null 2>&1 || return 0

    local adapters_helper="${HOMEBOY_RUNTIME_TEST_RESULT_ADAPTERS:-${SHARED_LIB_DIR}/test-result-adapters.sh}"
    if ! type homeboy_parse_test_results_with_adapters >/dev/null 2>&1 \
        && [ -f "$adapters_helper" ]; then
        # shellcheck source=/dev/null
        source "$adapters_helper"
    fi

    local marker="${HOMEBOY_TEST_RESULTS_FILE:-}"
    if type homeboy_parse_test_results_with_adapters >/dev/null 2>&1; then
        local stamp=""
        if [ -n "$marker" ] && [ -f "$marker" ]; then
            stamp="$(cat "$marker" 2>/dev/null || true)"
        fi
        homeboy_parse_test_results_with_adapters "$capture" jest node-test
        # The adapters only write when a runner summary parsed. A changed
        # results file means exact counts landed and no fallback is needed.
        if [ -n "$marker" ] && [ -f "$marker" ]; then
            local after=""
            after="$(cat "$marker" 2>/dev/null || true)"
            if [ "$after" != "$stamp" ]; then
                return 0
            fi
        fi
    fi

    # No parseable runner summary. Report file granularity so the phase is
    # graded on something real: a clean run is N passing files, and a failing
    # run must never be recorded as fully passing.
    if [ "$exit_code" -eq 0 ]; then
        homeboy_write_test_results "$file_count" "$file_count" 0 0 "declared-js-files"
    else
        homeboy_write_test_results "$file_count" 0 "$file_count" 0 "declared-js-files-failure"
    fi
}

# Route selected JavaScript test files to the framework that actually owns
# them: the repository's declared runner when one exists, Node's built-in
# runner when the files themselves declare it, and an actionable error when
# neither is knowable.
homeboy_wordpress_run_js_unit_test_files() {
    local test_files_raw="$1"
    local test_file rel_path package_root package_files resolve_status
    local component_root package_rel
    local ambiguous=()
    local owner_list=()
    local owner_key
    local status=0
    # Only JS package routing needs associative arrays; PHP runs on Bash 3.2.
    if (( BASH_VERSINFO[0] < 4 )); then
        homeboy_require_bash_version 4
    fi
    declare -A owner_files
    declare -A seen_owner

    component_root="${PLUGIN_PATH%/}"

    while IFS= read -r test_file; do
        [ -n "$test_file" ] || continue
        if ! rel_path="$(homeboy_wordpress_rel_test_file "$test_file")"; then
            echo "ERROR: requested JavaScript test file not found or outside the component: ${test_file}" >&2
            return 2
        fi
        package_root="$(homeboy_wordpress_js_package_owner "$rel_path")"
        package_rel="${package_root#"${component_root}/"}"
        if [ "$package_root" = "$component_root" ] || [ "$package_rel" = "$package_root" ]; then
            package_files="$rel_path"
        else
            package_files="${rel_path#"${package_rel}/"}"
        fi
        owner_files["$package_root"]+="${owner_files[$package_root]:+$'\n'}${package_files}"
        if [ -z "${seen_owner[$package_root]:-}" ]; then
            owner_list+=("$package_root")
            seen_owner["$package_root"]=1
        fi
    done <<< "$test_files_raw"

    for owner_key in "${owner_list[@]}"; do
        package_files="${owner_files[$owner_key]}"
        JS_TEST_SCRIPT=""
        JS_TEST_SCRIPT_SOURCE=""
        if homeboy_wordpress_resolve_js_test_script "$owner_key"; then
            homeboy_wordpress_run_declared_js_test_files "$owner_key" "$package_files" || status=$?
        else
            resolve_status=$?
            if [ "$resolve_status" -eq 2 ]; then
                status=2
                continue
            fi
            ambiguous=()
            while IFS= read -r rel_path; do
                [ -n "$rel_path" ] || continue
                if ! homeboy_wordpress_is_native_node_test_file "${owner_key}/${rel_path}"; then
                    ambiguous+=("$rel_path")
                fi
            done <<< "$package_files"
            if [ "${#ambiguous[@]}" -gt 0 ]; then
                echo "ERROR: cannot select a JavaScript test framework for: ${ambiguous[*]} (owning package ${owner_key})" >&2
                echo "  The files do not import Node's built-in 'node:test' runner and owning package ${owner_key}/package.json declares no JavaScript test script." >&2
                echo "  Add a package.json test script (for example \"test:unit\": \"wp-scripts test-unit-js\"), set the wordpress_js_test_script setting, or import 'node:test' in the tests." >&2
                status=2
                continue
            fi
            homeboy_wordpress_run_node_test_files "$owner_key" "$package_files" || status=$?
        fi
    done
    return "$status"
}

homeboy_wordpress_run_node_test_files() {
    local package_root="$1"
    local test_files_raw="$2"
    local node_bin="${HOMEBOY_NODE_BIN:-node}"
    local test_file test_abs rel_path exit_code
    local passed=0
    local failed=0
    local last_failure_exit=0

    echo "Running Node test files..."
    echo "  Component: ${HOMEBOY_COMPONENT_ID:-$(basename "$PLUGIN_PATH")} (${PLUGIN_PATH})"
    echo "  Package: ${package_root}"
    echo "  Backend: node-test"
    echo "  Contract: ${JS_TEST_SCRIPT_SOURCE:-native node:test import}"

    while IFS= read -r test_file; do
        [ -n "$test_file" ] || continue
        rel_path="$test_file"
        test_abs="${package_root}/${rel_path}"
        echo "NODE_TEST_BEGIN:${rel_path}"
        if (cd "$package_root" && "$node_bin" --test "$test_abs"); then
            echo "NODE_TEST_OK:${rel_path}"
            passed=$((passed + 1))
        else
            exit_code=$?
            echo "NODE_TEST_FAIL:${rel_path}:exit=${exit_code}"
            failed=$((failed + 1))
            last_failure_exit="$exit_code"
        fi
    done <<< "$test_files_raw"

    echo "NODE_TEST_SUMMARY:passed=${passed} failed=${failed}"
    # Exit 2 means setup failed; a smoke that chose it still failed as a test.
    [ "$last_failure_exit" -ne 2 ] || last_failure_exit=1
    [ "$failed" -eq 0 ] || return "$last_failure_exit"
}

homeboy_wordpress_run_shell_smoke_files() {
    local smoke_files_raw="$1"
    local smoke_files=()
    local smoke_file smoke_abs rel_path
    local passed=0

    while IFS= read -r smoke_file; do
        [ -n "$smoke_file" ] || continue
        if ! smoke_abs="$(homeboy_wordpress_rel_test_file "$smoke_file")"; then
            echo "ERROR: requested shell smoke file not found or outside the component: ${smoke_file}" >&2
            exit 2
        fi
        smoke_files+=("${PLUGIN_PATH}/${smoke_abs}")
    done <<< "$smoke_files_raw"

    if [ "${#smoke_files[@]}" -eq 0 ]; then
        echo "ERROR: no shell smoke files were selected" >&2
        exit 2
    fi

    echo "Running host shell smoke tests..."
    echo "  Component: ${HOMEBOY_COMPONENT_ID:-$(basename "$PLUGIN_PATH")} (${PLUGIN_PATH})"
    echo "  Backend: host-shell-smoke"
    echo "  Files: ${#smoke_files[@]}"
    echo ""

    for smoke_file in "${smoke_files[@]}"; do
        rel_path="${smoke_file#"${PLUGIN_PATH}/"}"
        echo "SHELL_SMOKE_BEGIN:${rel_path}"
        if bash "$smoke_file"; then
            echo "SHELL_SMOKE_OK:${rel_path}"
            passed=$((passed + 1))
        else
            exit_code=$?
            echo "SHELL_SMOKE_FAIL:${rel_path}:exit=${exit_code}"
            echo ""
            echo "Shell smoke test failed: ${rel_path}"
            exit "$exit_code"
        fi
    done

    echo ""
    echo "SHELL_SMOKE_SUMMARY:passed=${passed} failed=0"
    echo "Host shell smoke test run complete."
}

homeboy_wordpress_is_shell_smoke_file() {
    case "$1" in
        tests/*-smoke.sh|tests/*/*-smoke.sh|tests/*/*/*-smoke.sh|tests/*/*/*/*-smoke.sh|wordpress/tests/*-smoke.sh|wordpress/tests/*/*-smoke.sh|wordpress/tests/*/*/*-smoke.sh|wordpress/tests/*/*/*/*-smoke.sh)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

if [ -n "$TARGET_HOST_SMOKE_FILE" ]; then
    if ! target_rel="$(homeboy_wordpress_rel_test_file "$TARGET_HOST_SMOKE_FILE")"; then
        echo "ERROR: requested real-WordPress host smoke file not found: ${TARGET_HOST_SMOKE_FILE}" >&2
        exit 2
    fi

    case "$target_rel" in
        tests/*-smoke.php|tests/*/*-smoke.php|tests/*/*/*-smoke.php|tests/*/*/*/*-smoke.php)
            HOMEBOY_WORDPRESS_HOST_SMOKE_FILE="$target_rel" exec bash "$SMOKE_RUNNER" "${PASSTHROUGH_ARGS[@]}"
            ;;
        *)
            echo "ERROR: --host-smoke-file requires tests/**/*-smoke.php, got: ${target_rel}" >&2
            exit 2
            ;;
    esac
fi

if [ -z "$TARGET_FILE" ] && [ "${HOMEBOY_TEST_SCOPE_KIND:-}" = "exclusive_env" ]; then
    if [ -n "${HOMEBOY_TEST_SHARD_MANIFEST:-}" ]; then
        echo "ERROR: HOMEBOY_TEST_SHARD_MANIFEST is mutually exclusive with HOMEBOY_TEST_SCOPE_KIND=exclusive_env." >&2
        exit 2
    fi
    if [ "${HOMEBOY_TEST_SCOPE_ENV_NAME:-}" = "HOMEBOY_WORDPRESS_HOST_SMOKE_FILES" ] && [ -n "${HOMEBOY_TEST_SCOPE_ENV_VALUE:-}" ]; then
        standalone_php_smoke_files=""
        wordpress_smoke_files=""
        # Resolve once here; the classifier below runs in command substitutions.
        homeboy_wordpress_resolve_test_paths || exit $?
        while IFS= read -r scoped_smoke_file; do
            [ -n "$scoped_smoke_file" ] || continue
            if ! scoped_smoke_rel="$(homeboy_wordpress_rel_test_file "$scoped_smoke_file")"; then
                echo "ERROR: requested PHP smoke file not found or outside the component: ${scoped_smoke_file}" >&2
                exit 2
            fi
            scoped_environment="$(homeboy_wordpress_test_environment "$scoped_smoke_rel")" || exit $?
            if [ "$scoped_environment" = "standalone-php" ]; then
                standalone_php_smoke_files+="${standalone_php_smoke_files:+$'\n'}${scoped_smoke_rel}"
            else
                wordpress_smoke_files+="${wordpress_smoke_files:+$'\n'}${scoped_smoke_rel}"
            fi
        done <<< "$HOMEBOY_TEST_SCOPE_ENV_VALUE"

        scope_status=0
        if [ -n "$standalone_php_smoke_files" ]; then
            homeboy_wordpress_run_standalone_php_smoke_files "$standalone_php_smoke_files" || scope_status=$?
        fi
        if [ -n "$wordpress_smoke_files" ]; then
            HOMEBOY_WORDPRESS_HOST_SMOKE_FILES="$wordpress_smoke_files" bash "$SMOKE_RUNNER" "${PASSTHROUGH_ARGS[@]}" || scope_status=$?
        fi
        exit "$scope_status"
    fi
fi

# `test-*.php` is a PHPUnit file only when a declared PHPUnit config opts it in;
# see homeboy_wordpress_declares_phpunit_config.
homeboy_wordpress_is_phpunit_test_file() {
    case "$(basename "$1")" in
        *Test.php)
            return 0
            ;;
        test-*.php)
            homeboy_wordpress_declares_phpunit_config
            return $?
            ;;
        *)
            return 1
            ;;
    esac
}

# Standalone PHP smoke scripts are host smokes with their own runners, matching
# the shape --host-smoke-file already accepts. They are not PHPUnit classes, so
# the PHPUnit matcher above rejects them; without this matcher they reach the
# changed-scope router's terminal `else` and are counted but never executed.
homeboy_wordpress_is_php_smoke_file() {
    case "$1" in
        tests/*-smoke.php|tests/*/*-smoke.php|tests/*/*/*-smoke.php|tests/*/*/*/*-smoke.php|wordpress/tests/*-smoke.php|wordpress/tests/*/*-smoke.php|wordpress/tests/*/*/*-smoke.php|wordpress/tests/*/*/*/*-smoke.php)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

homeboy_wordpress_load_test_shard_manifest() {
    local manifest_path="${HOMEBOY_TEST_SHARD_MANIFEST:-}"
    local shard_id shard_tests test_file test_rel selected_count
    local current_inventory current_runner current_workspace shard_canonical shard_fingerprint

    [ -n "$manifest_path" ] || return 0

    if [ -n "${HOMEBOY_CHANGED_TEST_FILES:-}" ] || [ -n "$TARGET_FILE" ] || [ -n "$TARGET_HOST_SMOKE_FILE" ] || [ -n "${PASSTHROUGH_ARGS[0]+set}" ]; then
        echo "ERROR: HOMEBOY_TEST_SHARD_MANIFEST is mutually exclusive with other test selectors and passthrough arguments." >&2
        return 2
    fi
    if [ ! -f "$manifest_path" ] || [ -L "$manifest_path" ]; then
        echo "ERROR: WordPress test shard manifest must be a readable non-symlink file: ${manifest_path}" >&2
        return 2
    fi

    shard_id="$(jq -er '
        def hex_digest: type == "string" and test("^[0-9a-f]{64}$");
        def valid_test_path:
            type == "string"
            and length > 0
            and (startswith("/") | not)
            and (contains("\\") | not)
            and (split("/") | index("..") | not)
            and (test("[[:cntrl:]]") | not);
        if type != "object" then error("manifest must be an object")
        elif .schema != "homeboy/test-shard-manifest/v1" then error("unsupported schema")
        elif (.id | type) != "string" or (.id | test("^shard-[1-9][0-9]*$") | not) then error("invalid shard id")
        elif .runner != "wordpress" then error("runner must be wordpress")
        elif (.runner_fingerprint | hex_digest | not) then error("invalid runner fingerprint")
        elif (.workspace_fingerprint | hex_digest | not) then error("invalid workspace fingerprint")
        elif (.inventory_fingerprint | hex_digest | not) then error("invalid inventory fingerprint")
        elif (.tests | type) != "array" or (.tests | length) == 0 then error("tests must be a non-empty array")
        elif (.tests | all(valid_test_path) | not) then error("tests contain an invalid path")
        elif (.tests | unique | length) != (.tests | length) then error("tests contain duplicate paths")
        else .id end
    ' "$manifest_path")" || {
        echo "ERROR: invalid WordPress test shard manifest: ${manifest_path}" >&2
        return 2
    }
    shard_tests="$(jq -er '.tests[]' "$manifest_path")" || {
        echo "ERROR: could not read assigned tests from WordPress shard ${shard_id}." >&2
        return 2
    }

    current_inventory="$(mktemp)" || return 1
    if ! homeboy_wordpress_regenerate_test_inventory "$current_inventory" wordpress; then
        rm -f "$current_inventory"
        echo "ERROR: could not regenerate the current WordPress test inventory for shard validation." >&2
        return 2
    fi

    current_runner="$(jq -r '.runner_fingerprint' "$current_inventory")"
    current_workspace="$(jq -r '.workspace_fingerprint' "$current_inventory")"
    if [ "$current_runner" != "$(jq -r '.runner_fingerprint' "$manifest_path")" ] \
        || [ "$current_workspace" != "$(jq -r '.workspace_fingerprint' "$manifest_path")" ]; then
        rm -f "$current_inventory"
        echo "ERROR: WordPress shard ${shard_id} is stale for the current runner or workspace." >&2
        return 2
    fi
    if ! jq -e --slurpfile manifest "$manifest_path" '
        (.tests | map(.id)) as $inventory_ids
        | all($manifest[0].tests[]; . as $id | $inventory_ids | index($id) != null)
    ' "$current_inventory" >/dev/null; then
        rm -f "$current_inventory"
        echo "ERROR: WordPress shard ${shard_id} contains a test outside the current inventory." >&2
        return 2
    fi
    shard_canonical="$(jq -cS --slurpfile manifest "$manifest_path" '
        ($manifest[0].tests | reduce .[] as $test_id ({}; .[$test_id] = true)) as $selected
        | {schema,runner,runner_fingerprint,workspace_fingerprint,tests:(.tests | map(select($selected[.id])) | sort_by(.id))}
    ' "$current_inventory")"
    rm -f "$current_inventory"
    if command -v sha256sum >/dev/null 2>&1; then
        shard_fingerprint="$(printf '%s' "$shard_canonical" | sha256sum | cut -d ' ' -f 1)"
    elif command -v shasum >/dev/null 2>&1; then
        shard_fingerprint="$(printf '%s' "$shard_canonical" | shasum -a 256 | cut -d ' ' -f 1)"
    else
        echo "ERROR: WordPress shard validation requires sha256sum or shasum." >&2
        return 2
    fi
    if [ "$shard_fingerprint" != "$(jq -r '.inventory_fingerprint' "$manifest_path")" ]; then
        echo "ERROR: WordPress shard ${shard_id} inventory fingerprint does not match its assigned tests." >&2
        return 2
    fi

    selected_count=0
    while IFS= read -r test_file; do
        [ -n "$test_file" ] || continue
        selected_count=$((selected_count + 1))
        if ! test_rel="$(homeboy_wordpress_rel_test_file "$test_file")"; then
            echo "ERROR: WordPress shard ${shard_id} assigned a missing or out-of-component test: ${test_file}" >&2
            return 2
        fi
    done <<< "$shard_tests"

    [ "$selected_count" -gt 0 ] || {
        echo "ERROR: WordPress shard ${shard_id} selected no tests." >&2
        return 2
    }

    export HOMEBOY_WORDPRESS_SHARD_TEST_FILES="$shard_tests"
    export HOMEBOY_WORDPRESS_SHARD_ID="$shard_id"
    echo "TEST_SHARD_MANIFEST:id=${shard_id} selected=${selected_count}"
}

# Dispatch host PHP smokes exactly the way the exclusive_env scope above does:
# the declared settings decide which need a booted WordPress and which are
# standalone.
homeboy_wordpress_run_php_smoke_files() {
    local smoke_files_raw="$1"
    local smoke_rel smoke_environment
    local standalone_php_smoke_files=""
    local wordpress_smoke_files=""
    local status=0

    WORDPRESS_CHANGED_SCOPE_HOST_PHP_FILES=0
    # Resolve once here; the classifier below runs in command substitutions.
    homeboy_wordpress_resolve_test_paths || return $?

    while IFS= read -r smoke_rel; do
        [ -n "$smoke_rel" ] || continue
        # standalone_php_test_paths is the explicit standalone contract; every
        # other smoke runs against a booted WordPress.
        smoke_environment="$(homeboy_wordpress_test_environment "$smoke_rel")" || return $?
        if [ "$smoke_environment" = "standalone-php" ]; then
            standalone_php_smoke_files+="${standalone_php_smoke_files:+$'\n'}${smoke_rel}"
        else
            wordpress_smoke_files+="${wordpress_smoke_files:+$'\n'}${smoke_rel}"
        fi
    done <<< "$smoke_files_raw"

    if [ -n "$standalone_php_smoke_files" ]; then
        homeboy_wordpress_run_standalone_php_smoke_files "$standalone_php_smoke_files" || status=$?
    fi
    if [ -n "$wordpress_smoke_files" ]; then
        while IFS= read -r smoke_rel; do
            [ -n "$smoke_rel" ] || continue
            WORDPRESS_CHANGED_SCOPE_HOST_PHP_FILES=$((WORDPRESS_CHANGED_SCOPE_HOST_PHP_FILES + 1))
        done <<< "$wordpress_smoke_files"
        HOMEBOY_WORDPRESS_HOST_SMOKE_FILES="$wordpress_smoke_files" bash "$SMOKE_RUNNER" "${PASSTHROUGH_ARGS[@]}" || status=$?
        [ "$status" -ne 2 ] || exit 2
    fi
    return "$status"
}

homeboy_wordpress_write_host_php_results() {
    local total="$1"
    local passed="$2"
    local failed="$3"
    local source="$4"

    if ! type homeboy_write_test_results >/dev/null 2>&1 && [ -n "${HOMEBOY_RUNTIME_WRITE_TEST_RESULTS:-}" ] && [ -f "$HOMEBOY_RUNTIME_WRITE_TEST_RESULTS" ]; then
        # shellcheck source=/dev/null
        source "$HOMEBOY_RUNTIME_WRITE_TEST_RESULTS"
    fi
    if type homeboy_write_test_results >/dev/null 2>&1; then
        homeboy_write_test_results "$total" "$passed" "$failed" 0 "$source"
    elif [ -n "${HOMEBOY_TEST_RESULTS_FILE:-}" ]; then
        echo "ERROR: WordPress host-PHP result normalization cannot write HOMEBOY_TEST_RESULTS_FILE." >&2
        return 2
    fi
}

# Select the booted-WordPress smokes a full suite must dispatch: every resolved
# wordpress_test_paths file. Only executable smoke shapes are routed; a
# declared support file is recorded as an explicit exclusion so the ledger
# still accounts for every declared file.
homeboy_wordpress_collect_full_suite_wordpress_smoke_files() {
    local test_rel

    FULL_SUITE_WORDPRESS_SMOKE_FILES=""
    FULL_SUITE_WORDPRESS_SMOKE_SELECTED=0
    FULL_SUITE_WORDPRESS_SMOKE_EXCLUDED=0

    homeboy_wordpress_resolve_test_paths || return 2
    while IFS= read -r test_rel; do
        [ -n "$test_rel" ] || continue
        if ! homeboy_wordpress_is_php_smoke_file "$test_rel"; then
            echo "FULL_SUITE_WORDPRESS_SMOKE_EXCLUDED:${test_rel}:reason=unsupported_test_shape"
            FULL_SUITE_WORDPRESS_SMOKE_EXCLUDED=$((FULL_SUITE_WORDPRESS_SMOKE_EXCLUDED + 1))
            continue
        fi
        FULL_SUITE_WORDPRESS_SMOKE_FILES+="${FULL_SUITE_WORDPRESS_SMOKE_FILES:+$'\n'}${test_rel}"
        FULL_SUITE_WORDPRESS_SMOKE_SELECTED=$((FULL_SUITE_WORDPRESS_SMOKE_SELECTED + 1))
        echo "FULL_SUITE_WORDPRESS_SMOKE_ROUTE:${test_rel}:runner=host-smoke-wp"
    done <<< "$HOMEBOY_WORDPRESS_WORDPRESS_TEST_FILES"
}

homeboy_wordpress_replay_test_shard() {
    local test_file test_rel declared_status
    local phpunit_files=""
    local standalone_files=""
    local selected=0
    local routed=0
    local standalone_status=0
    local phpunit_status=0
    local shard_status=0

    while IFS= read -r test_file; do
        [ -n "$test_file" ] || continue
        selected=$((selected + 1))
        test_rel="$(homeboy_wordpress_rel_test_file "$test_file")" || return 2
        # Route on the same declarations that made the member part of the
        # standalone suite in the inventory: a declared standalone PHP test
        # replays through the bounded host-PHP runner, everything else through
        # the WordPress runtime backend.
        if homeboy_wordpress_is_declared_standalone_php_test_file "$test_rel"; then
            standalone_files+="${standalone_files:+$'\n'}${test_rel}"
            echo "TEST_SHARD_ROUTE:${test_rel}:runner=host-php-smoke"
            routed=$((routed + 1))
        else
            declared_status=$?
            [ "$declared_status" -eq 1 ] || return "$declared_status"
            phpunit_files+="${phpunit_files:+$'\n'}${test_rel}"
            echo "TEST_SHARD_ROUTE:${test_rel}:runner=phpunit"
            routed=$((routed + 1))
        fi
    done <<< "$HOMEBOY_WORDPRESS_SHARD_TEST_FILES"

    # A mixed shard must run both backends even when the first fails, and the
    # exit status is the worst of the two: returning early would let a failing
    # half erase the other half's evidence, and passing early would let one
    # half's success erase the other's failure. The runtime backend's status
    # takes precedence when both fail, matching full-suite behavior.
    if [ -n "$standalone_files" ]; then
        homeboy_wordpress_run_standalone_php_smoke_files "$standalone_files" || standalone_status=$?
    fi
    if [ -n "$phpunit_files" ]; then
        export HOMEBOY_WORDPRESS_PHPUNIT_CHANGED_TEST_FILES="$phpunit_files"
        WORDPRESS_RUNTIME_RUNNER="$(homeboy_wordpress_runtime_runner)" || return $?
        bash "$WORDPRESS_RUNTIME_RUNNER" "${PASSTHROUGH_ARGS[@]}" || phpunit_status=$?
    fi

    [ "$selected" -eq "$routed" ] || {
        echo "ERROR: WordPress shard ${HOMEBOY_WORDPRESS_SHARD_ID} routed ${routed} of ${selected} assigned tests." >&2
        return 2
    }
    shard_status="$phpunit_status"
    if [ "$shard_status" -eq 0 ]; then
        shard_status="$standalone_status"
    fi
    if [ "$shard_status" -ne 0 ]; then
        echo "TEST_SHARD_SUMMARY:id=${HOMEBOY_WORDPRESS_SHARD_ID} selected=${selected} routed=${routed} status=failed"
        return "$shard_status"
    fi
    echo "TEST_SHARD_SUMMARY:id=${HOMEBOY_WORDPRESS_SHARD_ID} selected=${selected} routed=${routed} status=passed"
    if ! type homeboy_write_test_results >/dev/null 2>&1 && [ -n "${HOMEBOY_RUNTIME_WRITE_TEST_RESULTS:-}" ] && [ -f "$HOMEBOY_RUNTIME_WRITE_TEST_RESULTS" ]; then
        # shellcheck source=/dev/null
        source "$HOMEBOY_RUNTIME_WRITE_TEST_RESULTS"
    fi
    if type homeboy_write_test_results >/dev/null 2>&1; then
        homeboy_write_test_results "$selected" "$selected" 0 0 "shard-membership"
    elif [ -n "${HOMEBOY_TEST_RESULTS_FILE:-}" ]; then
        echo "ERROR: WordPress shard result normalization cannot write HOMEBOY_TEST_RESULTS_FILE." >&2
        return 2
    fi
}

if [ -n "${HOMEBOY_TEST_SHARD_MANIFEST:-}" ]; then
    homeboy_wordpress_load_test_shard_manifest || exit $?
    homeboy_wordpress_replay_test_shard || exit $?
    exit 0
fi

if [ -z "$TARGET_FILE" ] && [ -n "${HOMEBOY_CHANGED_TEST_FILES:-}" ]; then
    changed_js_smoke_files=""
    changed_shell_smoke_files=""
    changed_node_test_files=""
    changed_php_smoke_files=""
    changed_phpunit_files=""
    changed_non_host_smoke_files=0
    changed_selected_count=0
    changed_routed_count=0
    changed_excluded_count=0
    while IFS= read -r changed_test_file; do
        [ -n "$changed_test_file" ] || continue
        changed_selected_count=$((changed_selected_count + 1))
        if ! changed_test_rel="$(homeboy_wordpress_rel_test_file "$changed_test_file")"; then
            # Every selected path must be accounted for. A path that cannot be
            # resolved inside the component is a real exclusion, not a silent
            # drop, so name it and its reason.
            echo "CHANGED_SCOPE_EXCLUDED:${changed_test_file}:reason=unresolved_outside_component"
            changed_excluded_count=$((changed_excluded_count + 1))
            changed_non_host_smoke_files=1
            continue
        fi
        if homeboy_wordpress_is_js_smoke_file "$changed_test_rel"; then
            if [ -n "$changed_js_smoke_files" ]; then
                changed_js_smoke_files+=$'\n'
            fi
            changed_js_smoke_files+="$changed_test_rel"
            echo "CHANGED_SCOPE_ROUTE:${changed_test_rel}:runner=host-js-smoke"
            changed_routed_count=$((changed_routed_count + 1))
        elif homeboy_wordpress_is_shell_smoke_file "$changed_test_rel"; then
            if [ -n "$changed_shell_smoke_files" ]; then
                changed_shell_smoke_files+=$'\n'
            fi
            changed_shell_smoke_files+="$changed_test_rel"
            echo "CHANGED_SCOPE_ROUTE:${changed_test_rel}:runner=host-shell-smoke"
            changed_routed_count=$((changed_routed_count + 1))
        elif homeboy_wordpress_is_node_test_file "$changed_test_rel"; then
            if [ -n "$changed_node_test_files" ]; then
                changed_node_test_files+=$'\n'
            fi
            changed_node_test_files+="$changed_test_rel"
            echo "CHANGED_SCOPE_ROUTE:${changed_test_rel}:runner=node-test"
            changed_routed_count=$((changed_routed_count + 1))
        elif homeboy_wordpress_is_php_smoke_file "$changed_test_rel"; then
            if [ -n "$changed_php_smoke_files" ]; then
                changed_php_smoke_files+=$'\n'
            fi
            changed_php_smoke_files+="$changed_test_rel"
            echo "CHANGED_SCOPE_ROUTE:${changed_test_rel}:runner=host-php-smoke"
            changed_routed_count=$((changed_routed_count + 1))
        elif homeboy_wordpress_is_declared_standalone_php_test_file "$changed_test_rel"; then
            if [ -n "$changed_php_smoke_files" ]; then
                changed_php_smoke_files+=$'\n'
            fi
            changed_php_smoke_files+="$changed_test_rel"
            echo "CHANGED_SCOPE_ROUTE:${changed_test_rel}:runner=host-php-smoke"
            changed_routed_count=$((changed_routed_count + 1))
        elif homeboy_wordpress_is_phpunit_test_file "$changed_test_rel"; then
            if [ -n "$changed_phpunit_files" ]; then
                changed_phpunit_files+=$'\n'
            fi
            changed_phpunit_files+="$changed_test_rel"
            changed_non_host_smoke_files=1
            echo "CHANGED_SCOPE_ROUTE:${changed_test_rel}:runner=phpunit"
            changed_routed_count=$((changed_routed_count + 1))
        else
            # Support files (fixtures, test doubles) are legitimately not
            # executable tests. That is a correct exclusion, but it must be a
            # recorded classification rather than a path that just disappears.
            echo "CHANGED_SCOPE_EXCLUDED:${changed_test_rel}:reason=unsupported_test_shape"
            changed_excluded_count=$((changed_excluded_count + 1))
            changed_non_host_smoke_files=1
        fi
    done <<< "$HOMEBOY_CHANGED_TEST_FILES"

    # Executed counts must reconcile with selected files. This summary is the
    # ledger a reviewer reads when a changed scope reports zero tests.
    echo "CHANGED_SCOPE_SUMMARY:selected=${changed_selected_count} routed=${changed_routed_count} excluded=${changed_excluded_count}"

    # Selected PHPUnit files must reach the WordPress runtime backend as an
    # explicit scope. Without it a changed-file review silently widens to the
    # full suite, and the backend cannot report whether the selection ran.
    if [ -n "$changed_phpunit_files" ]; then
        export HOMEBOY_WORDPRESS_PHPUNIT_CHANGED_TEST_FILES="$changed_phpunit_files"
    fi

    # Host PHP smokes run regardless of what else is in scope, and their status
    # is carried into whichever exit path this branch takes. A failing smoke
    # must not be erased by a passing PHPUnit run that follows it.
    changed_scope_status=0
    if [ -n "$changed_php_smoke_files" ]; then
        homeboy_wordpress_run_php_smoke_files "$changed_php_smoke_files" || changed_scope_status=$?
    fi

    if [ -n "$changed_js_smoke_files" ] && [ -z "$changed_shell_smoke_files" ] && [ -z "$changed_node_test_files" ] && [ "$changed_non_host_smoke_files" -eq 0 ]; then
        homeboy_wordpress_run_js_smoke_files "$changed_js_smoke_files"
        exit "$changed_scope_status"
    fi

    if [ -z "$changed_js_smoke_files" ] && [ -n "$changed_shell_smoke_files" ] && [ -z "$changed_node_test_files" ] && [ "$changed_non_host_smoke_files" -eq 0 ]; then
        homeboy_wordpress_run_shell_smoke_files "$changed_shell_smoke_files"
        exit "$changed_scope_status"
    fi

    if [ -z "$changed_js_smoke_files" ] && [ -z "$changed_shell_smoke_files" ] && [ -n "$changed_node_test_files" ] && [ "$changed_non_host_smoke_files" -eq 0 ]; then
        homeboy_wordpress_run_js_unit_test_files "$changed_node_test_files" || changed_scope_status=$?
        exit "$changed_scope_status"
    fi

    if [ -n "$changed_node_test_files" ]; then
        homeboy_wordpress_run_js_unit_test_files "$changed_node_test_files" || exit $?
    fi

    # PHP smokes with nothing requiring the PHPUnit backend are a complete
    # scope on their own. Falling through here would hand WP Codebox an empty
    # changed-test list, which it reads as "run everything" — silently widening
    # a changed-file review to the full suite.
    if [ -n "$changed_php_smoke_files" ] && [ -z "$changed_js_smoke_files" ] && [ -z "$changed_shell_smoke_files" ] && [ -z "$changed_node_test_files" ] && [ "$changed_non_host_smoke_files" -eq 0 ]; then
        # A standalone-only scope has exact host-PHP counts. Publish them here
        # instead of falling through to PHPUnit, whose empty changed scope means
        # a full-suite run and whose results would not describe these scripts.
        if [ "${WORDPRESS_CHANGED_SCOPE_HOST_PHP_FILES:-0}" -eq 0 ]; then
            homeboy_wordpress_write_host_php_results \
                "$changed_routed_count" \
                "${WORDPRESS_STANDALONE_PHP_SMOKE_PASSED:-0}" \
                "${WORDPRESS_STANDALONE_PHP_SMOKE_FAILED:-0}" \
                "changed-scope-host-php" || changed_scope_status=$?
        fi
        exit "$changed_scope_status"
    fi
fi

if [ -n "$TARGET_FILE" ]; then
    if ! target_rel="$(homeboy_wordpress_rel_test_file "$TARGET_FILE")"; then
        echo "ERROR: requested test file not found: ${TARGET_FILE}" >&2
        exit 2
    fi

    target_base="$(basename "$target_rel")"
    if homeboy_wordpress_is_node_test_file "$target_rel"; then
        homeboy_wordpress_run_js_unit_test_files "$target_rel"
        exit $?
    fi

    if homeboy_wordpress_is_js_smoke_file "$target_rel"; then
        homeboy_wordpress_run_js_smoke_files "$target_rel"
        exit 0
    fi

    if homeboy_wordpress_is_shell_smoke_file "$target_rel"; then
        homeboy_wordpress_run_shell_smoke_files "$target_rel"
        exit 0
    fi

    if homeboy_wordpress_is_configured_phpunit_file "$target_rel"; then
        configured_phpunit_root=$(homeboy_wordpress_configured_phpunit_test_root || true)
        configured_phpunit_target="${PLUGIN_PATH}/${target_rel}"
        configured_phpunit_rel="${configured_phpunit_target#"${configured_phpunit_root%/}/"}"
        if [ -z "$configured_phpunit_root" ] || [ "$configured_phpunit_rel" = "$configured_phpunit_target" ]; then
            configured_phpunit_rel="$target_rel"
        fi
        if homeboy_wordpress_is_phpunit_test_file "$target_rel"; then
            WORDPRESS_RUNTIME_RUNNER="$(homeboy_wordpress_runtime_runner)" || exit $?
            HOMEBOY_WORDPRESS_PHPUNIT_TEST_FILE="$configured_phpunit_rel" exec bash "$WORDPRESS_RUNTIME_RUNNER" "${PASSTHROUGH_ARGS[@]}"
        fi
        echo "ERROR: cannot classify requested WordPress test file under configured PHPUnit test root: ${target_rel}" >&2
        echo "  PHPUnit files must match *Test.php, or test-*.php when a PHPUnit config or suite declares them." >&2
        exit 2
    fi

    case "$target_rel" in
        tests/*.php|tests/*/*.php|tests/*/*/*.php|tests/*/*/*/*.php)
            case "$target_base" in
                *-smoke.php)
                    homeboy_wordpress_resolve_test_paths || exit $?
                    target_environment="$(homeboy_wordpress_test_environment "$target_rel")" || exit $?
                    if [ "$target_environment" = "standalone-php" ]; then
                        # The sibling branch execs, so it terminates here. This
                        # one returns, and without an explicit exit the request
                        # for one file falls through into the full-suite PHPUnit
                        # run below.
                        homeboy_wordpress_run_standalone_php_smoke_files "$target_rel"
                        exit $?
                    else
                        HOMEBOY_WORDPRESS_HOST_SMOKE_FILE="$target_rel" exec bash "$SMOKE_RUNNER" "${PASSTHROUGH_ARGS[@]}"
                    fi
                    ;;
                *)
                    if homeboy_wordpress_is_phpunit_test_file "$target_rel"; then
                        WORDPRESS_RUNTIME_RUNNER="$(homeboy_wordpress_runtime_runner)" || exit $?
                        HOMEBOY_WORDPRESS_PHPUNIT_TEST_FILE="$target_rel" exec bash "$WORDPRESS_RUNTIME_RUNNER" "${PASSTHROUGH_ARGS[@]}"
                    fi
                    echo "ERROR: cannot classify requested WordPress test file: ${target_rel}" >&2
                    echo "  Standalone smoke files must match tests/**/*-smoke.php." >&2
                    echo "  PHPUnit files must match tests/**/*Test.php, or tests/**/test-*.php when a PHPUnit config or suite declares them." >&2
                    exit 2
                    ;;
            esac
            ;;
        *)
            echo "ERROR: requested WordPress test file must live under tests/: ${target_rel}" >&2
            exit 2
            ;;
    esac
fi

# Full-suite run (no --file, no changed-file scope): the resolved standalone PHP
# selection (convention default tests/**/*-smoke.php unless the component
# declares its own list) is part of the suite. It uses the same resolver and
# bounded host-PHP runner as changed scopes.
homeboy_wordpress_collect_full_suite_standalone_php_files || exit $?
# A mixed changed-file scope reaches this tail for its PHPUnit half. Selecting
# the wordpress_test_paths half there would widen that review into a full-suite
# run, so it is collected only when nothing narrowed this invocation.
FULL_SUITE_WORDPRESS_SMOKE_FILES=""
FULL_SUITE_WORDPRESS_SMOKE_SELECTED=0
FULL_SUITE_WORDPRESS_SMOKE_EXCLUDED=0
if [ -z "${HOMEBOY_CHANGED_TEST_FILES:-}" ] && [ -z "$TARGET_FILE" ]; then
    homeboy_wordpress_collect_full_suite_wordpress_smoke_files || exit $?
fi
full_suite_phpunit_root="$(homeboy_wordpress_full_suite_phpunit_root || true)"
full_suite_phpunit_status=0
if [ -n "$full_suite_phpunit_root" ]; then
    homeboy_wordpress_has_phpunit_tests "$full_suite_phpunit_root" || full_suite_phpunit_status=$?
    if [ "$full_suite_phpunit_status" -ne 0 ] && [ "$full_suite_phpunit_status" -ne 1 ]; then
        echo "ERROR: unable to inspect PHPUnit test root: ${full_suite_phpunit_root}" >&2
        exit "$full_suite_phpunit_status"
    fi
fi

full_suite_standalone_status=0
if [ -n "$FULL_SUITE_STANDALONE_PHP_FILES" ]; then
    homeboy_wordpress_run_standalone_php_smoke_files "$FULL_SUITE_STANDALONE_PHP_FILES" || full_suite_standalone_status=$?
fi
echo "FULL_SUITE_STANDALONE_PHP_SUMMARY:candidates=$((FULL_SUITE_STANDALONE_PHP_SELECTED + FULL_SUITE_STANDALONE_PHP_EXCLUDED)) selected=${FULL_SUITE_STANDALONE_PHP_SELECTED} routed=${FULL_SUITE_STANDALONE_PHP_ROUTED} excluded=${FULL_SUITE_STANDALONE_PHP_EXCLUDED} passed=${WORDPRESS_STANDALONE_PHP_SMOKE_PASSED:-0} failed=${WORDPRESS_STANDALONE_PHP_SMOKE_FAILED:-0}"

# The declared booted-WordPress half (wordpress_test_paths) runs in the same suite. Its status
# is carried rather than discarded, so a declared WordPress smoke can fail the
# gate instead of disappearing from it.
full_suite_wordpress_smoke_status=0
full_suite_wordpress_smoke_passed=0
full_suite_wordpress_smoke_failed=0
if [ -n "$FULL_SUITE_WORDPRESS_SMOKE_FILES" ]; then
    # The backend reports its own counts on stdout. Tee keeps the live progress
    # markers while capturing the summary, so this suite can reconcile executed
    # tests instead of inferring them from an exit status alone.
    full_suite_wordpress_smoke_log="$(mktemp "${TMPDIR:-/tmp}/homeboy-wordpress-full-suite-smoke.XXXXXX")"
    set +e
    HOMEBOY_WORDPRESS_HOST_SMOKE_FILES="$FULL_SUITE_WORDPRESS_SMOKE_FILES" bash "$SMOKE_RUNNER" "${PASSTHROUGH_ARGS[@]}" 2>&1 | tee "$full_suite_wordpress_smoke_log"
    full_suite_wordpress_smoke_status="${PIPESTATUS[0]}"
    set -e
    full_suite_wordpress_smoke_summary="$(grep -E '^HOST_SMOKE_SUMMARY:' "$full_suite_wordpress_smoke_log" | tail -1 || true)"
    if [ -n "$full_suite_wordpress_smoke_summary" ]; then
        full_suite_wordpress_smoke_passed="$(printf '%s' "$full_suite_wordpress_smoke_summary" | sed -n 's/.*passed=\([0-9]*\).*/\1/p')"
        full_suite_wordpress_smoke_failed="$(printf '%s' "$full_suite_wordpress_smoke_summary" | sed -n 's/.*failed=\([0-9]*\).*/\1/p')"
    fi
    full_suite_wordpress_smoke_passed="${full_suite_wordpress_smoke_passed:-0}"
    full_suite_wordpress_smoke_failed="${full_suite_wordpress_smoke_failed:-0}"
    rm -f "$full_suite_wordpress_smoke_log"
    [ "$full_suite_wordpress_smoke_status" -ne 2 ] || exit 2
fi
if [ -z "${HOMEBOY_CHANGED_TEST_FILES:-}" ] && [ -z "$TARGET_FILE" ]; then
    echo "FULL_SUITE_WORDPRESS_SMOKE_SUMMARY:candidates=$((FULL_SUITE_WORDPRESS_SMOKE_SELECTED + FULL_SUITE_WORDPRESS_SMOKE_EXCLUDED)) selected=${FULL_SUITE_WORDPRESS_SMOKE_SELECTED} routed=${FULL_SUITE_WORDPRESS_SMOKE_SELECTED} excluded=${FULL_SUITE_WORDPRESS_SMOKE_EXCLUDED}"
fi
if [ "$full_suite_standalone_status" -eq 0 ] && [ "$full_suite_wordpress_smoke_status" -ne 0 ]; then
    full_suite_standalone_status="$full_suite_wordpress_smoke_status"
fi

if [ "$full_suite_phpunit_status" -eq 1 ]; then
    if [ "$FULL_SUITE_STANDALONE_PHP_SELECTED" -gt 0 ] || [ "$FULL_SUITE_WORDPRESS_SMOKE_SELECTED" -gt 0 ]; then
        homeboy_wordpress_write_host_php_results \
            "$((FULL_SUITE_STANDALONE_PHP_SELECTED + FULL_SUITE_WORDPRESS_SMOKE_SELECTED))" \
            "$(( ${WORDPRESS_STANDALONE_PHP_SMOKE_PASSED:-0} + full_suite_wordpress_smoke_passed ))" \
            "$(( ${WORDPRESS_STANDALONE_PHP_SMOKE_FAILED:-0} + full_suite_wordpress_smoke_failed ))" \
            "full-suite-host-php" || exit $?
        exit "$full_suite_standalone_status"
    else
        homeboy_wordpress_handle_no_phpunit_tests
        exit $?
    fi
fi
WORDPRESS_RUNTIME_RUNNER="$(homeboy_wordpress_runtime_runner)" || exit $?
# A host PHP smoke in this changed scope already failed. `exec` would replace
# this process and report only the PHPUnit backend's status, erasing that
# failure. Run the backend for its evidence, then report the worst status.
if [ "${changed_scope_status:-0}" -ne 0 ] || [ "$full_suite_standalone_status" -ne 0 ]; then
    wordpress_runtime_status=0
    bash "$WORDPRESS_RUNTIME_RUNNER" "${PASSTHROUGH_ARGS[@]}" || wordpress_runtime_status=$?
    if [ "$wordpress_runtime_status" -ne 0 ]; then
        exit "$wordpress_runtime_status"
    fi
    if [ "${changed_scope_status:-0}" -ne 0 ]; then
        exit "$changed_scope_status"
    fi
    exit "$full_suite_standalone_status"
fi
exec bash "$WORDPRESS_RUNTIME_RUNNER" "${PASSTHROUGH_ARGS[@]}"
