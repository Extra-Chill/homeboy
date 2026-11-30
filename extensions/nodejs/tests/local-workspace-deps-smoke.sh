#!/usr/bin/env bash

if [ -z "${BASH_VERSION:-}" ]; then
    exec bash "$0" "$@"
fi

set -euo pipefail

# Smoke test for the generic local-workspace-dependency override helper.
#
# Proves the real mechanism with real npm:
#   1. A locally "cooked" (unpublished) sibling package is BUILT from source.
#   2. It is packed into a self-contained tarball and installed into a consumer.
#   3. The consumer ends up with the BUILT dependency and a single, deduped copy
#      of the peer dependency (React) — NOT a nested second copy that a `file:`
#      symlink would produce.
# Also exercises config validation error paths.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
HELPER="${EXTENSION_DIR}/../scripts/lib/local-workspace-deps.sh"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-lwd-smoke.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

if ! command -v npm >/dev/null 2>&1; then
    echo "npm is required for the local workspace deps smoke" >&2
    exit 1
fi

fail() {
    echo "FAIL: $1" >&2
    exit 1
}

# --- Fixture: peer dependency (fake React) -------------------------------------
react_dir="${TMP_DIR}/react-fake"
mkdir -p "$react_dir"
cat > "${react_dir}/package.json" <<'JSON'
{ "name": "react", "version": "18.3.0", "main": "index.js" }
JSON
printf 'module.exports = { version: "18.3.0" };\n' > "${react_dir}/index.js"

# --- Fixture: local workspace dependency (a monorepo subpackage) ---------------
# Source lives under monorepo/packages/widget; it declares React as a PEER dep,
# has a real build step that emits dist/, and is unpublished.
monorepo_dir="${TMP_DIR}/monorepo"
widget_dir="${monorepo_dir}/packages/widget"
mkdir -p "${widget_dir}/src"
cat > "${widget_dir}/package.json" <<'JSON'
{
  "name": "@scope/widget",
  "version": "1.0.0",
  "main": "dist/index.js",
  "files": ["dist", "package.json"],
  "scripts": { "build": "node build.js" },
  "peerDependencies": { "react": "*" }
}
JSON
printf 'export const widget = "src";\n' > "${widget_dir}/src/index.js"
cat > "${widget_dir}/build.js" <<'JS'
const fs = require('fs');
fs.mkdirSync('dist', { recursive: true });
fs.writeFileSync('dist/index.js', 'module.exports = { widget: "built" };\n');
JS

# --- Fixture: consumer ---------------------------------------------------------
consumer_dir="${TMP_DIR}/consumer"
mkdir -p "$consumer_dir"
cat > "${consumer_dir}/package.json" <<JSON
{
  "name": "consumer",
  "version": "1.0.0",
  "private": true,
  "dependencies": { "react": "file:${react_dir}" }
}
JSON

# Install the consumer's own deps first (React must exist to dedupe against).
( cd "$consumer_dir" && npm install --no-audit --no-fund >/dev/null 2>&1 ) \
    || fail "consumer npm install failed"
[ -f "${consumer_dir}/node_modules/react/index.js" ] || fail "consumer React not installed"

# --- Apply the override --------------------------------------------------------
settings_json="$(node -e '
  process.stdout.write(JSON.stringify({
    local_workspace_dependencies: [
      { name: "@scope/widget", path: "'"${monorepo_dir}"'", package_dir: "packages/widget" }
    ]
  }));
')"

run_apply() {
    HOMEBOY_SETTINGS_JSON="$settings_json" \
        bash -c 'source "$1"; homeboy_apply_local_workspace_dependencies "$2"' \
        _ "$HELPER" "$1"
}

out_file="${TMP_DIR}/apply.out"
run_apply "$consumer_dir" > "$out_file" 2>&1 || { sed 's/^/  /' "$out_file" >&2; fail "override application failed"; }

# The BUILT dependency must be installed in the consumer.
dep_built="${consumer_dir}/node_modules/@scope/widget/dist/index.js"
[ -f "$dep_built" ] || { sed 's/^/  /' "$out_file" >&2; fail "built dependency not installed into consumer"; }
grep -Fq 'built' "$dep_built" || fail "installed dependency is not the BUILT artifact"

