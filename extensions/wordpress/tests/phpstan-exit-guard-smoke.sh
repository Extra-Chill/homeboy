#!/usr/bin/env bash
set -euo pipefail

# Extra-Chill/homeboy#21352: exercise the generated autoloader in PHP, not just
# the runner's handling of a stub exit code.
WORDPRESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RUNTIME_DIR="${WORDPRESS_DIR}/../../crates/homeboy-core/src/extension/runtime"
TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT

EXT_DIR="${TMP_ROOT}/wordpress"
COMPONENT_DIR="${TMP_ROOT}/component"
DEPENDENCY_DIR="${TMP_ROOT}/dependency"
CONFIG_DIR="${TMP_ROOT}/generated"
OUTPUT="${TMP_ROOT}/output"
mkdir -p "${EXT_DIR}/vendor/bin" "$COMPONENT_DIR" "${DEPENDENCY_DIR}/vendor" "$CONFIG_DIR"
cp "${WORDPRESS_DIR}/phpstan.neon.dist" "$EXT_DIR/"
printf '%s\n' '<?php' '/* Plugin Name: Exit Guard Fixture */' > "${COMPONENT_DIR}/plugin.php"
printf '%s\n' '<?php' '/* Plugin Name: Guarded Dependency */' > "${DEPENDENCY_DIR}/dependency.php"

# A dependency Composer-style autoloader loads the original class files, not
# the declaration-only class map used for dependencies without an autoloader.
cat > "${DEPENDENCY_DIR}/vendor/autoload.php" <<'PHP'
<?php
spl_autoload_register(static function ($class) {
    require __DIR__ . '/../' . $class . '.php';
});
PHP
cat > "${DEPENDENCY_DIR}/WpincGuarded.php" <<'PHP'
<?php
if (!defined('WPINC')) {
    die;
}
class WpincGuarded {}
PHP
cat > "${DEPENDENCY_DIR}/OtherGuarded.php" <<'PHP'
<?php
if (!defined('FIXTURE_REQUIRED_CONSTANT')) {
    die;
}
class OtherGuarded {}
PHP

cat > "${EXT_DIR}/vendor/bin/phpstan" <<'PHP'
#!/usr/bin/env php
<?php
if ($argv[1] === '--version') {
    echo "PHPStan fixture\n";
    exit(0);
}
foreach ($argv as $arg) {
    if (strpos($arg, '--autoload-file=') === 0) {
        require substr($arg, strlen('--autoload-file='));
    }
}
// Like a --debug trace, this names a target, not the class file being loaded.
echo getcwd() . "/plugin.php\n";
if (getenv('FIXTURE') === 'other-guard') {
    new OtherGuarded();
    exit(99); // The guard must terminate the process before this line.
}
new WpincGuarded();
if (WPINC !== 'wp-includes') {
    exit(99);
}
if (getenv('FIXTURE') === 'nonzero') {
    fwrite(STDERR, "[ERROR] fixture analysis failed\n");
    exit(7);
}
echo '{"totals":{"errors":0,"file_errors":0},"files":{},"errors":[]}', "\n";
PHP
chmod +x "${EXT_DIR}/vendor/bin/phpstan"

fail() {
    echo "FAIL: $1" >&2
    cat "$OUTPUT" >&2
    exit 1
}

run_fixture() {
    local fixture="$1" expected="$2" status=0
    HOMEBOY_EXTENSION_PATH="$EXT_DIR" \
    HOMEBOY_COMPONENT_PATH="$COMPONENT_DIR" \
    HOMEBOY_PROJECT_PATH="$COMPONENT_DIR" \
    HOMEBOY_COMPONENT_ID=exit-guard-fixture \
    HOMEBOY_SETTINGS_JSON="$(jq -nc --arg dep "$DEPENDENCY_DIR" '{validation_dependencies: [$dep]}')" \
    HOMEBOY_RUNTIME_RESOLVE_CONTEXT="${HOMEBOY_RUNTIME_RESOLVE_CONTEXT:-${RUNTIME_DIR}/resolve-context.sh}" \
    HOMEBOY_RUNTIME_SETTINGS_HELPER="${HOMEBOY_RUNTIME_SETTINGS_HELPER:-${RUNTIME_DIR}/settings.sh}" \
    HOMEBOY_RUNTIME_SIDECAR_WRITER="${HOMEBOY_RUNTIME_SIDECAR_WRITER:-${RUNTIME_DIR}/sidecar-writer.sh}" \
    HOMEBOY_CACHE_DIR="$CONFIG_DIR" HOMEBOY_PHPSTAN_THREADS=1 HOMEBOY_SUMMARY_MODE=1 \
    FIXTURE="$fixture" bash "${WORDPRESS_DIR}/scripts/lint/phpstan-runner.sh" >"$OUTPUT" 2>&1 || status=$?
    [ "$status" -eq "$expected" ] || fail "${fixture}: expected exit ${expected}, got ${status}"
    [ -z "$(ls -A "$CONFIG_DIR")" ] || fail "${fixture}: generated files were not cleaned up"
}

run_fixture wpinc 0
grep -qF 'PHPStan analysis passed' "$OUTPUT" || fail 'WPINC-guarded dependency did not produce a report'
if grep -qF 'last file loaded' "$OUTPUT"; then
    fail 'a completed report should not print the shutdown diagnostic'
fi

run_fixture other-guard 2
grep -qF "exited 0 without producing a JSON report: last file loaded when PHPStan exited: ${DEPENDENCY_DIR}/OtherGuarded.php" "$OUTPUT" \
    || fail 'exit 0 without a report did not name the guarded class file'
if grep -qF 'retrying' "$OUTPUT"; then
    fail 'exit 0 without a report should not trigger a retry'
fi

run_fixture nonzero 2
grep -qF 'exited 7 without producing a JSON report: [ERROR] fixture analysis failed' "$OUTPUT" \
    || fail 'non-zero exit did not keep the original cause'

echo 'PASS: PHPStan loads WPINC-guarded dependencies and diagnoses exits without a report'
