#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export HOMEBOY_COMPONENT_PATH="$work/plugin" HOMEBOY_COMPONENT_ID=sample
export HOMEBOY_TEST_DISCOVERY_CACHE_DIR="$work/cache"
export HOMEBOY_WP_CODEBOX_COMMAND_JSON
HOMEBOY_WP_CODEBOX_COMMAND_JSON=$(jq -cn --arg stub "$work/plugin/wp-codebox.cjs" '["node", $stub]')
export HOMEBOY_SETTINGS_JSON='{"wp_codebox_phpunit_bootstrap_mode":"managed","wp_codebox_phpunit_config":"/wordpress/wp-content/plugins/sample/phpunit.sqlite.xml.dist"}'
settings=$HOMEBOY_SETTINGS_JSON
export FIXTURE="$work"
mkdir -p "$work/plugin/tests" "$work/plugin/spec" "$work/cache" "$work/home-a" "$work/home-b"
config="$work/plugin/phpunit.sqlite.xml.dist"
suite='<testsuites><testsuite name="unit"><directory>spec</directory></testsuite></testsuites>'
printf '<phpunit>%s</phpunit>\n' "$suite" > "$config"
printf '<?php // Plugin Name: Sample\n' > "$work/plugin/sample.php"
printf '<?php\n' > "$work/plugin/spec/AlphaTest.php"
printf '0\n' > "$work/calls"
printf '0\n' > "$work/builds"
printf '0.64.1\n' > "$work/version"

cat > "$work/plugin/wp-codebox.cjs" <<'NODE'
const fs = require('node:fs');
const args = process.argv.slice(2);
const fixture = process.env.FIXTURE;
if (args[0] === '--version') {
  process.stdout.write(fs.readFileSync(`${fixture}/version`));
} else if (args.join(' ') === 'runtime descriptor --json') {
  console.log(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } }));
} else if (args.slice(0, 3).join(' ') === 'recipe build phpunit') {
  const countPath = `${fixture}/builds`;
  fs.writeFileSync(countPath, `${Number(fs.readFileSync(countPath)) + 1}\n`);
  fs.copyFileSync(args[args.indexOf('--options') + 1], args[args.indexOf('--output') + 1]);
} else if (args[0] === 'recipe-run') {
  const countPath = `${fixture}/calls`;
  fs.writeFileSync(countPath, `${Number(fs.readFileSync(countPath)) + 1}\n`);
  if (fs.existsSync(`${fixture}/fail`)) {
    console.error('fixture discovery failure');
    process.exit(7);
  }
  const options = JSON.parse(fs.readFileSync(args[args.indexOf('--recipe') + 1], 'utf8'));
  if (!options.discoveryOnly || options.phpunitXml !== '/wordpress/wp-content/plugins/sample/phpunit.sqlite.xml.dist') process.exit(97);
  const files = fs.readdirSync(`${options.extra_plugins[0].source}/spec`).sort().map((name) => `/wordpress/wp-content/plugins/sample/spec/${name}`);
  const stdout = JSON.stringify({ schema: 'wp-codebox/phpunit-discovery/v1', plugin_slug: 'sample', files });
  console.log(JSON.stringify({ success: true, executions: [{ command: 'wordpress.phpunit', exitCode: 0, stdout }] }));
} else {
  process.exit(98);
}
NODE

invoke() {
    HOMEBOY_WORDPRESS_PHPUNIT_DISCOVERY_ONLY=1 node "$script_dir/wp-codebox-phpunit-adapter.mjs" > "$work/result" 2> "$work/log"
}

expect() {
    if ! invoke; then
        cat "$work/log" >&2
        return 1
    fi
    test "$(< "$work/calls")" = "$2"
    test "$(< "$work/builds")" = "$2"
    grep -qx "WP Codebox PHPUnit discovery: $1" "$work/log"
    jq -e --argjson names "$3" '[.files[] | split("/") | last] == $names' "$work/result" >/dev/null
}

