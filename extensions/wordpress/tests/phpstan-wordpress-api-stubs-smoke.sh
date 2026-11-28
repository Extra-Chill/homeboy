#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PHPSTAN_RUNNER="${ROOT_DIR}/scripts/lint/phpstan-runner.sh"
TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

COMPONENT_DIR="${TMPDIR}/component"
OUTPUT_FILE="${TMPDIR}/phpstan-output.txt"
RESOLVE_CONTEXT_HELPER="${TMPDIR}/resolve-context.sh"
SIDECAR_WRITER_HELPER="${TMPDIR}/sidecar-writer.sh"

mkdir -p "${COMPONENT_DIR}/inc"

# Supply the runtime helpers normally injected by Homeboy so this smoke can
# run in a standalone extension worktree. It checks stdout, not sidecars.
cat > "$RESOLVE_CONTEXT_HELPER" <<'SH'
homeboy_resolve_context() {
    EXTENSION_PATH="$HOMEBOY_EXTENSION_PATH"
    COMPONENT_PATH="$HOMEBOY_COMPONENT_PATH"
    PLUGIN_PATH="$HOMEBOY_COMPONENT_PATH"
    COMPONENT_ID="$HOMEBOY_COMPONENT_ID"
}
SH

cat > "$SIDECAR_WRITER_HELPER" <<'SH'
homeboy_sidecar_merge_json_array() {
    return 0
}
SH

run_phpstan() {
    HOMEBOY_EXTENSION_PATH="$ROOT_DIR" \
    HOMEBOY_COMPONENT_PATH="$COMPONENT_DIR" \
    HOMEBOY_COMPONENT_ID="phpstan-wordpress-api-stubs" \
    HOMEBOY_RUNTIME_RESOLVE_CONTEXT="$RESOLVE_CONTEXT_HELPER" \
    HOMEBOY_RUNTIME_SIDECAR_WRITER="$SIDECAR_WRITER_HELPER" \
    HOMEBOY_SUMMARY_MODE=1 \
    HOMEBOY_PHPSTAN_THREADS=1 \
    "$PHPSTAN_RUNNER" >"$OUTPUT_FILE" 2>&1
}

cat > "${COMPONENT_DIR}/inc/issue-375.php" <<'PHP'
<?php

if ( ! defined( 'ABSPATH' ) ) {
	exit;
}

function homeboy_issue_375_filter_callback( $value, WP_Post $post ) {
	return $value;
}

class Homeboy_Issue_Abspath_Guard {
	private string $value;

	public function __construct( string $value ) {
		$this->value = $value;
	}

	public function value(): string {
		return $this->value;
	}
}

function homeboy_issue_375_action_callback( WP_Post $post, array $context ): void {
	new WP_Post( (object) array( 'ID' => 123 ) );
	$guard = new Homeboy_Issue_Abspath_Guard( 'loaded' );

	WP_CLI::log( 'Inspecting ' . $post->post_type );
	WP_CLI::log( 'Guard: ' . $guard->value() );
	WP_CLI::success( 'Post excerpt: ' . $post->post_excerpt );
	WP_CLI::warning( 'Modified at ' . $post->post_modified_gmt );

	apply_filters( 'homeboy_issue_375_filter', $post->post_title, $post, array( 'source' => 'smoke' ) );
	add_filter( 'homeboy_issue_375_filter', 'homeboy_issue_375_filter_callback', 10, 2 );
	add_action( 'homeboy_issue_375_action', 'homeboy_issue_375_action_callback', 10, 2 );
	remove_filter( 'homeboy_issue_375_filter', 'homeboy_issue_375_filter_callback', 10 );

	current_user_can( 'edit_post', $post->ID );
	wp_json_encode( array( 'post_type' => $post->post_type ) );
	get_post();
}

// Regression guard for issue #393 — host-smoke files in the same component
// must not shadow real WP signatures. Calling get_post_types() with the
// canonical 2-arg shape `(array, string)` should pass PHPStan even when a
// `function_exists`-guarded shim with a narrower arity sits beside it.
function homeboy_issue_393_caller(): array {
	$post_types = get_post_types(
		array(
			'public'              => true,
			'exclude_from_search' => false,
		),
		'names'
	);
	return array_values( $post_types );
}

function homeboy_runtime_request_guard(): bool {
	if ( defined( 'XMLRPC_REQUEST' ) && XMLRPC_REQUEST ) {
		return true;
	}

	return defined( 'REST_REQUEST' ) && REST_REQUEST;
}
PHP

# Fake host-smoke stub that historically shadowed wordpress-stubs.php through
# `bootstrapFiles:` precedence and produced false `arguments.count` errors.
# The runtime config now pulls wordpress-stubs into `scanFiles:` so the real
# 3-arg WP signature wins regardless of this redefinition. See issue #393.
mkdir -p "${COMPONENT_DIR}/tests"
cat > "${COMPONENT_DIR}/tests/issue-393-host-smoke.php" <<'PHP'
<?php

if ( ! function_exists( 'get_post_types' ) ) {
	function get_post_types( $args = array() ) {
		return array();
	}
}
PHP

if [ ! -x "${ROOT_DIR}/vendor/bin/phpstan" ]; then
	echo "FAIL: PHPStan is not installed. Run composer install in ${ROOT_DIR}." >&2
	exit 1
fi

if ! run_phpstan; then
	echo "FAIL: representative WordPress/WP-CLI API calls should pass PHPStan" >&2
	cat "$OUTPUT_FILE" >&2
	exit 1
fi

if grep -E 'staticMethod\.resultUnused|arguments\.count|property\.notFound|return\.missing|property\.unused|constructor\.unusedParameter' "$OUTPUT_FILE" >/dev/null; then
	echo "FAIL: representative false-positive identifiers are still present" >&2
	cat "$OUTPUT_FILE" >&2
	exit 1
fi

cat > "${COMPONENT_DIR}/inc/abspath-body-analysis.php" <<'PHP'
<?php

if ( ! defined( 'ABSPATH' ) ) {
	exit;
}

class Homeboy_Issue_Abspath_Body_Analysis {
	public function length(): int {
		return strlen( array( 'not-a-string' ) );
	}
}
PHP

if run_phpstan; then
	echo "FAIL: ABSPATH-guarded method body should still be analyzed" >&2
	cat "$OUTPUT_FILE" >&2
	exit 1
fi

if ! grep -E 'abspath-body-analysis\.php:[0-9]+' "$OUTPUT_FILE" >/dev/null || ! grep -F 'argument.type' "$OUTPUT_FILE" >/dev/null; then
	echo "FAIL: expected real method-body argument.type finding was not reported" >&2
	cat "$OUTPUT_FILE" >&2
	exit 1
fi

if grep -E 'return\.missing|property\.unused|constructor\.unusedParameter' "$OUTPUT_FILE" >/dev/null; then
	echo "FAIL: ABSPATH guard still produces unreachable-body false positives" >&2
	cat "$OUTPUT_FILE" >&2
	exit 1
fi

echo "PHPStan WordPress API stubs smoke passed"
