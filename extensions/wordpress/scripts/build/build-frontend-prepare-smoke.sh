#!/usr/bin/env bash
# A component whose `prepare` runs the build writes its outputs during the
# dependency install, and the explicit build then skips rewriting unchanged
# files (webpack's compareBeforeEmit). Those outputs must still ship (#19598).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
ROOT_DIR="$(cd "${EXTENSION_DIR}/.." && pwd)"
HOMEBOY_CORE_DIR="${HOMEBOY_CORE_DIR:-$(cd "${ROOT_DIR}/.." && pwd)/homeboy}"
RESOLVE_CONTEXT_CORE_HELPER="${HOMEBOY_RUNTIME_RESOLVE_CONTEXT:-${HOMEBOY_CORE_DIR}/crates/homeboy-core/src/extension/runtime/resolve-context.sh}"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-wordpress-build-prepare.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

fail() {
    echo "FAIL: $1" >&2
    exit 1
}

fake_bin="${TMP_DIR}/bin"
component_dir="${TMP_DIR}/fixture-plugin"
mkdir -p "$fake_bin" "${component_dir}/src/blocks/foo"

# Emits like webpack 5 with output.compareBeforeEmit: a file whose content is
# unchanged is not written again. `ci` runs `prepare`, which runs the build.
cat > "${fake_bin}/npm" <<'SH'
#!/usr/bin/env bash
emit() {
    mkdir -p "$(dirname "$1")"
    if [ -f "$1" ] && [ "$(cat "$1")" = "$2" ]; then
        return 0
    fi
    printf '%s' "$2" > "$1"
}

build() {
    [ "${NPM_SKIP_BUILD:-0}" = "1" ] && return 0
    emit build/blocks/foo/index.js 'compiled block script'
    emit build/blocks/foo/block.json '{"name":"fixture/foo","editorScript":"file:./index.js"}'
}

case "${1:-}" in
    ls) exit 0 ;;
    ci | install)
        mkdir -p node_modules/.bin
        : > node_modules/.bin/wp-scripts
        chmod +x node_modules/.bin/wp-scripts
        : > node_modules/.package-lock.json
        printf '%s\n' prepare-build >> "$PHASE_LOG"
        build
        ;;
    run)
        [ "${2:-}" = "build" ] || exit 0
        printf '%s\n' build >> "$PHASE_LOG"
        build
        ;;
esac
SH
chmod +x "${fake_bin}/npm"

cat > "${component_dir}/fixture-plugin.php" <<'PHP'
<?php
/**
 * Plugin Name: Frontend Prepare Fixture
 * Version: 1.0.0
 */
add_action( 'init', function () {
	register_block_type( __DIR__ . '/build/blocks/foo' );
} );
PHP
printf '%s\n' '{"name":"fixture/foo","editorScript":"file:./index.js"}' > "${component_dir}/src/blocks/foo/block.json"
printf '%s\n' '/build/' '/node_modules/' > "${component_dir}/.gitignore"
cat > "${component_dir}/package.json" <<'JSON'
{
  "scripts": {
    "build": "wp-scripts build --webpack-copy-php",
    "prepare": "npm run build"
  },
  "devDependencies": {
    "@wordpress/scripts": "1.0.0"
  }
}
JSON
printf '%s\n' '{"lockfileVersion":3}' > "${component_dir}/package-lock.json"
(
    cd "$component_dir"
    git init -q
    git add .gitignore fixture-plugin.php src/blocks/foo/block.json package.json package-lock.json
)

zip_file="${component_dir}/build/fixture-plugin.zip"
run_build() {
    local name="$1"
    shift
    : > "${TMP_DIR}/phases.log"
    rm -f "$zip_file"
    (
        cd "$component_dir"
        env "$@" \
            PATH="${fake_bin}:$PATH" \
            PHASE_LOG="${TMP_DIR}/phases.log" \
            HOMEBOY_EXTENSION_PATH="$EXTENSION_DIR" \
            HOMEBOY_COMPONENT_ID="fixture-plugin" \
            HOMEBOY_RUNTIME_RESOLVE_CONTEXT="$RESOLVE_CONTEXT_CORE_HELPER" \
            HOMEBOY_SKIP_TESTS=1 \
            bash "${EXTENSION_DIR}/scripts/build/build.sh" > "${TMP_DIR}/${name}.out" 2>&1
    )
}

assert_build_output_packaged() {
    local zip_paths
    zip_paths="$(unzip -Z1 "$zip_file")"
    for expected in build/blocks/foo/index.js build/blocks/foo/block.json; do
        grep -Fxq "fixture-plugin/$expected" <<< "$zip_paths" \
            || fail "$1: build output missing from ZIP: $expected"
    done
}

# Fresh clone: the install's `prepare` writes build/, the explicit build
# leaves it untouched.
run_build fresh HOMEBOY_REQUIRE_FRONTEND=1 || {
    sed 's/^/  /' "${TMP_DIR}/fresh.out" >&2
    fail "fresh build failed"
}
[ "$(cat "${TMP_DIR}/phases.log")" = "$(printf 'prepare-build\nbuild')" ] \
    || fail "fixture did not build during install and again explicitly"
assert_build_output_packaged "fresh clone"

# Dirty checkout: node_modules and identical build/ outputs already exist, so
# nothing is installed and the build rewrites nothing. A stale local file in
# build/ stays out of the package but is kept in the checkout.
printf '%s\n' 'stale local output' > "${component_dir}/build/stale.js"
run_build dirty HOMEBOY_REQUIRE_FRONTEND=1 || {
    sed 's/^/  /' "${TMP_DIR}/dirty.out" >&2
    fail "dirty rebuild failed"
}
[ "$(cat "${TMP_DIR}/phases.log")" = "build" ] || fail "dirty rebuild reinstalled dependencies"
assert_build_output_packaged "dirty checkout"
if unzip -Z1 "$zip_file" | grep -Fq 'fixture-plugin/build/stale.js'; then
    fail "stale local build output leaked into ZIP"
fi
[ -f "${component_dir}/build/stale.js" ] || fail "stale local build output was removed from the checkout"
[ -f "${component_dir}/build/blocks/foo/index.js" ] || fail "build output was removed from the checkout"

# PHP registering a block from build/ while the package has none must fail
# strict builds and report missing frontend assets otherwise.
if run_build php-gap NPM_SKIP_BUILD=1 HOMEBOY_REQUIRE_FRONTEND=1; then
    fail "PHP block registration from a missing build/ was accepted with HOMEBOY_REQUIRE_FRONTEND=1"
fi
grep -Fq 'build/blocks/foo (registered by fixture-plugin.php)' "${TMP_DIR}/php-gap.out" \
    || { sed 's/^/  /' "${TMP_DIR}/php-gap.out" >&2; fail "missing PHP-registered block build was not reported"; }
run_build php-gap-lenient NPM_SKIP_BUILD=1 HOMEBOY_REQUIRE_FRONTEND=0 || {
    sed 's/^/  /' "${TMP_DIR}/php-gap-lenient.out" >&2
    fail "non-strict build with a missing PHP-registered block build failed"
}
grep -Fq 'Frontend assets were NOT included.' "${TMP_DIR}/php-gap-lenient.out" \
    || fail "missing PHP-registered block build did not report missing frontend assets"

echo "WordPress frontend prepare build smoke passed."