export HOME="$work/home-a"
expect computed 1 '["AlphaTest.php"]'
export HOME="$work/home-b"
expect reused 1 '["AlphaTest.php"]'
cp -R "$work/plugin" "$work/gate-copy"
ln -s "$work/gate-copy/wp-codebox.cjs" "$HOME/wp-codebox.cjs"
HOMEBOY_COMPONENT_PATH="$work/gate-copy" \
    HOMEBOY_WP_CODEBOX_COMMAND_JSON=$(jq -cn --arg stub "$HOME/wp-codebox.cjs" '["node", $stub]') \
    HOMEBOY_SETTINGS_JSON=$(jq -c --arg source "$work/gate-copy" '.wp_codebox_source_root = $source' <<< "$settings") \
    expect reused 1 '["AlphaTest.php"]'
printf '// body edit\n' >> "$work/plugin/spec/AlphaTest.php"
expect reused 1 '["AlphaTest.php"]'
printf '<?php\n' > "$work/plugin/spec/BetaTest.php"
expect computed 2 '["AlphaTest.php","BetaTest.php"]'
mv "$work/plugin/spec/BetaTest.php" "$work/plugin/spec/GammaTest.php"
expect computed 3 '["AlphaTest.php","GammaTest.php"]'
rm "$work/plugin/spec/AlphaTest.php"
expect computed 4 '["GammaTest.php"]'
printf '<!-- config edit -->\n' >> "$config"
expect computed 5 '["GammaTest.php"]'
printf '0.64.2\n' > "$work/version"
expect computed 6 '["GammaTest.php"]'

for entry in "$work/cache/"*.json; do
    printf '{damaged' > "$entry"
done
expect computed 7 '["GammaTest.php"]'
expect reused 7 '["GammaTest.php"]'

printf '<!-- failing input -->\n' >> "$config"
touch "$work/fail"
if invoke; then
    echo 'expected canonical discovery failure' >&2
    exit 1
fi
grep -q 'WP Codebox PHPUnit discovery failed with exit 7' "$work/log"
test "$(< "$work/calls")" = 8
rm "$work/fail"
expect computed 9 '["GammaTest.php"]'
expect reused 9 '["GammaTest.php"]'

printf '<phpunit bootstrap="tests/bootstrap.php">%s<extensions/><listeners/></phpunit>\n' "$suite" > "$config"
expect computed 10 '["GammaTest.php"]'
expect reused 10 '["GammaTest.php"]'
HOMEBOY_SETTINGS_JSON=$(jq -c --arg source "$work/plugin" '. + {
    wp_codebox_phpunit_bootstrap_mode: "project",
    wp_codebox_phpunit_preload_files: ["/opt/preload.php"],
    wp_codebox_extra_plugins: [{source: $source, slug: "other"}],
    wp_config_defines: {WP_DEBUG: true}
}' <<< "$settings") expect reused 10 '["GammaTest.php"]'

with_mount() {
    jq -c --arg source "$work/plugin/spec" --arg target "$1" \
        '.wp_codebox_phpunit_mounts = [{source: $source, target: $target}]' <<< "$settings"
}
HOMEBOY_SETTINGS_JSON=$(with_mount /wordpress/wp-content/plugins/sample-other) expect reused 10 '["GammaTest.php"]'
HOMEBOY_SETTINGS_JSON=$(with_mount /wordpress/wp-content/plugins/sample/spec) expect computed 11 '["GammaTest.php"]'
HOMEBOY_SETTINGS_JSON=$(with_mount /wordpress/wp-content/plugins/sample/spec) expect computed 12 '["GammaTest.php"]'
HOMEBOY_SETTINGS_JSON=$(with_mount /wordpress/wp-content/plugins) expect computed 13 '["GammaTest.php"]'

HOMEBOY_TEST_DISCOVERY_CACHE_DIR="$work/no-such-cache" expect computed 14 '["GammaTest.php"]'
HOMEBOY_SETTINGS_JSON=$(jq -c '.wordpress_runtime_version = "7.0"' <<< "$settings")
expect computed 15 '["GammaTest.php"]'
expect reused 15 '["GammaTest.php"]'
HOMEBOY_SETTINGS_JSON=$(jq -c '.wordpress_runtime_php_version = "8.3"' <<< "$HOMEBOY_SETTINGS_JSON")
expect computed 16 '["GammaTest.php"]'
echo 'PHPUnit discovery reuse smoke passed'