# It must be a real installed package, NOT a live symlink into the source tree.
if [ -L "${consumer_dir}/node_modules/@scope/widget" ]; then
    fail "dependency installed as a symlink — peer deps would NOT dedupe"
fi

# Peer dedup: there must be NO second React nested under the dependency.
if [ -e "${consumer_dir}/node_modules/@scope/widget/node_modules/react" ]; then
    fail "duplicate React under dependency — peer dedup failed (Invalid hook call risk)"
fi

# Structured evidence line emitted.
grep -Fq '"type":"nodejs.local_workspace_dependency"' "$out_file" \
    || fail "missing structured evidence line"
grep -Fq '"name":"@scope/widget"' "$out_file" || fail "evidence missing dependency name"

echo "ok: real build + pack + install with peer dedup"

run_helper() {
    local settings="$1"
    local consumer="$2"
    HOMEBOY_SETTINGS_JSON="$settings" \
        bash -c 'source "$1"; homeboy_apply_local_workspace_dependencies "$2"' \
        _ "$HELPER" "$consumer" 2>&1
}

# --- Reuse at one clean commit -------------------------------------------------
# Every consumer and pass at a clean commit reuses one build, and a consumer
# that already has that tarball skips the install. Any uncommitted input
# rebuilds. Builds are counted outside the repository so they keep it clean.
builds_log="${TMP_DIR}/builds.log"
cat > "${widget_dir}/build.js" <<JS
const fs = require('fs');
fs.appendFileSync('${builds_log}', 'build\\n');
fs.mkdirSync('dist', { recursive: true });
fs.writeFileSync('dist/index.js', 'module.exports = { widget: "built" };\\n');
JS
printf 'dist/\nnode_modules/\n' > "${monorepo_dir}/.gitignore"
git -C "$monorepo_dir" init -q
git -C "$monorepo_dir" add -A
git -C "$monorepo_dir" -c user.name=t -c user.email=t@t commit -qm init
second_consumer="${TMP_DIR}/consumer-two"
cp -R "$consumer_dir" "$second_consumer"
for consumer in "$consumer_dir" "$second_consumer"; do
    rm -rf "${consumer}/node_modules/@scope" "${consumer}/node_modules/.homeboy-local-workspace-deps"
done

: > "$builds_log"
reuse_out="${TMP_DIR}/reuse.out"
for consumer in "$consumer_dir" "$consumer_dir" "$second_consumer" "$second_consumer"; do
    run_apply "$consumer" >> "$reuse_out" 2>&1 || { sed 's/^/  /' "$reuse_out" >&2; fail "reuse application failed"; }
done
[ "$(wc -l < "$builds_log" | tr -d ' ')" = 1 ] || { sed 's/^/  /' "$reuse_out" >&2; fail "clean commit built more than once"; }
[ "$(grep -c "installing built tarball into consumer" "$reuse_out")" = 2 ] \
    || { sed 's/^/  /' "$reuse_out" >&2; fail "expected one install per consumer"; }
grep -Fq 'built' "${second_consumer}/node_modules/@scope/widget/dist/index.js" \
    || fail "reused tarball not installed into second consumer"

printf 'export const widget = "edited";\n' > "${widget_dir}/src/index.js"
run_apply "$consumer_dir" >> "$reuse_out" 2>&1 || fail "dirty application failed"
[ "$(wc -l < "$builds_log" | tr -d ' ')" = 2 ] || fail "dirty repository reused a cached build"
echo "ok: one build per clean commit, one install per consumer"

# --- Several file:-linked overrides --------------------------------------------
# npm reifies the lockfile on every install, so installing overrides one at a
# time reverts earlier ones to their `file:` link (homeboy#19629). Every
# override must end up a real, built directory independent of its source.
multi_dir="${TMP_DIR}/multi"
multi_consumer="${multi_dir}/consumer"
mkdir -p "$multi_consumer"
for dep in alpha beta; do
    mkdir -p "${multi_dir}/${dep}"
    printf '{"name":"@scope/%s","version":"1.0.0","main":"dist/index.js","files":["dist"],"scripts":{"build":"node build.js"}}\n' "$dep" \
        > "${multi_dir}/${dep}/package.json"
    printf 'const fs = require("fs"); fs.mkdirSync("dist", {recursive:true}); fs.writeFileSync("dist/index.js", "module.exports = \\"%s\\";\\n");\n' "$dep" \
        > "${multi_dir}/${dep}/build.js"
