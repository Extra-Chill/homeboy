#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_PATH="$(cd "${SCRIPT_DIR}/../.." && pwd)"
bundled_wp="${EXTENSION_PATH}/vendor/bin/wp"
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
printf '%s\n' "$*" >> "$HOST_WP_LOG"
exit 1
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
$resolved_wp = shell_exec( 'command -v wp' );
$expected_wp = getenv( 'EXPECTED_WP_PATH' ) ?: $path[0] . '/wp';
if ( ( $path[1] ?? '' ) !== getenv( 'HOST_PATH' ) || $resolved_wp !== $expected_wp . "\n" ) {
    fwrite( STDERR, "Expected wp at $expected_wp, resolved $resolved_wp\n" );
    exit( 1 );
}
PHP

# Core source resolution is unrelated to this test; don't fetch it.
cat > "${fixture}/wp-codebox-paths.sh" <<'SH'
homeboy_wp_codebox_wordpress_source() {
    return 1
}
SH

REAL_PHP="$(command -v php)"
export REAL_PHP
export PHP_LOG="${fixture}/php.log"
export HOST_WP_LOG="${fixture}/host-wp.log"
export WP_CLI_CONFIG_PATH=/dev/null
export WP_CLI_ALLOW_ROOT=1
export HOST_PATH="${fixture}/host bin:${PATH}"
expected_wp_version="$(WP_CLI_PHP="$REAL_PHP" "$bundled_wp" --version)"

run_runner() {
    local extension_path="$1" wp_override="$2" expected="$3" expected_path="${4:-}"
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
        EXPECTED_WP_VERSION="$expected" EXPECTED_WP_PATH="$expected_path" PATH="$HOST_PATH" \
        bash "${SCRIPT_DIR}/test-runner.sh" > "${fixture}/run.out" 2>&1; then
        printf 'Standalone WP-CLI run failed:\n%s\n' "$(< "${fixture}/run.out")" >&2
        exit 1
    fi
    grep -Fx 'PHP_SMOKE_OK:tests/wp-cli-smoke.php' "${fixture}/run.out"
    grep -Fxq "${component}/tests/wp-cli-smoke.php" "$PHP_LOG"
    [ "$(grep -c '^  WP-CLI: ' "${fixture}/run.out")" -eq 1 ]
}

run_runner "$EXTENSION_PATH" '' "$expected_wp_version" "$bundled_wp"
grep -Fx "  WP-CLI: ${bundled_wp} (${expected_wp_version})" "${fixture}/run.out"
# Both the header probe and the smoke's subprocess used the selected PHP.
[ "$(grep -Fc -- ' --version' "$PHP_LOG")" -eq 2 ]

# A PHP entrypoint (including a PHAR) uses the same PHP as the smoke too.
cat > "${fixture}/custom wp.php" <<'PHP'
<?php
if ( array_slice( $argv, 1 ) !== array( '--version' ) ) {
    exit( 2 );
}
echo "WP-CLI fixture-override\n";
PHP
run_runner "$EXTENSION_PATH" "${fixture}/custom wp.php" 'WP-CLI fixture-override'
grep -E '^  WP-CLI: .+/bin/wp \(WP-CLI fixture-override\)$' "${fixture}/run.out"
[ "$(grep -Fxc -- "${fixture}/custom wp.php --version" "$PHP_LOG")" -eq 2 ]
if [ -e "$HOST_WP_LOG" ]; then
    echo 'The runner invoked the host wp despite a managed WP-CLI' >&2
    exit 1
fi

# Without bundled WP-CLI, smokes still run with their original PATH even if the host version probe fails.
mkdir "${fixture}/extension-without-vendor"
cat > "${component}/tests/wp-cli-smoke.php" <<'PHP'
<?php
exit( getenv( 'PATH' ) === getenv( 'HOST_PATH' ) ? 0 : 1 );
PHP
run_runner "${fixture}/extension-without-vendor" '' ''
grep -Fx "WARNING: Bundled WP-CLI missing or not executable: ${fixture}/extension-without-vendor/vendor/bin/wp. Using host PATH for standalone smokes." "${fixture}/run.out"
grep -Fx "  WP-CLI: ${fixture}/host bin/wp (version unavailable)" "${fixture}/run.out"
[ "$(< "$HOST_WP_LOG")" = '--version' ]

echo 'Standalone WP-CLI smoke passed'
