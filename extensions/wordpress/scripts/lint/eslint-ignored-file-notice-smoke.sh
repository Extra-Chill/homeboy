#!/usr/bin/env bash
# ESLint's "File ignored because of a matching ignore pattern" notice for an
# explicitly passed path is not a lint finding (Extra-Chill/homeboy#16123).
# Real findings and "no matching configuration" notices stay.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REAL_EXTENSION_PATH="$(cd "${SCRIPT_DIR}/../.." && pwd)"
TMPDIR="$(mktemp -d)"
TMPDIR="$(cd "$TMPDIR" && pwd -P)"
trap 'rm -rf "$TMPDIR"' EXIT

# Observe the runner's payload without requiring a built Homeboy binary.
SIDECAR_WRITER_HELPER="${TMPDIR}/sidecar-writer.sh"
cat > "$SIDECAR_WRITER_HELPER" <<'SH'
homeboy_sidecar_merge() {
    [ "$1" = lint.findings ] || return 1
    cp "$2" "$HOMEBOY_LINT_FINDINGS_FILE"
}
SH
EXTENSION_PATH="${TMPDIR}/extension"

component_dir="${TMPDIR}/component"
findings_file="${TMPDIR}/eslint-findings.json"
mkdir -p "${component_dir}/tests/js" "${component_dir}/src" "${EXTENSION_PATH}/node_modules/.bin"
touch "${EXTENSION_PATH}/eslint.runner.config.mjs"
printf '%s\n' 'test( "x", () => {} );' > "${component_dir}/tests/js/render-order.test.js"
printf '%s\n' 'const answer = 42' > "${component_dir}/src/app.js"
printf '%s\n' 'export const View = () => null;' > "${component_dir}/src/view.jsx"

# Stands in for ESLint 9: the JSON report it writes for an explicitly passed
# ignored file, a real rule violation, and an unconfigured file.
cat > "${EXTENSION_PATH}/node_modules/.bin/eslint" <<SH
#!/usr/bin/env bash
[ "\${1:-}" != --version ] || exit 0
cat <<'JSON'
[{"filePath":"${component_dir}/tests/js/render-order.test.js","messages":[{"ruleId":null,"fatal":false,"severity":1,"message":"File ignored because of a matching ignore pattern. Use \"--no-ignore\" to disable file ignore settings or use \"--no-warn-ignored\" to suppress this warning."}],"errorCount":0,"warningCount":1,"fixableErrorCount":0,"fixableWarningCount":0},
{"filePath":"${component_dir}/src/app.js","messages":[{"ruleId":"semi","severity":2,"message":"Missing semicolon.","line":1,"column":18}],"errorCount":1,"warningCount":0,"fixableErrorCount":0,"fixableWarningCount":0},
{"filePath":"${component_dir}/src/view.jsx","messages":[{"ruleId":null,"fatal":false,"severity":1,"message":"File ignored because no matching configuration was supplied."}],"errorCount":0,"warningCount":1,"fixableErrorCount":0,"fixableWarningCount":0}]
JSON
exit 1
SH
chmod +x "${EXTENSION_PATH}/node_modules/.bin/eslint"

status=0
HOMEBOY_EXTENSION_PATH="$EXTENSION_PATH" \
HOMEBOY_COMPONENT_ID="component" \
HOMEBOY_COMPONENT_PATH="$component_dir" \
HOMEBOY_COMPONENT_TEXT_DOMAIN="component" \
HOMEBOY_SUMMARY_MODE=1 \
HOMEBOY_LINT_GLOB="{${component_dir}/tests/js/render-order.test.js,${component_dir}/src/app.js,${component_dir}/src/view.jsx}" \
HOMEBOY_LINT_FINDINGS_FILE="$findings_file" \
HOMEBOY_RUNTIME_SIDECAR_WRITER="$SIDECAR_WRITER_HELPER" \
    bash "${REAL_EXTENSION_PATH}/scripts/lint/eslint-runner.sh" > "${TMPDIR}/run.out" 2>&1 || status=$?
