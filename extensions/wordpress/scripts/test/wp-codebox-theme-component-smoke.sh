#!/usr/bin/env bash
set -euo pipefail

# A theme under test runs as a theme (Extra-Chill/homeboy#17163): WP Codebox gets
# `componentType: "theme"` with themes/ paths, and the theme is never also a
# recipe plugin. A plugin's recipe options must not change.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUNNER="${SCRIPT_DIR}/test-runner-wp-codebox.sh"
ROOT="$(mktemp -d)"
trap 'rm -rf "$ROOT"' EXIT

THEME="${ROOT}/sample-theme"
MONOREPO="${ROOT}/monorepo"
PLUGIN="${ROOT}/sample-plugin"
DEPENDENCY="${ROOT}/dep-plugin"
PARENT="${ROOT}/parent-theme"
FAKE="${ROOT}/wp-codebox.cjs"
THEMES=/wordpress/wp-content/themes
PLUGINS=/wordpress/wp-content/plugins

mkdir -p "${THEME}/tests/unit" "${THEME}/harness" "$DEPENDENCY" "$PARENT" "${PLUGIN}/tests/unit" "${MONOREPO}/themes"
printf '/*\nTheme Name: Sample Theme\nTemplate: parent-theme\n*/\n' > "${THEME}/style.css"
printf '<?php\n' > "${THEME}/functions.php"
printf '<?php\nclass FirstTest extends WP_UnitTestCase {}\n' > "${THEME}/tests/unit/FirstTest.php"
cp "${THEME}/tests/unit/FirstTest.php" "${PLUGIN}/tests/unit/FirstTest.php"
printf '<phpunit><testsuites><testsuite name="unit"><directory>tests/unit</directory></testsuite></testsuites></phpunit>\n' > "${THEME}/unit.xml"
cp "${THEME}/unit.xml" "${THEME}/second.xml"
printf '<?php\n/* Plugin Name: Dependency */\n' > "${DEPENDENCY}/dep-plugin.php"
printf '<?php\n/* Plugin Name: Sample Plugin */\n' > "${PLUGIN}/sample-plugin.php"
# A stylesheet header does not turn a plugin into a theme.
printf '/*\nTheme Name: Not A Theme\n*/\n' > "${PLUGIN}/style.css"
cp -R "$THEME" "${MONOREPO}/themes/sample-theme"

cat > "$FAKE" <<'NODE'
#!/usr/bin/env node
const fs = require('node:fs')
const path = require('node:path')
const args = process.argv.slice(2)
const value = (name) => args[args.indexOf(name) + 1]
if (args.includes('--version')) { process.stdout.write('0.62.3'); process.exit(0) }
if (args.join(' ') === 'runtime descriptor --json') {
  process.stdout.write(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } }))
  process.exit(0)
}
if (args.join(' ') === 'commands --json') {
  fs.writeFileSync(path.join(process.env.CAPTURE, 'commands-probed'), '')
  if (process.env.CATALOG === 'broken') { process.stderr.write('catalog exploded'); process.exit(3) }
  const acceptedArgs = [{ name: 'plugin-slug' }, ...(process.env.CATALOG === 'old' ? [] : [{ name: 'component-type' }])]
  process.stdout.write(JSON.stringify({ schema: 'wp-codebox/command-catalog/v1', commands: [{ id: 'wordpress.phpunit', acceptedArgs }] }))
  process.exit(0)
}
if (args[0] === 'recipe' && args[1] === 'build') {
  const options = JSON.parse(fs.readFileSync(value('--options'), 'utf8'))
  const index = fs.readdirSync(process.env.CAPTURE).filter((name) => name.startsWith('options-')).length
  fs.writeFileSync(path.join(process.env.CAPTURE, `options-${index}.json`), JSON.stringify(options))
  const generated = (options.mounts || []).find((mount) => mount.target === options.phpunitXml)
  if (generated) { fs.copyFileSync(generated.source, path.join(process.env.CAPTURE, 'generated.xml')) }
  fs.writeFileSync(value('--output'), '{"schema":"wp-codebox/workspace-recipe/v1"}')
  process.exit(0)
}
if (process.env.HOMEBOY_WORDPRESS_PHPUNIT_DISCOVERY_ONLY === '1') {
  const stdout = JSON.stringify({ schema: 'wp-codebox/phpunit-discovery/v1', plugin_slug: 'sample-theme', files: ['/wordpress/wp-content/themes/sample-theme/tests/unit/FirstTest.php'] })
  process.stdout.write(JSON.stringify({ success: true, executions: [{ command: 'wordpress.phpunit', stdout }] }))
  process.exit(0)
}
const total = process.env.STAGE_LOG === 'none-loaded' ? 0 : 1
const runtime = path.join(value('--artifacts'), 'runtime-fixture')
fs.mkdirSync(path.join(runtime, 'files', 'phpunit'), { recursive: true })
fs.writeFileSync(path.join(value('--artifacts'), 'latest-runtime.json'), JSON.stringify({ paths: { runtimeDirectory: 'runtime-fixture' } }))
fs.writeFileSync(path.join(runtime, 'files', 'phpunit', '.pg-test-result.txt'), [
  'PLUGIN_ACTIVATE_OK dep-plugin/dep-plugin.php stage=activation',
  ...(total ? ['THEME_LOAD sample-theme template=parent-theme'] : []),
  '',
].join('\n'))
fs.writeFileSync(path.join(runtime, 'files', 'test-results.json'), JSON.stringify({ schema: 'wp-codebox/test-results/v1', status: total ? 'passed' : 'skipped', summary: { total, passed: total, failed: 0, skipped: 0 } }))
process.stdout.write(JSON.stringify({ success: true, executions: [{ command: 'wordpress.phpunit', exitCode: 0, stdout: total ? 'OK (1 test, 1 assertion)\n' : '' }] }))
NODE
chmod +x "$FAKE"

