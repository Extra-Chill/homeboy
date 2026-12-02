#!/usr/bin/env bash

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

PROJECT_DIR="$TMP_DIR/project"
BIN_DIR="$TMP_DIR/bin"
mkdir -p "$PROJECT_DIR" "$BIN_DIR"

cat >"$PROJECT_DIR/composer.json" <<'JSON'
{
  "name": "extra-chill/fixture-wordpress-component",
  "require": {
    "php": ">=8.2",
    "composer/installers": "^2.3"
  },
  "require-dev": {
    "phpunit/phpunit": "^11.0"
  }
}
JSON
cat >"$PROJECT_DIR/package.json" <<'JSON'
{
  "name": "fixture-wordpress-component",
  "dependencies": {
    "@wordpress/scripts": "^30.0.0"
  },
  "devDependencies": {
    "eslint": "^9.0.0"
  }
}
JSON
cat >"$PROJECT_DIR/package-lock.json" <<'JSON'
{
  "name": "fixture-wordpress-component",
  "lockfileVersion": 3,
  "packages": {}
}
JSON

printf '/vendor/\n' >"$PROJECT_DIR/.gitignore"
git -C "$PROJECT_DIR" init -q
git -C "$PROJECT_DIR" add .gitignore composer.json package.json package-lock.json
git -C "$PROJECT_DIR" -c user.name=Fixture -c user.email=fixture@example.com commit -qm 'Lockless WordPress component'

cat >"$BIN_DIR/composer" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"${HOMEBOY_FAKE_COMPOSER_LOG:?}"
if [ -n "${HOMEBOY_FAKE_EXPECT_CACHE:-}" ]; then
    test "$COMPOSER_CACHE_DIR" = "$HOMEBOY_FAKE_EXPECT_CACHE"
fi
if [ ! -e composer.lock ]; then
    printf '%s\n' '{"packages":[]}' >composer.lock
fi
mkdir -p vendor
touch vendor/autoload.php
exit "${HOMEBOY_FAKE_COMPOSER_EXIT:-0}"
SH
cat >"$BIN_DIR/npm" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [ -n "${HOMEBOY_FAKE_EXPECT_CACHE:-}" ]; then
    test "$npm_config_cache" = "$HOMEBOY_WORDPRESS_DOWNLOAD_CACHE/npm"
fi
printf '%s\n' "$*" >>"${HOMEBOY_FAKE_NPM_LOG:?}"
exit 0
SH
chmod +x "$BIN_DIR/composer" "$BIN_DIR/npm"

export HOMEBOY_COMPONENT_PATH="$PROJECT_DIR"
export HOMEBOY_FAKE_COMPOSER_LOG="$TMP_DIR/composer.log"
export HOMEBOY_FAKE_NPM_LOG="$TMP_DIR/npm.log"
export PATH="$BIN_DIR:$PATH"

status_json="$("$ROOT_DIR/scripts/deps/deps-runner.sh" status)"
STATUS_JSON="$status_json" node <<'NODE'
const status = JSON.parse(process.env.STATUS_JSON);
if (status.package_manager !== 'wordpress') throw new Error(`expected wordpress provider, got ${status.package_manager}`);
if (!status.dependency_identities.includes('extra-chill/fixture-wordpress-component')) throw new Error('missing composer identity');
if (!status.dependency_identities.includes('fixture-wordpress-component')) throw new Error('missing package identity');
if (!status.packages.some((pkg) => pkg.name === 'composer/installers' && pkg.manifest_section === 'require')) throw new Error('missing composer dependency');
if (!status.packages.some((pkg) => pkg.name === '@wordpress/scripts' && pkg.manifest_section === 'dependencies')) throw new Error('missing npm dependency');
// Without a composer.lock there is no locked version to report.
if (status.packages.some((pkg) => pkg.locked_version !== undefined)) throw new Error('reported a locked version with no lockfile');
NODE

