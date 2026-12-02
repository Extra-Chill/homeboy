#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
RUNNER="${ROOT_DIR}/scripts/test/test-runner-wp-codebox.sh"
TMPDIR="$(cd "$(mktemp -d)" && pwd -P)"
trap 'rm -rf "$TMPDIR"' EXIT

MONOREPO_DIR="${TMPDIR}/monorepo"
PLUGIN_DIR="${MONOREPO_DIR}/plugins/sample-plugin"
DEPENDENCY_DIR="${TMPDIR}/sample-dependency"
FAKE_BIN="${TMPDIR}/wp-codebox"
RESOLVE_CONTEXT_HELPER="${TMPDIR}/resolve-context-helper.sh"
CAPTURED_RECIPE="${TMPDIR}/recipe.json"
RUNNER_OUTPUT="${TMPDIR}/runner-output.txt"

mkdir -p "${PLUGIN_DIR}/tests" "$DEPENDENCY_DIR"
cat > "${PLUGIN_DIR}/sample-plugin.php" <<'PHP'
<?php
/**
 * Plugin Name: Sample Plugin
 */
PHP
cat > "${DEPENDENCY_DIR}/sample-dependency.php" <<'PHP'
<?php
/**
 * Plugin Name: Sample Dependency
 */
PHP
cat > "${PLUGIN_DIR}/tests/SampleTest.php" <<'PHP'
<?php

class SampleTest extends WP_UnitTestCase {
	public function test_sample(): void {
		$this->assertTrue( true );
	}
}
PHP

cat > "$FAKE_BIN" <<'JS'
#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');

const args = process.argv.slice(2);
const option = (name) => args[args.indexOf(name) + 1];

if (args[0] === '--version') {
	console.log('0.21.0');
	process.exit(0);
}
if (args.join(' ') === 'runtime descriptor --json') {
	console.log(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } }));
	process.exit(0);
}

if (args[0] === 'recipe' && args[1] === 'build' && args[2] === 'phpunit') {
	const options = JSON.parse(fs.readFileSync(option('--options'), 'utf8'));
	fs.writeFileSync(option('--output'), JSON.stringify({
		schema: 'wp-codebox/workspace-recipe/v1',
		inputs: { extra_plugins: options.extra_plugins },
	}));
	process.exit(0);
}

if (args[0] === 'recipe-run') {
	fs.copyFileSync(option('--recipe'), process.env.CAPTURED_RECIPE);
	const artifacts = option('--artifacts');
	const runtimeFiles = path.join(artifacts, 'runtime-fixture', 'files');
	fs.mkdirSync(runtimeFiles, { recursive: true });
	fs.writeFileSync(path.join(artifacts, 'latest-runtime.json'), JSON.stringify({ paths: { runtimeDirectory: 'runtime-fixture' } }));
	fs.writeFileSync(path.join(runtimeFiles, 'test-results.json'), JSON.stringify({
		schema: 'wp-codebox/test-results/v1', status: 'passed', summary: { total: 1, passed: 1, failed: 0, skipped: 0 },
	}));
	process.stdout.write('{"success":true,"executions":[{"stdout":"OK (1 test, 1 assertion)"}]}\n');
	process.exit(0);
}

process.exit(2);
JS
chmod +x "$FAKE_BIN"

cat > "$RESOLVE_CONTEXT_HELPER" <<'SH'
#!/usr/bin/env bash
homeboy_resolve_context() {
	PLUGIN_PATH="$HOMEBOY_COMPONENT_PATH"
	COMPONENT_ID="$HOMEBOY_COMPONENT_ID"
	EXTENSION_PATH="$HOMEBOY_EXTENSION_PATH"
}
SH
chmod +x "$RESOLVE_CONTEXT_HELPER"

git -C "$MONOREPO_DIR" init --quiet

if ! HOMEBOY_COMPONENT_ID="sample-plugin" \
HOMEBOY_COMPONENT_PATH="$PLUGIN_DIR" \
HOMEBOY_PROJECT_PATH="$PLUGIN_DIR" \
HOMEBOY_EXTENSION_PATH="$ROOT_DIR" \
HOMEBOY_CORE_DIR="$(cd "$ROOT_DIR/../.." && pwd)" \
HOMEBOY_RUNTIME_RESOLVE_CONTEXT="$RESOLVE_CONTEXT_HELPER" \
HOMEBOY_RUNTIME_RUNNER_STEPS="${TMPDIR}/missing-runner-steps.sh" \
HOMEBOY_WP_CODEBOX_BIN="$FAKE_BIN" \
HOMEBOY_WORDPRESS_DEPENDENCY_PATHS="$DEPENDENCY_DIR" \
CAPTURED_RECIPE="$CAPTURED_RECIPE" \
HOMEBOY_SETTINGS_JSON='{}' \
HOMEBOY_WP_CODEBOX_ARTIFACTS_DIR="${TMPDIR}/artifacts" \
bash "$RUNNER" >"$RUNNER_OUTPUT" 2>&1; then
    cat "$RUNNER_OUTPUT" >&2
    exit 1
fi

node - "$CAPTURED_RECIPE" "$MONOREPO_DIR" "$DEPENDENCY_DIR" <<'NODE'
const assert = require('node:assert/strict');
const fs = require('node:fs');

const recipe = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
const monorepo = process.argv[3];
const dependency = process.argv[4];

assert.deepEqual(recipe.inputs.extra_plugins, [
	{
		source: dependency,
		slug: 'sample-dependency',
		composer: 'install',
		activate: true,
	},
	{
		source: monorepo,
		sourceSubpath: 'plugins/sample-plugin',
		sourceRoot: monorepo,
		slug: 'sample-plugin',
		activate: true,
	},
]);
NODE

echo "WP Codebox PHPUnit source-root recipe smoke passed"
