#!/usr/bin/env bash

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

PROJECT_DIR="$TMP_DIR/project"
BIN_DIR="$TMP_DIR/bin"
mkdir -p "$PROJECT_DIR" "$BIN_DIR"

cat >"$PROJECT_DIR/package.json" <<'JSON'
{
  "name": "fixture-node-project",
  "dependencies": {
    "left-pad": "1.3.0"
  },
  "devDependencies": {
    "vitest": "1.0.0"
  }
}
JSON
cat >"$PROJECT_DIR/package-lock.json" <<'JSON'
{
  "name": "fixture-node-project",
  "lockfileVersion": 3,
  "packages": {}
}
JSON

cat >"$BIN_DIR/npm" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"${HOMEBOY_FAKE_NPM_LOG:?}"
exit 0
SH
chmod +x "$BIN_DIR/npm"

export HOMEBOY_COMPONENT_PATH="$PROJECT_DIR"
export HOMEBOY_EXTENSION_PATH="$ROOT_DIR/nodejs"
export HOMEBOY_DEPENDENCY_ADAPTERS_PATH="$ROOT_DIR/dependency-adapters/examples"
export HOMEBOY_FAKE_NPM_LOG="$TMP_DIR/npm.log"
export PATH="$BIN_DIR:$PATH"

status_json="$("$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" status)"
STATUS_JSON="$status_json" node <<'NODE'
const status = JSON.parse(process.env.STATUS_JSON);
if (status.package_manager !== 'npm') throw new Error(`expected npm, got ${status.package_manager}`);
if (!status.dependency_identities.includes('fixture-node-project')) throw new Error('missing package identity');
if (!status.packages.some((pkg) => pkg.name === 'left-pad' && pkg.manifest_section === 'dependencies')) throw new Error('missing dependency package');
if (!status.packages.some((pkg) => pkg.name === 'vitest' && pkg.manifest_section === 'devDependencies')) throw new Error('missing dev dependency package');
NODE

command_json="$("$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" install-command)"
COMMAND_JSON="$command_json" RUNNER="$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" node <<'NODE'
const plan = JSON.parse(process.env.COMMAND_JSON);
// Hydration runs the deps runner so post-install hooks (local workspace deps) apply.
if (JSON.stringify(plan.command) !== JSON.stringify(['bash', process.env.RUNNER, 'install'])) {
  throw new Error(`expected deps-runner install plan, got ${JSON.stringify(plan.command)}`);
}
NODE

"$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" install >/dev/null
if [ "$(cat "$HOMEBOY_FAKE_NPM_LOG")" != "ci --no-audit --no-fund" ]; then
    echo "expected install to run npm ci" >&2
    exit 1
fi

rm "$PROJECT_DIR/package-lock.json"
cat >"$PROJECT_DIR/npm-shrinkwrap.json" <<'JSON'
{
  "name": "fixture-node-project",
  "lockfileVersion": 3,
  "packages": {}
}
JSON
command_json="$("$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" install-command)"
COMMAND_JSON="$command_json" RUNNER="$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" node <<'NODE'
const plan = JSON.parse(process.env.COMMAND_JSON);
// Hydration runs the deps runner so post-install hooks (local workspace deps) apply.
if (JSON.stringify(plan.command) !== JSON.stringify(['bash', process.env.RUNNER, 'install'])) {
  throw new Error(`expected deps-runner install plan, got ${JSON.stringify(plan.command)}`);
}
NODE

: >"$HOMEBOY_FAKE_NPM_LOG"
"$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" install >/dev/null
if [ "$(cat "$HOMEBOY_FAKE_NPM_LOG")" != "ci --no-audit --no-fund" ]; then
    echo "expected npm-shrinkwrap.json install to run npm ci" >&2
    exit 1
fi

rm "$PROJECT_DIR/npm-shrinkwrap.json"
status_json="$($ROOT_DIR/nodejs/scripts/deps/deps-runner.sh status)"
STATUS_JSON="$status_json" node <<'NODE'
const status = JSON.parse(process.env.STATUS_JSON);
if (status.errors.length !== 0) {
  throw new Error(`expected package-only npm workspace to hydrate with fallback install, got ${JSON.stringify(status.errors)}`);
}
NODE

command_json="$($ROOT_DIR/nodejs/scripts/deps/deps-runner.sh install-command)"
COMMAND_JSON="$command_json" RUNNER="$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" node <<'NODE'
const plan = JSON.parse(process.env.COMMAND_JSON);
// Hydration runs the deps runner so post-install hooks (local workspace deps) apply.
if (JSON.stringify(plan.command) !== JSON.stringify(['bash', process.env.RUNNER, 'install'])) {
  throw new Error(`expected deps-runner install plan, got ${JSON.stringify(plan.command)}`);
}
NODE

: >"$HOMEBOY_FAKE_NPM_LOG"
"$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" install >/dev/null
if [ "$(cat "$HOMEBOY_FAKE_NPM_LOG")" != "install --no-audit --no-fund" ]; then
    echo "expected package-only install to run npm install fallback" >&2
    exit 1
fi

cat >"$PROJECT_DIR/package-lock.json" <<'JSON'
{
  "name": "fixture-node-project",
  "lockfileVersion": 3,
  "packages": {}
}
JSON
touch "$PROJECT_DIR/yarn.lock"
status_json="$($ROOT_DIR/nodejs/scripts/deps/deps-runner.sh status)"
STATUS_JSON="$status_json" node <<'NODE'
const status = JSON.parse(process.env.STATUS_JSON);
if (!status.errors.some((error) => error.code === 'nodejs.lockfile_ambiguous')) {
  throw new Error(`expected ambiguous lockfile error, got ${JSON.stringify(status.errors)}`);
}
NODE

rm "$PROJECT_DIR/package-lock.json"
cp "$BIN_DIR/npm" "$BIN_DIR/yarn"
for kind in classic berry_manifest berry_config; do
    : >"$HOMEBOY_FAKE_NPM_LOG"
    case "$kind" in
        classic) expected='install --frozen-lockfile' ;;
        berry_manifest)
            printf '%s\n' '{"packageManager":"yarn@4.0.0"}' >"$PROJECT_DIR/package.json"
            expected='install --immutable' ;;
        berry_config)
            printf '{}\n' >"$PROJECT_DIR/package.json"
            touch "$PROJECT_DIR/.yarnrc.yml"
            expected='install --immutable' ;;
    esac
    "$ROOT_DIR/nodejs/scripts/deps/deps-runner.sh" install >/dev/null
    [ "$(<"$HOMEBOY_FAKE_NPM_LOG")" = "$expected" ]
done

ROOT_DIR="$ROOT_DIR" node <<'NODE'
const fs = require('fs');
const manifest = JSON.parse(fs.readFileSync(`${process.env.ROOT_DIR}/nodejs/nodejs.json`, 'utf8'));
// CI keeps the npm download store (not node_modules) in a rolling cache.
const cache = manifest.ci?.cache;
if (!cache || cache.rolling !== true) throw new Error('nodejs manifest must declare a rolling ci.cache');
if (!cache.paths?.some((entry) => entry.root === 'home' && entry.path === '.npm/_cacache')) {
  throw new Error('npm download store missing from ci.cache');
}
if (cache.paths.some((entry) => /(^|\/)node_modules(\/|$)/.test(entry.path))) {
  throw new Error('ci.cache must not cache installed trees');
}
NODE

echo "nodejs deps provider smoke passed"