fail() { printf 'FAIL: %s\n%s\n' "$1" "${output:-}" >&2; exit 1; }

# run <name> <component> <settings> [VAR=value...]; sets output, status, CAPTURE_DIR.
run() {
    local name="$1" component="$2" settings="$3"
    shift 3
    CAPTURE_DIR="${ROOT}/capture-${name}"
    mkdir -p "$CAPTURE_DIR"
    status=0
    output="$(env CAPTURE="$CAPTURE_DIR" \
        HOMEBOY_WP_CODEBOX_BIN="$FAKE" \
        HOMEBOY_COMPONENT_PATH="$component" \
        HOMEBOY_COMPONENT_ID="$(basename "$component")" \
        COMPONENT_ID="$(basename "$component")" \
        HOMEBOY_WORDPRESS_DEPENDENCY_PATHS="$DEPENDENCY" \
        HOMEBOY_WP_CODEBOX_ARTIFACTS_DIR="${CAPTURE_DIR}/artifacts" \
        HOMEBOY_SETTINGS_JSON="$settings" \
        "$@" bash "$RUNNER" 2>&1)" || status=$?
}

# check <description> <jq filter> [file]: the filter must be true.
check() {
    jq -e --arg root "$ROOT" --arg themes "$THEMES" --arg plugins "$PLUGINS" "$2" "${3:-${CAPTURE_DIR}/options-0.json}" >/dev/null \
        || fail "$1: $(cat "${3:-${CAPTURE_DIR}/options-0.json}")"
}

# Managed theme: generated default suite, changed scope, dependency, extra
# plugin, parent theme mount and multisite.
managed_settings="$(jq -nc --arg parent "$PARENT" --arg target "${THEMES}/parent-theme" '{
    wp_codebox_phpunit_bootstrap_mode: "managed", wp_codebox_multisite: true,
    wp_codebox_extra_plugins: [{source: "harness", slug: "my-harness", loadAs: "mu-plugin"}],
    wp_codebox_phpunit_mounts: [{source: $parent, target: $target}]}')"
run managed "$THEME" "$managed_settings" HOMEBOY_CHANGED_TEST_FILES=tests/unit/FirstTest.php
[ "$status" -eq 0 ] || fail "managed theme run failed"
[[ "$output" == *"  Theme: sample-theme (${THEME})"* ]] || fail "missing theme banner"
check "theme options" '.componentType == "theme" and .pluginSlug == "sample-theme" and .pluginSource == "\($root)/sample-theme" and .multisite == true'
check "theme paths" '.cwd == "\($themes)/sample-theme" and .testRoot == "\($themes)/sample-theme/tests"'
check "changed scope" '.changedTestFiles == ["\($themes)/sample-theme/tests/unit/FirstTest.php"]'
check "only plugins in extra_plugins" '[.extra_plugins[].slug] == ["dep-plugin", "my-harness"] and .extra_plugins[0].activate'
check "only plugins in dependencyMounts" '.dependencyMounts == ["\($plugins)/my-harness", "\($plugins)/dep-plugin"]'
check "parent theme mount" 'any(.mounts[]; .target == "\($themes)/parent-theme" and .source == "\($root)/parent-theme")'
# The theme mount is read-write, so nothing may be mounted inside it.
check "no mount inside the theme" 'all(.mounts[]; .target | startswith("\($themes)/sample-theme") | not)'
grep -qF "<directory suffix=\"Test.php\">${THEMES}/sample-theme/tests</directory>" "${CAPTURE_DIR}/generated.xml" || fail "generated default suite must name the theme tests"
diagnosis="$(find "${CAPTURE_DIR}/artifacts" -name phpunit-execution-diagnosis.json)"
check "activation evidence" '.activation | .target_load_mode == "theme_activation" and .target.activated and (.validation_dependencies | all(.activated)) and [.order[].slug] == ["dep-plugin", "sample-theme"]' "$diagnosis"
check "THEME_LOAD marker" 'any(.stage_markers[]; startswith("THEME_LOAD "))' "$diagnosis"

