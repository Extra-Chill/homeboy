#!/usr/bin/env bash
set -euo pipefail

# Execute the host-smoke contract through the installed WP Codebox runtime. The
# smokes check the CLI stream constants and read the injected dependency roots.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_PATH="$(cd "${SCRIPT_DIR}/../.." && pwd)"
export HOMEBOY_CORE_DIR="${HOMEBOY_CORE_DIR:-$(cd "${EXTENSION_PATH}/../.." && pwd)}"
RESOLVE_CONTEXT_HELPER="${HOMEBOY_RUNTIME_RESOLVE_CONTEXT:-${HOMEBOY_CORE_DIR}/crates/homeboy-core/src/extension/runtime/resolve-context.sh}"
WP_CODEBOX_BIN="${HOMEBOY_WP_CODEBOX_BIN:-wp-codebox}"
WORKDIR="$(mktemp -d)"
trap 'rm -rf "$WORKDIR"' EXIT

if [ ! -f "$RESOLVE_CONTEXT_HELPER" ]; then
    echo "Missing resolve-context helper: ${RESOLVE_CONTEXT_HELPER}" >&2
    exit 1
fi
if ! command -v "$WP_CODEBOX_BIN" >/dev/null 2>&1; then
    echo "Missing WP Codebox executable: ${WP_CODEBOX_BIN}" >&2
    exit 1
fi

repo="${WORKDIR}/monorepo"
component="${repo}/plugins/component"
dependency="${repo}/plugins/runtime-dependency"
mkdir -p "${component}/tests" "$dependency"
git -C "$repo" init -q
printf '/plugins/*/vendor/\n' > "${repo}/.gitignore"
cat > "${component}/tests/streams-smoke.php" <<'PHP'
<?php

if ( 'stream' !== get_resource_type( STDIN ) ) {
	exit( 1 );
}
if ( false === fwrite( STDERR, "standard error is writable\n" ) ) {
	exit( 1 );
}
fwrite( STDOUT, "standard streams smoke passed\n" );
PHP
php "${component}/tests/streams-smoke.php" > "${WORKDIR}/cli.out"
cat > "${component}/tests/runtime-contract-smoke.php" <<'PHP'
<?php

$wp_path = getenv( 'WP_PATH' );
$roots   = json_decode( getenv( 'HOMEBOY_WORDPRESS_DEPENDENCY_ROOTS_JSON' ), true );

if ( '/wordpress' !== $wp_path || ! is_dir( $wp_path ) || ! function_exists( 'wp_json_encode' ) ) {

	fwrite( STDERR, "Booted WordPress root is unavailable.\n" );
	exit( 1 );
}
if ( ! is_array( $roots ) || '/wordpress/wp-content/plugins/runtime-dependency' !== ( $roots['runtime-dependency'] ?? null ) ) {

	fwrite( STDERR, "Dependency root mapping is unavailable.\n" );
	exit( 1 );
}
if ( '/wordpress/wp-content/plugins/runtime-dependency' !== getenv( 'HOMEBOY_WORDPRESS_DEPENDENCY_LOWER_R_LOWER_U_LOWER_N_LOWER_T_LOWER_I_LOWER_M_LOWER_E_HYPHEN_LOWER_D_LOWER_E_LOWER_P_LOWER_E_LOWER_N_LOWER_D_LOWER_E_LOWER_N_LOWER_C_LOWER_Y_ROOT' ) ) {

	fwrite( STDERR, "Namespaced dependency root is unavailable.\n" );
	exit( 1 );
}

require_once $wp_path . '/wp-admin/includes/plugin.php';
$result = activate_plugin( 'runtime-dependency/runtime-dependency.php' );
if ( is_wp_error( $result ) || ! defined( 'HOMEBOY_RUNTIME_DEPENDENCY_LOADED' ) ) {

	fwrite( STDERR, "Mounted dependency file was not loaded.\n" );
	exit( 1 );
}

echo "runtime host smoke passed\n";
PHP
cat > "${dependency}/runtime-dependency.php" <<'PHP'
<?php
/**
 * Plugin Name: Runtime Dependency
 */

require_once __DIR__ . '/vendor/autoload.php';
PHP
printf '%s\n' '<?php define( "HOMEBOY_RUNTIME_DEPENDENCY_LOADED", true );' > "${dependency}/runtime-contract.php"
jq -n '{name: "fixture/runtime-dependency", autoload: {files: ["runtime-contract.php"]}}' > "${dependency}/composer.json"
git -C "$repo" add .
git -C "$repo" -c user.name=Fixture -c user.email=fixture@example.test commit -qm fixture

if ! HOMEBOY_WP_CODEBOX_PREPARED_DEPENDENCY_CACHE_DIR="${WORKDIR}/prepared" \
HOMEBOY_EXTENSION_PATH="$EXTENSION_PATH" \
HOMEBOY_COMPONENT_ID="component" \
HOMEBOY_COMPONENT_PATH="$component" \
HOMEBOY_RUNTIME_RESOLVE_CONTEXT="$RESOLVE_CONTEXT_HELPER" \
HOMEBOY_WP_CODEBOX_BIN="$WP_CODEBOX_BIN" \
HOMEBOY_WORDPRESS_HOST_SMOKE_FILES=$'tests/streams-smoke.php\ntests/runtime-contract-smoke.php' \
HOMEBOY_SETTINGS_JSON="$(jq -nc --arg path "$dependency" '{validation_dependencies: [{path: $path, plugin_slug: "runtime-dependency"}]}')" \
    bash "${SCRIPT_DIR}/test-runner-host-smoke-wp.sh" > "${WORKDIR}/run.out"; then
    sed 's/^/  /' "${WORKDIR}/run.out" >&2
    exit 1
fi

if ! grep -Fxqf "${WORKDIR}/cli.out" "${WORKDIR}/run.out"; then
    echo "Expected the same standard stream smoke output under CLI and Playground." >&2
    sed 's/^/  /' "${WORKDIR}/run.out" >&2
    exit 1
fi

if ! grep -Fq "runtime host smoke passed" "${WORKDIR}/run.out"; then
    echo "Expected the WordPress host smoke to read and use runtime mappings." >&2
    sed 's/^/  /' "${WORKDIR}/run.out" >&2
    exit 1
fi

grep -Fxq 'HOST_SMOKE_SUMMARY:passed=2 failed=0 skipped=0' "${WORKDIR}/run.out"
test ! -e "${dependency}/vendor"
echo "Real WordPress host-smoke runtime contract passed with a Composer-hydrated sibling"