done
printf '%s\n' '{"name":"consumer","version":"1.0.0","private":true,"dependencies":{"@scope/alpha":"file:../alpha","@scope/beta":"file:../beta"}}' \
    > "${multi_consumer}/package.json"
( cd "$multi_consumer" && npm install --no-audit --no-fund >/dev/null 2>&1 ) || fail "multi consumer npm install failed"
[ -L "${multi_consumer}/node_modules/@scope/alpha" ] || fail "multi fixture does not link alpha"
multi_settings='{"local_workspace_dependencies":[{"name":"@scope/alpha","path":"../alpha","package_dir":".","package_manager":"npm"},{"name":"@scope/beta","path":"../beta","package_dir":".","package_manager":"npm"}]}'
multi_out="${TMP_DIR}/multi.out"
for pass in first second; do
    run_helper "$multi_settings" "$multi_consumer" >> "$multi_out" \
        || { sed 's/^/  /' "$multi_out" >&2; fail "multi override $pass pass failed"; }
done
[ "$(grep -c "installing built tarball into consumer" "$multi_out")" = 1 ] \
    || { sed 's/^/  /' "$multi_out" >&2; fail "expected one install for the whole override set"; }
for dep in alpha beta; do
    rm -rf "${multi_dir}/${dep}/dist"
done
for dep in alpha beta; do
    installed="${multi_consumer}/node_modules/@scope/${dep}"
    [ -d "$installed" ] && [ ! -L "$installed" ] || { sed 's/^/  /' "$multi_out" >&2; fail "@scope/${dep} is not a real directory"; }
    [ -f "${installed}/dist/index.js" ] || fail "@scope/${dep} lost its built output with the source"
    ( cd "$multi_consumer" && node -e 'if (require(process.argv[1]) !== process.argv[2]) process.exit(1)' "@scope/${dep}" "$dep" ) \
        || fail "@scope/${dep} does not resolve to its built output"
done
echo "ok: several file: overrides install together as real built packages"

# --- No-op cases ---------------------------------------------------------------
run_helper "" "$consumer_dir" >/dev/null || fail "empty settings should be a no-op"
run_helper "{}" "$consumer_dir" >/dev/null || fail "empty object should be a no-op"
run_helper '{"package_artifacts":["x"]}' "$consumer_dir" >/dev/null \
    || fail "unrelated settings should be a no-op"
echo "ok: no-op when no overrides declared"

# --- Validation error cases ----------------------------------------------------
expect_failure() {
    local label="$1"
    local settings="$2"
    local needle="$3"
    local result
    if result="$(run_helper "$settings" "$consumer_dir")"; then
        echo "$result" | sed 's/^/  /' >&2
        fail "expected failure: $label"
    fi
    grep -Fq "$needle" <<<"$result" || {
        echo "$result" | sed 's/^/  /' >&2
        fail "expected error message for $label to contain: $needle"
    }
}

expect_failure "missing name" \
    '{"local_workspace_dependencies":[{"path":"../x"}]}' \
    '"name" must be a non-empty string'

expect_failure "non-array" \
    '{"local_workspace_dependencies":{"name":"x"}}' \
    'local_workspace_dependencies must be an array'

expect_failure "missing source path" \
    '{"local_workspace_dependencies":[{"name":"@scope/widget","path":"./does-not-exist"}]}' \
    'source directory not found'

expect_failure "name mismatch" \
    "$(node -e 'process.stdout.write(JSON.stringify({local_workspace_dependencies:[{name:"@scope/WRONG",path:"'"${monorepo_dir}"'",package_dir:"packages/widget"}]}))')" \
    "expected '@scope/WRONG'"

echo "ok: config validation rejects malformed overrides"

echo "local workspace deps smoke passed."
