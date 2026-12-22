#!/usr/bin/env bash
set -euo pipefail

# Extra-Chill/homeboy#20852: PHPStan that analysed nothing must fail lint and say
# why, in summary, full and critical-only modes. Every case runs the real
# runners against a stub phpstan binary.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT

EXT_DIR="${TMP_ROOT}/ext"
EXT_WP="${EXT_DIR}/wordpress"
COMPONENT_DIR="${TMP_ROOT}/component"
EMPTY_COMPONENT_DIR="${TMP_ROOT}/empty-component"
CONFIG_FILE="${COMPONENT_DIR}/phpstan.neon.dist"
METADATA_FILE="${TMP_ROOT}/metadata.json"
OUTPUT_FILE="${TMP_ROOT}/output.txt"

mkdir -p "$EXT_WP" "${EXT_DIR}/scripts" "$COMPONENT_DIR" "$EMPTY_COMPONENT_DIR"
tar -C "$ROOT_DIR" --exclude=./vendor --exclude=./node_modules --exclude=./tests -cf - . \
    | tar -C "$EXT_WP" -xf -
cp -R "${ROOT_DIR}/../scripts/lib" "${EXT_DIR}/scripts/lib"
mkdir -p "${EXT_WP}/vendor/bin"

printf '%s\n' '<?php' '/**' ' * Plugin Name: Start Failure Fixture' ' * Text Domain: start-failure-fixture' ' */' > "${COMPONENT_DIR}/plugin.php"
printf '%s\n' 'parameters:' '    level: 5' > "$CONFIG_FILE"
printf '%s\n' 'No PHP here.' > "${EMPTY_COMPONENT_DIR}/README.md"

cat > "${TMP_ROOT}/resolve-context.sh" <<'EOF'
homeboy_resolve_context() {
    EXTENSION_PATH="$HOMEBOY_EXTENSION_PATH"
    COMPONENT_PATH="$HOMEBOY_COMPONENT_PATH"
    PLUGIN_PATH="$HOMEBOY_COMPONENT_PATH"
    COMPONENT_ID="$HOMEBOY_COMPONENT_ID"
}
EOF

cat > "${EXT_WP}/vendor/bin/phpstan" <<'EOF'
#!/usr/bin/env bash
if [ "$1" = "--version" ]; then
    if [ "$FIXTURE" = corrupted ]; then
        echo "PharException: manifest cannot be larger than 100 MB in phar" >&2
        exit 255
    fi
    echo "PHPStan - PHP Static Analysis Tool (stub)"
    exit 0
fi

json=0
for arg in "$@"; do [ "$arg" = "--error-format=json" ] && json=1; done

report() { # exit code, json, table
    if [ "$json" -eq 1 ]; then printf '%s\n' "$2"; else printf '%s\n' "$3"; fi
    exit "$1"
}

case "$FIXTURE" in
    healthy)
        report 0 '{"totals":{"errors":0,"file_errors":0},"files":{},"errors":[]}' ' [OK] No errors'
        ;;
    findings)
        report 1 "{\"totals\":{\"errors\":0,\"file_errors\":1},\"files\":{\"${HOMEBOY_COMPONENT_PATH}/plugin.php\":{\"errors\":1,\"messages\":[{\"message\":\"Function nope not found.\",\"line\":2,\"identifier\":\"function.notFound\"}]}},\"errors\":[]}" ' [ERROR] Found 1 error'
        ;;
    duplicate-key)
        # Verbatim PHPStan 2 shape: nothing on stdout, a hard-wrapped exception.
        {
            echo ""
            echo "In NeonCachedFileReader.php line 45:"
            echo "                                                          "
            echo "  Error while loading /work/phpstan.neon.dist: Duplicated   "
            echo "  key 'scanFiles' on line 45, column 5.                     "
            echo "                                                          "
            echo "analyse [-c|--configuration CONFIGURATION] [--] [<paths>...]"
        } >&2
        exit 1
        ;;
    worker)
        message="Child process error: boom while running parallel worker"
        report 1 "{\"totals\":{\"errors\":1,\"file_errors\":0},\"files\":{},\"errors\":[\"${message}\"]}" "$message"
        ;;
    unparseable) echo "Segmentation noise"; exit 0 ;;
    no-files) echo " [ERROR] No files found to analyse." >&2; exit 1 ;;
esac
EOF
chmod +x "${EXT_WP}/vendor/bin/phpstan"

fail() {
    echo "FAIL: $1" >&2
    sed 's/^/  /' "$OUTPUT_FILE" >&2
    exit 1
}

run() { # fixture, mode, expected exit, [ENV=VALUE ...]
    local fixture="$1" mode="$2" expected="$3" status=0
    shift 3
    case "$mode" in
        summary) set -- HOMEBOY_SUMMARY_MODE=1 "$@" ;;
        critical) set -- HOMEBOY_SKIP_PHPSTAN=1 "$@" ;;
    esac
    rm -f "$METADATA_FILE"
    env HOMEBOY_EXTENSION_PATH="$EXT_WP" \
        HOMEBOY_COMPONENT_PATH="$COMPONENT_DIR" \
        HOMEBOY_COMPONENT_ID=start-failure-fixture \
        HOMEBOY_RUNTIME_RESOLVE_CONTEXT="${TMP_ROOT}/resolve-context.sh" \
        HOMEBOY_PHPSTAN_PRODUCER_METADATA_FILE="$METADATA_FILE" \
        FIXTURE="$fixture" "$@" \
        bash "${EXT_WP}/scripts/lint/phpstan-runner.sh" >"$OUTPUT_FILE" 2>&1 || status=$?
    [ "$status" -eq "$expected" ] || fail "${fixture}/${mode}: expected exit ${expected}, got ${status}"
}

