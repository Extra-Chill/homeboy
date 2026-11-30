#!/usr/bin/env bash
set -euo pipefail

# A checkout with package-lock.json and no node_modules (the changed-since
# baseline checkout) must lint through `tsc --noEmit` without a per-component
# HOMEBOY_NODE_LINT_COMMAND override (homeboy#19584).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_PATH="$(cd "${SCRIPT_DIR}/../.." && pwd)"
REPOSITORY_ROOT="$(cd "${EXTENSION_PATH}/.." && pwd)"
# shellcheck source=/dev/null
source "${REPOSITORY_ROOT}/scripts/lib/runtime-helper-resolver.sh"
SIDECAR_WRITER_HELPER="$(homeboy_runtime_helper "$REPOSITORY_ROOT" HOMEBOY_RUNTIME_SIDECAR_WRITER sidecar-writer.sh)" || exit 1
RUNNER_PRELUDE_HELPER="$(homeboy_runtime_helper "$REPOSITORY_ROOT" HOMEBOY_RUNTIME_RUNNER_PRELUDE runner-prelude.sh)" || exit 1
COMMAND_CAPTURE_HELPER="$(homeboy_runtime_helper "$REPOSITORY_ROOT" HOMEBOY_RUNTIME_COMMAND_CAPTURE command-capture.sh)" || exit 1
TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

# A local file: devDependency stands in for typescript so the smoke runs offline.
PROJECT="${TMPDIR}/project"
mkdir -p "${PROJECT}/tools/fake-typescript/bin"
cat > "${PROJECT}/tools/fake-typescript/package.json" <<'JSON'
{ "name": "fake-typescript", "version": "1.0.0", "bin": { "tsc": "bin/tsc.js" } }
JSON
cat > "${PROJECT}/tools/fake-typescript/bin/tsc.js" <<'JS'
#!/usr/bin/env node
console.log(`tsc ran: ${process.argv.slice(2).join(' ')}`);
JS
chmod +x "${PROJECT}/tools/fake-typescript/bin/tsc.js"
cat > "${PROJECT}/package.json" <<'JSON'
{
  "name": "lint-dependency-install-smoke",
  "version": "1.0.0",
  "private": true,
  "scripts": {
    "lint": "tsc --noEmit"
  },
  "devDependencies": {
    "fake-typescript": "file:./tools/fake-typescript"
  }
}
JSON

(cd "$PROJECT" && npm install --package-lock-only --no-audit --no-fund >/dev/null 2>&1)
rm -rf "${PROJECT}/node_modules"
if [ ! -f "${PROJECT}/package-lock.json" ]; then
    echo "Expected fixture package-lock.json" >&2
    exit 1
fi

set +e
NODE_ENV=production \
HOMEBOY_EXTENSION_PATH="$EXTENSION_PATH" \
HOMEBOY_COMPONENT_PATH="$PROJECT" \
HOMEBOY_LINT_FINDINGS_FILE="${TMPDIR}/findings.json" \
HOMEBOY_RUNTIME_SIDECAR_WRITER="$SIDECAR_WRITER_HELPER" \
HOMEBOY_RUNTIME_RUNNER_PRELUDE="$RUNNER_PRELUDE_HELPER" \
HOMEBOY_RUNTIME_COMMAND_CAPTURE="$COMMAND_CAPTURE_HELPER" \
    bash "${EXTENSION_PATH}/scripts/lint/lint-runner.sh" > "${TMPDIR}/lint.out" 2>&1
STATUS=$?
set -e

if [ "$STATUS" -ne 0 ]; then
    echo "Expected lint to succeed on a lockfile checkout without node_modules (exit $STATUS)" >&2
    sed 's/^/  /' "${TMPDIR}/lint.out" >&2
    exit 1
fi

if ! grep -Fq "tsc ran: --noEmit" "${TMPDIR}/lint.out"; then
    echo "Expected the lint script to run tsc from installed devDependencies" >&2
    sed 's/^/  /' "${TMPDIR}/lint.out" >&2
    exit 1
fi

echo "Node.js lint dependency install smoke passed"