# Locked Composer versions are read from composer.lock, not vendor/, so a fresh
# checkout reports them without installing. A registry package keeps its
# recorded form (Packagist records v-prefixed tags as-is), the reference comes
# from source then dist, and a package absent from the lock reports none.
cat >"$PROJECT_DIR/composer.lock" <<'JSON'
{
  "packages": [
    {"name": "composer/installers", "version": "v2.3.0", "source": {"reference": "12fb2dfe5e16183de69e784a7b84046c43d97e8e"}},
    {"name": "acme/inline-archive", "version": "0.3.0", "dist": {"reference": "42849acef99480cdc5eb31bb8b58d1b77e0b9b1c"}}
  ],
  "packages-dev": [
    {"name": "phpunit/phpunit", "version": "11.5.2", "source": {"reference": "153d0531b9f7e883c5053160cad6dd5ac28140b3"}}
  ]
}
JSON
locked_json="$("$ROOT_DIR/scripts/deps/deps-runner.sh" status)"
LOCKED_JSON="$locked_json" node <<'NODE'
const status = JSON.parse(process.env.LOCKED_JSON);
const byName = Object.fromEntries(status.packages.map((pkg) => [pkg.name, pkg]));
const expect = (name, version, reference) => {
  const pkg = byName[name];
  if (!pkg) throw new Error(`missing ${name}`);
  if (pkg.locked_version !== version) throw new Error(`${name}: expected locked_version ${version}, got ${pkg.locked_version}`);
  if (pkg.locked_reference !== reference) throw new Error(`${name}: expected locked_reference ${reference}, got ${pkg.locked_reference}`);
};
expect('composer/installers', 'v2.3.0', '12fb2dfe5e16183de69e784a7b84046c43d97e8e');
expect('phpunit/phpunit', '11.5.2', '153d0531b9f7e883c5053160cad6dd5ac28140b3');
if (byName.php.locked_version !== undefined) throw new Error('platform requirement php must not report a locked version');
if (!status.lockfiles.includes('composer.lock')) throw new Error('composer.lock not listed');
NODE
mv "$PROJECT_DIR/composer.lock" "$TMP_DIR/existing.lock"