# A theme that never loaded is named as such.
run not-loaded "$THEME" "$managed_settings" STAGE_LOG=none-loaded
[[ "$output" == *"PHPUNIT_ZERO_TESTS cause=target_component_not_mounted"*"never loaded the theme under review (sample-theme)"* ]] || fail "missing theme mount diagnosis"

# Every declared suite is built for the theme.
run suites "$THEME" '{"wp_codebox_phpunit_suites":[{"name":"one","config":"unit.xml"},{"name":"two","config":"second.xml"}]}'
[ "$status" -eq 0 ] || fail "multi-suite theme run failed"
check "second suite" '.componentType == "theme" and .phpunitXml == "second.xml" and .cwd == "\($themes)/sample-theme" and [.extra_plugins[].slug] == ["dep-plugin"] and .dependencyMounts == ["\($plugins)/dep-plugin"]' "${CAPTURE_DIR}/options-1.json"

# Project bootstrap only mounts the theme.
run project "$THEME" '{"wp_codebox_phpunit_bootstrap_mode":"project","wp_codebox_phpunit_config":"unit.xml"}'
check "project mode" '.componentType == "theme" and .bootstrapMode == "project" and has("dependencyMounts") == false and [.extra_plugins[].slug] == ["dep-plugin"]'
check "project load mode" '.activation | .target_load_mode == "project_bootstrap" and [.order[].slug] == ["dep-plugin"]' "$(find "${CAPTURE_DIR}/artifacts" -name wp-codebox-phpunit-provenance.json)"

# The theme sits under a monorepo source root.
run subpath "${MONOREPO}" "$(jq -nc --arg root "$MONOREPO" '{wp_codebox_source_root: $root, wp_codebox_source_subpath: "themes/sample-theme"}')" \
    HOMEBOY_COMPONENT_ID=sample-theme HOMEBOY_CHANGED_TEST_FILES=themes/sample-theme/tests/unit/FirstTest.php
[ "$status" -eq 0 ] || fail "subpath theme run failed"
check "source subpath" '.componentType == "theme" and .pluginSource == "\($root)/monorepo/themes/sample-theme" and .changedTestFiles == ["\($themes)/sample-theme/tests/unit/FirstTest.php"]'

# Discovery lists the theme's files.
run discovery "$THEME" '{}' HOMEBOY_WORDPRESS_PHPUNIT_DISCOVERY_ONLY=1
[ "$status" -eq 0 ] || fail "theme discovery failed"
check "discovery options" '.componentType == "theme" and .discoveryOnly and .testRoot == "\($themes)/sample-theme/tests" and has("extra_plugins") == false'

# WP Codebox without the option, or without a readable catalog, never builds a recipe.
run old "$THEME" '{}' CATALOG=old
[ "$status" -ne 0 ] && [[ "$output" == *"WP_CODEBOX_THEME_UNSUPPORTED: 'sample-theme'"*"WP Codebox 0.62.3"*"need WP Codebox 0.64.0 or newer"* ]] || fail "old WP Codebox must be refused clearly"
[ ! -e "${CAPTURE_DIR}/options-0.json" ] || fail "old WP Codebox must not build a recipe"
run broken "$THEME" '{}' CATALOG=broken
[ "$status" -ne 0 ] && [[ "$output" == *"WP_CODEBOX_THEME_SUPPORT_UNKNOWN"*"catalog exploded"* ]] || fail "unreadable catalog must be reported"

# Plugin recipe options are pinned whole, on a WP Codebox without theme support.
run plugin "$PLUGIN" '{"wp_codebox_phpunit_bootstrap_mode":"managed"}' CATALOG=old HOMEBOY_CHANGED_TEST_FILES=tests/unit/FirstTest.php
[ "$status" -eq 0 ] || fail "plugin run failed"
[ ! -e "${CAPTURE_DIR}/commands-probed" ] || fail "a plugin run must not probe theme support"
check "plugin options" 'del(.mounts) == {
    pluginSlug: "sample-plugin",
    extra_plugins: [
        {source: "\($root)/dep-plugin", slug: "dep-plugin", composer: "install", activate: true},
        {source: "\($root)/sample-plugin", slug: "sample-plugin", activate: true}],
    dependencyMounts: ["\($plugins)/dep-plugin", "\($plugins)/sample-plugin"],
    changedTestFiles: ["\($plugins)/sample-plugin/tests/unit/FirstTest.php"],
    discoveryOnly: false,
    testRoot: "\($plugins)/sample-plugin/tests",
    phpunitXml: "\($plugins)/sample-plugin/wp-codebox-managed-phpunit-default.xml",
    cwd: "\($plugins)/sample-plugin",
    bootstrapMode: "managed", multisite: false, hostProcess: "shell",
    preloadFiles: ["/wp-codebox-wp-cli-bootstrap.php"],
    autoloadFile: "/wp-codebox-vendor/autoload.php"}'
grep -qF '<directory suffix="Test.php">tests</directory>' "${CAPTURE_DIR}/generated.xml" || fail "plugin default suite changed"

echo "WP Codebox theme component smoke passed"