if [ "$status" -ne 1 ] || [ ! -s "$findings_file" ]; then
    cat "${TMPDIR}/run.out" >&2
    exit 1
fi

python3 - "$findings_file" "${TMPDIR}/run.out" <<'PY'
import json
import sys

findings = json.load(open(sys.argv[1], encoding="utf-8"))
files = sorted(finding["file"] for finding in findings)
assert files == ["src/app.js", "src/view.jsx"], (files, open(sys.argv[2]).read())
assert not any("matching ignore pattern" in finding["message"] for finding in findings), findings
PY

# Reproduce the Lab path alias: cwd is physical while the explicit glob
# names that same checkout through a symlink. The fake ESLint only emits the
# standing finding if the runner passes an explicit path under its actual cwd.
ln -s "$component_dir" "${TMPDIR}/alias"
cat > "${EXTENSION_PATH}/node_modules/.bin/eslint" <<'SH'
#!/usr/bin/env bash
[ "${1:-}" != --version ] || exit 0
file="${@: -1}"
cwd="$(pwd -P)"
if [[ "$file" == "$cwd/src/app.js" && "$HOMEBOY_ESLINT_COMPONENT_PATH" == "$cwd" ]]; then
    message='{"ruleId":"semi","severity":1,"message":"Missing semicolon.","line":1}'
else
    # ESLint's --quiet suppresses this warning; the measurement pass must not.
    for arg; do
        if [[ "$arg" == --quiet ]]; then
            printf '[]\n'
            exit 0
        fi
    done
    message='{"ruleId":null,"severity":1,"message":"File ignored because outside of base path."}'
fi
printf '[{"filePath":"%s","messages":[%s],"errorCount":0,"warningCount":1}]\n' "$file" "$message"
SH

run_scoped_eslint() {
    HOMEBOY_EXTENSION_PATH="$EXTENSION_PATH" \
    HOMEBOY_COMPONENT_ID="component" \
    HOMEBOY_COMPONENT_PATH="$1" \
    HOMEBOY_COMPONENT_TEXT_DOMAIN="component" \
    HOMEBOY_SUMMARY_MODE=1 \
    HOMEBOY_LINT_GLOB="$2" \
    HOMEBOY_LINT_FINDINGS_FILE="$findings_file" \
    HOMEBOY_RUNTIME_SIDECAR_WRITER="$SIDECAR_WRITER_HELPER" \
        bash "${REAL_EXTENSION_PATH}/scripts/lint/eslint-runner.sh"
}

run_scoped_eslint "$component_dir" "${TMPDIR}/alias/src/app.js" > "${TMPDIR}/baseline.out"
mv "$findings_file" "${TMPDIR}/baseline.json"
run_scoped_eslint "${TMPDIR}/alias" "$component_dir/src/app.js" > "${TMPDIR}/candidate.out"
cmp "${TMPDIR}/baseline.json" "$findings_file"
python3 - "$findings_file" <<'PY'
import json
import sys

finding, = json.load(open(sys.argv[1], encoding="utf-8"))
assert (finding["file"], finding["line"], finding["code"]) == ("src/app.js", 1, "eslint.semi"), finding
PY

# A genuinely outside target cannot be normalized into the component. Even
# in errors-only mode it is an infrastructure failure, not a lint finding.
rm "$findings_file"
printf '%s\n' 'const outside = true;' > "${TMPDIR}/outside.js"
status=0
HOMEBOY_ERRORS_ONLY=1 run_scoped_eslint "$component_dir" "${TMPDIR}/outside.js" \
    > "${TMPDIR}/outside.out" 2>&1 || status=$?
if [ "$status" -ne 2 ] || [ -e "$findings_file" ]; then
    echo "Expected an invalid measurement (exit 2) with no findings sidecar; got exit $status" >&2
    exit 1
fi
grep -Fq 'Invalid ESLint measurement' "${TMPDIR}/outside.out"
grep -Fq 'File ignored because outside of base path' "${TMPDIR}/outside.out"

echo "ESLint ignored-file notice smoke passed"
