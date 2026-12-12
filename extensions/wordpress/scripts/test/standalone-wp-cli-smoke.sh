#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_PATH="$(cd "${SCRIPT_DIR}/../.." && pwd)"
bundled_wp="${EXTENSION_PATH}/vendor/wp-cli/wp-cli/bin/wp"
if [ ! -x "$bundled_wp" ]; then
    echo "Missing ${bundled_wp}; run composer install in ${EXTENSION_PATH} first." >&2
    exit 1
fi

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
component="${fixture}/component"
mkdir -p "${component}/tests" "${fixture}/host bin"

cat > "${fixture}/host bin/wp" <<'SH'
#!/usr/bin/env bash
echo 'Host wp must not be invoked' | tee -a "$HOST_WP_LOG" >&2
exit 97
SH
cat > "${fixture}/custom php" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$PHP_LOG"
exec "$REAL_PHP" "$@"
SH
chmod +x "${fixture}/host bin/wp" "${fixture}/custom php"

cat > "${component}/tests/wp-cli-smoke.php" <<'PHP'
<?php
exec( 'wp --version', $output, $status );
if ( $status !== 0 || implode( "\n", $output ) !== getenv( 'EXPECTED_WP_VERSION' ) ) {
    fwrite( STDERR, 'Unexpected wp --version result: ' . implode( "\n", $output ) . " (exit $status)\n" );
    exit( 1 );
}
$path = explode( PATH_SEPARATOR, getenv( 'PATH' ), 2 );
if ( ( $path[1] ?? '' ) !== getenv( 'HOST_PATH' ) || scandir( $path[0] ) !== array( '.', '..', 'wp' ) ) {
    fwrite( STDERR, "Expected only a wp shim to be added to PATH\n" );
    exit( 1 );
}
PHP

# Core source resolution is unrelated to this test; don't fetch it.
cat > "${fixture}/wp-codebox-paths.sh" <<'SH'
homeboy_wp_codebox_wordpress_source() {
    return 1
}
SH

export REAL_PHP="$(command -v php)"
export PHP_LOG="${fixture}/php.log"
export HOST_WP_LOG="${fixture}/host-wp.log"
export WP_CLI_CONFIG_PATH=/dev/null
export WP_CLI_ALLOW_ROOT=1
export HOST_PATH="${fixture}/host bin:${PATH}"
expected_wp_version="$(WP_CLI_PHP="$REAL_PHP" "$bundled_wp" --version)"

run_runner() {
    local extension_path="$1" wp_override="$2" expected="$3"
    : > "$PHP_LOG"
    if ! HOMEBOY_CORE_DIR="${HOMEBOY_CORE_DIR:-$(cd "${EXTENSION_PATH}/../.." && pwd)}" \
        HOMEBOY_EXTENSION_PATH="$extension_path" \
        HOMEBOY_COMPONENT_ID=component \
        HOMEBOY_COMPONENT_PATH="$component" \
        HOMEBOY_COMPONENT_SHAPE=plugin \
        HOMEBOY_RUNTIME_WP_CODEBOX_PATHS="${fixture}/wp-codebox-paths.sh" \
        HOMEBOY_SETTINGS_JSON='{"standalone_php_test_paths":["tests/wp-cli-smoke.php"]}' \
        HOMEBOY_PHP_BIN="${fixture}/custom php" \
        HOMEBOY_WP_CLI_BIN="$wp_override" \
        EXPECTED_WP_VERSION="$expected" PATH="$HOST_PATH" \
        bash "${SCRIPT_DIR}/test-runner.sh" > "${fixture}/run.out" 2>&1; then
        printf 'Standalone WP-CLI run failed:\n%s\n' "$(< "${fixture}/run.out")" >&2
        exit 1
    fi
    grep -Fx 'PHP_SMOKE_OK:tests/wp-cli-smoke.php' "${fixture}/run.out"
    grep -Fxq "${component}/tests/wp-cli-smoke.php" "$PHP_LOG"
}

check_managed_wp() {
    local wp_override="$1" expected="$2" managed_path="${1:-$bundled_wp}"
    run_runner "$EXTENSION_PATH" "$wp_override" "$expected"
    grep -Fx "  WP-CLI: ${managed_path} (${expected#WP-CLI })" "${fixture}/run.out"
    # The backend's version probe and the smoke's wp subprocess both used custom PHP.
    [ "$(grep -Fc -- ' --version' "$PHP_LOG")" -eq 2 ]
}

check_managed_wp '' "$expected_wp_version"

# A PHP entrypoint (including a PHAR) uses the same PHP as the smoke too.
cat > "${fixture}/custom wp.php" <<'PHP'
<?php
if ( $argv !== array( __FILE__, '--version' ) ) {
    exit( 2 );
}
echo "WP-CLI fixture-override\n";
PHP
check_managed_wp "${fixture}/custom wp.php" 'WP-CLI fixture-override'

# Without Composer dependencies, non-WP-CLI smokes still run with their original PATH.
mkdir "${fixture}/extension-without-vendor"
cat > "${component}/tests/wp-cli-smoke.php" <<'PHP'
<?php
exit( getenv( 'PATH' ) === getenv( 'HOST_PATH' ) ? 0 : 1 );
PHP
run_runner "${fixture}/extension-without-vendor" '' ''
grep -Fq "WARNING: WP-CLI unavailable for standalone smokes: missing or unreadable ${fixture}/extension-without-vendor/vendor/wp-cli/wp-cli/bin/wp. Leaving PATH unchanged" "${fixture}/run.out"
if [ -s "$HOST_WP_LOG" ]; then
    echo 'The runner invoked the host wp' >&2
    exit 1
fi

echo 'Standalone WP-CLI smoke passed'