command_json="$("$ROOT_DIR/scripts/deps/deps-runner.sh" install-command)"
COMMAND_JSON="$command_json" ROOT_DIR="$ROOT_DIR" node <<'NODE'
const plan = JSON.parse(process.env.COMMAND_JSON);
const expected = ['bash', `${process.env.ROOT_DIR}/scripts/deps/deps-runner.sh`, 'install'];
if (JSON.stringify(plan.command) !== JSON.stringify(expected)) {
  throw new Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(plan.command)}`);
}
if (plan.cache_key_files || plan.outputs) throw new Error('lockless/mixed install must not be keyed');
if (plan.download_cache?.env !== 'HOMEBOY_WORDPRESS_DOWNLOAD_CACHE') throw new Error('missing download cache');
NODE

mkdir "$TMP_DIR/php-only"
cp "$PROJECT_DIR/composer.json" "$TMP_DIR/php-only/"
cp "$TMP_DIR/existing.lock" "$TMP_DIR/php-only/composer.lock"
command_json="$(env -u COMPOSER -u COMPOSER_VENDOR_DIR HOMEBOY_COMPONENT_PATH="$TMP_DIR/php-only" \
    "$ROOT_DIR/scripts/deps/deps-runner.sh" install-command)"
COMMAND_JSON="$command_json" node <<'NODE'
const plan = JSON.parse(process.env.COMMAND_JSON);
if (JSON.stringify(plan.cache_key_files) !== '["composer.json","composer.lock"]') throw new Error('missing Composer cache keys');
if (plan.outputs?.[0]?.path !== 'vendor' || plan.outputs[0].kind !== 'directory') throw new Error('missing vendor output');
NODE

assert_clean_worktree() {
    local changes
    changes="$(git -C "$PROJECT_DIR" status --porcelain --untracked-files=all)"
    if [ -n "$changes" ]; then
        printf 'expected a clean release worktree, got:\n%s\n' "$changes" >&2
        exit 1
    fi
}

# Mirror release preflight: hydrate through the deps provider, then check that
# the source is still clean even though Composer generated a lockfile.
assert_clean_worktree
"$ROOT_DIR/scripts/deps/deps-runner.sh" install >/dev/null
assert_clean_worktree
test ! -e "$PROJECT_DIR/composer.lock"
test -f "$PROJECT_DIR/vendor/autoload.php"
if [ "$(cat "$HOMEBOY_FAKE_COMPOSER_LOG")" != "install --no-interaction --prefer-dist" ]; then
    echo "expected composer install command" >&2
    exit 1
fi
if [ "$(cat "$HOMEBOY_FAKE_NPM_LOG")" != "ci --no-audit --no-fund" ]; then
    echo "expected npm ci command" >&2
    exit 1
fi

# Composer can write the lockfile before hitting an install failure. Keep its
# exit status and leave the source clean on that path too.
install_status=0
HOMEBOY_FAKE_COMPOSER_EXIT=42 "$ROOT_DIR/scripts/deps/deps-runner.sh" install >/dev/null || install_status=$?
test "$install_status" -eq 42
assert_clean_worktree
test ! -e "$PROJECT_DIR/composer.lock"

# Existing lockfiles belong to the component, even when untracked. Both tools
# use the declared persistent download cache unless the operator overrides it.
cp "$TMP_DIR/existing.lock" "$PROJECT_DIR/composer.lock"
env -u COMPOSER_CACHE_DIR -u npm_config_cache -u NPM_CONFIG_CACHE \
    HOMEBOY_WORDPRESS_DOWNLOAD_CACHE="$TMP_DIR/downloads" \
    HOMEBOY_FAKE_EXPECT_CACHE="$TMP_DIR/downloads/composer" \
    "$ROOT_DIR/scripts/deps/deps-runner.sh" install >/dev/null
cmp "$TMP_DIR/existing.lock" "$PROJECT_DIR/composer.lock"
git -C "$PROJECT_DIR" add composer.lock
git -C "$PROJECT_DIR" -c user.name=Fixture -c user.email=fixture@example.com commit -qm 'Track Composer lockfile'
"$ROOT_DIR/scripts/deps/deps-runner.sh" install >/dev/null
cmp "$TMP_DIR/existing.lock" "$PROJECT_DIR/composer.lock"
assert_clean_worktree

node <<'NODE'
const fs = require('fs');
const manifest = JSON.parse(fs.readFileSync('wordpress.json', 'utf8'));
if (manifest.deps?.extension_script !== 'scripts/deps/deps-runner.sh') {
  throw new Error('wordpress manifest does not declare deps.extension_script');
}
// CI keeps the package-manager download stores (not node_modules/vendor) in a
// rolling cache, so cold dependency hydration (e.g. deploy --ref) reuses
// downloads across runs even for components outside the action's component.
const cache = manifest.ci?.cache;
if (!cache || cache.rolling !== true) throw new Error('wordpress manifest must declare a rolling ci.cache');
if ((cache.key_files || []).length !== 0) throw new Error('rolling download cache must not depend on one component lockfile');
const byPath = Object.fromEntries((cache.paths || []).map((entry) => [entry.path, entry]));
if (byPath['.npm/_cacache']?.root !== 'home') throw new Error('npm download store missing from ci.cache');
if (byPath['.cache/composer']?.root !== 'home' || byPath['.cache/composer']?.env !== 'COMPOSER_CACHE_DIR') {
  throw new Error('composer download store must be cached and pinned through COMPOSER_CACHE_DIR');
}
if (cache.paths.some((entry) => /(^|\/)(node_modules|vendor)(\/|$)/.test(entry.path))) {
  throw new Error('ci.cache must not cache installed trees');
}
NODE

echo "wordpress deps provider smoke passed"