expect_failure() { # fixture, cause, tool output line, [ENV=VALUE ...]
    local fixture="$1" cause="$2" tool_output="$3" mode line
    shift 3
    for mode in summary full critical; do
        run "$fixture" "$mode" 2 "$@"
        line=$(grep '^Error: PHPStan did not analyse start-failure-fixture: ' "$OUTPUT_FILE") \
            || fail "${fixture}/${mode}: no failure line naming the component"
        [[ "$line" == *"$cause"* ]] || fail "${fixture}/${mode}: failure line lacks the cause"
        [[ "$line" == *"(config: ${CONFIG_FILE})" ]] || fail "${fixture}/${mode}: failure line lacks the config path"
        grep -qF "$tool_output" "$OUTPUT_FILE" || fail "${fixture}/${mode}: PHPStan's output is missing"
        if grep -qE 'check passed|analysis passed|[Ss]kipping' "$OUTPUT_FILE"; then
            fail "${fixture}/${mode}: a run without analysis claimed to pass or skip"
        fi
        grep -qF '"reason":"PHPStan did not analyse' "$METADATA_FILE" \
            || fail "${fixture}/${mode}: the cause did not reach the producer metadata"
    done
}

for mode in summary full critical; do
    run healthy "$mode" 0
    run findings "$mode" 1
done

expect_failure duplicate-key "Error while loading /work/phpstan.neon.dist: Duplicated key 'scanFiles' on line 45, column 5." "In NeonCachedFileReader.php line 45:"
expect_failure corrupted "Reinstall the wordpress extension" "PharException: manifest cannot be larger"
expect_failure worker "parallel worker failure persisted" "Child process error: boom"
expect_failure unparseable "exited 0 without producing a" "Segmentation noise"
# Unscoped, a config that excludes everything is a broken config.
expect_failure no-files "No files found to analyse" "[ERROR] No files found to analyse."

# An empty target set is a clean skip: no PHP in the component, or a requested
# scope that the config excludes entirely.
for mode in summary full critical; do
    run healthy "$mode" 0 HOMEBOY_COMPONENT_PATH="$EMPTY_COMPONENT_DIR"
    run no-files "$mode" 0 HOMEBOY_LINT_FILE=plugin.php
done

mv "${EXT_WP}/phpstan.neon.dist" "${EXT_WP}/phpstan.neon.dist.bak"
for mode in summary full critical; do
    run healthy "$mode" 2
    grep -qF "the extension config ${EXT_WP}/phpstan.neon.dist is missing" "$OUTPUT_FILE" \
        || fail "missing extension config/${mode}: cause not reported"
done
mv "${EXT_WP}/phpstan.neon.dist.bak" "${EXT_WP}/phpstan.neon.dist"

printf '%s\n' '#!/usr/bin/env bash' 'exit 0' > "${EXT_WP}/vendor/bin/phpcs"
cp "${EXT_WP}/vendor/bin/phpcs" "${EXT_WP}/vendor/bin/phpcbf"
chmod +x "${EXT_WP}/vendor/bin/phpcs" "${EXT_WP}/vendor/bin/phpcbf"

# The lint runner carries the tool error through as exit 2 and an `error`
# producer, not as a `failed` one with zero findings.
for summary in 0 1; do
    status=0
    env HOMEBOY_EXTENSION_PATH="$EXT_WP" \
        HOMEBOY_COMPONENT_PATH="$COMPONENT_DIR" \
        HOMEBOY_COMPONENT_ID=start-failure-fixture \
        HOMEBOY_STEP=phpstan \
        HOMEBOY_SUMMARY_MODE="$summary" \
        HOMEBOY_LINT_FINDINGS_FILE="${TMP_ROOT}/findings.json" \
        HOMEBOY_LINT_PRODUCERS_FILE="${TMP_ROOT}/producers.json" \
        FIXTURE=duplicate-key \
        bash "${EXT_WP}/scripts/lint/lint-runner.sh" >"$OUTPUT_FILE" 2>&1 || status=$?
    [ "$status" -eq 2 ] || fail "lint-runner (summary=${summary}): expected exit 2, got ${status}"
    python3 - "${TMP_ROOT}/producers.json" <<'PY' || fail "lint-runner (summary=${summary}): wrong producer record"
import json, sys
phpstan = next(p for p in json.load(open(sys.argv[1])) if p["tool"] == "phpstan")
assert phpstan["status"] == "error", phpstan
assert "Duplicated key 'scanFiles'" in phpstan["metadata"]["reason"], phpstan
PY
done

echo "phpstan start failure smoke passed"
