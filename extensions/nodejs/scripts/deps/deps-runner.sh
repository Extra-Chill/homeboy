#!/usr/bin/env bash

set -euo pipefail

DEPS_RUNNER_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lib/node-helpers.sh
source "${DEPS_RUNNER_DIR}/../lib/node-helpers.sh"

SHARED_LIB_DIR="$(cd "${DEPS_RUNNER_DIR}/../../.." && pwd)/scripts/lib"

PROJECT_PATH="${HOMEBOY_COMPONENT_PATH:-${PROJECT_PATH:-$(pwd)}}"
ACTION="${1:-status}"
PACKAGE_FILTER="${2:-}"

homeboy_require_package_json "$PROJECT_PATH" >/dev/null
homeboy_detect_package_manager "$PROJECT_PATH" >/dev/null

LOCKFILES=()
for lockfile in pnpm-lock.yaml yarn.lock npm-shrinkwrap.json package-lock.json; do
    if [ -f "${HOMEBOY_PROJECT_DEPENDENCY_ROOT}/${lockfile}" ]; then
        LOCKFILES+=("$lockfile")
    fi
done

lockfile_error_code() {
    if [ "${#LOCKFILES[@]}" -gt 1 ]; then
        printf '%s\n' "nodejs.lockfile_ambiguous"
        return
    fi
}

lockfile_error_message() {
    case "$(lockfile_error_code)" in
        nodejs.lockfile_ambiguous)
            printf 'Multiple Node.js lockfiles found: %s. Keep exactly one lockfile so Homeboy can choose a deterministic package manager.\n' "${LOCKFILES[*]}"
            ;;
    esac
}

dependency_command() {
    if [ -n "$(lockfile_error_code)" ]; then
        return 64
    fi

    case "$HOMEBOY_PROJECT_PACKAGE_MANAGER" in
        pnpm)
            printf '%s\n' "pnpm install --frozen-lockfile"
            ;;
        yarn)
            # shellcheck source=../../../scripts/lib/yarn-install.sh
            source "$SHARED_LIB_DIR/yarn-install.sh"
            if homeboy_yarn_is_berry "$HOMEBOY_PROJECT_DEPENDENCY_ROOT"; then
                printf '%s\n' "yarn install --immutable"
            else
                printf '%s\n' "yarn install --frozen-lockfile"
            fi
            ;;
        npm|*)
            if [ -f "${HOMEBOY_PROJECT_DEPENDENCY_ROOT}/npm-shrinkwrap.json" ] || [ -f "${HOMEBOY_PROJECT_DEPENDENCY_ROOT}/package-lock.json" ]; then
                # Same as the fallback below: hydration skips the advisory
                # audit, which roughly doubles a cold `npm ci`.
                printf '%s\n' "npm ci --no-audit --no-fund"
            else
                printf '%s\n' "npm install --no-audit --no-fund"
            fi
            ;;
    esac
}

emit_status() {
    HOMEBOY_NODE_DEPS_PACKAGE_MANAGER="$HOMEBOY_PROJECT_PACKAGE_MANAGER" \
    HOMEBOY_NODE_DEPS_PACKAGE_JSON="${HOMEBOY_PROJECT_ROOT}/package.json" \
    HOMEBOY_NODE_DEPS_PACKAGE_FILTER="$PACKAGE_FILTER" \
    HOMEBOY_NODE_DEPS_LOCKFILES="${LOCKFILES[*]}" \
    HOMEBOY_NODE_DEPS_ERROR_CODE="$(lockfile_error_code)" \
    HOMEBOY_NODE_DEPS_ERROR_MESSAGE="$(lockfile_error_message)" \
        node <<'NODE'
const fs = require('fs');
const pkg = JSON.parse(fs.readFileSync(process.env.HOMEBOY_NODE_DEPS_PACKAGE_JSON, 'utf8'));
const filter = process.env.HOMEBOY_NODE_DEPS_PACKAGE_FILTER || '';
const sections = ['dependencies', 'devDependencies', 'peerDependencies', 'optionalDependencies'];
const packages = [];
for (const section of sections) {
  const deps = pkg[section] || {};
  for (const [name, constraint] of Object.entries(deps)) {
    if (filter && filter !== name) continue;
    packages.push({ name, manifest_section: section, constraint: String(constraint) });
  }
}
process.stdout.write(JSON.stringify({
  package_manager: process.env.HOMEBOY_NODE_DEPS_PACKAGE_MANAGER || 'npm',
  dependency_identities: pkg.name ? [String(pkg.name)] : [],
  lockfiles: (process.env.HOMEBOY_NODE_DEPS_LOCKFILES || '').split(/\s+/).filter(Boolean),
  packages,
  errors: process.env.HOMEBOY_NODE_DEPS_ERROR_CODE ? [{
    code: process.env.HOMEBOY_NODE_DEPS_ERROR_CODE,
    message: process.env.HOMEBOY_NODE_DEPS_ERROR_MESSAGE || process.env.HOMEBOY_NODE_DEPS_ERROR_CODE,
  }] : [],
}) + '\n');
NODE
}

emit_install_command() {
    local error_code
    error_code="$(lockfile_error_code)"
    if [ -n "$error_code" ]; then
        HOMEBOY_NODE_DEPS_ERROR_CODE="$error_code" \
        HOMEBOY_NODE_DEPS_ERROR_MESSAGE="$(lockfile_error_message)" \
            node <<'NODE'
process.stdout.write(JSON.stringify({
  command: [],
  errors: [{
    code: process.env.HOMEBOY_NODE_DEPS_ERROR_CODE,
    message: process.env.HOMEBOY_NODE_DEPS_ERROR_MESSAGE || process.env.HOMEBOY_NODE_DEPS_ERROR_CODE,
  }],
}) + '\n');
NODE
        exit 64
    fi

    # Hydration (review/test) must use the same post-install hook as deps install.
    HOMEBOY_NODE_DEPS_RUNNER="${DEPS_RUNNER_DIR}/deps-runner.sh" node <<'NODE'
const command = ['bash', process.env.HOMEBOY_NODE_DEPS_RUNNER, 'install'];
const settings = JSON.parse(process.env.HOMEBOY_SETTINGS_JSON || '{}');
process.stdout.write(JSON.stringify({
  command,
  use_adapter_layout: !settings.local_workspace_dependencies?.length &&
    !process.env.HOMEBOY_RUNTIME_LOCAL_WORKSPACE_DEPS,
  outputs: [{ kind: 'directory', path: 'node_modules' }],
  reusable: { command: ['bash', process.env.HOMEBOY_NODE_DEPS_RUNNER, 'reusable'] },
}) + '\n');
NODE
}

# The npm install bridge is a shared asset (extensions/homeboy-extension-root.json
# ships scripts/lib next to the installed extensions). An install source that
# predates it, or overwrote the shared assets, leaves it missing; name the path
# and the remedy instead of dying on a bare `source` error mid-install.
SHARED_INSTALL_HELPER="$SHARED_LIB_DIR/local-workspace-install.sh"

require_shared_install_helper() {
    [ -f "$SHARED_INSTALL_HELPER" ] && return 0
    echo "ERROR: Homeboy shared extension helper is missing: ${SHARED_INSTALL_HELPER}" >&2
    echo "  The shared scripts/lib assets installed next to the extensions are incomplete, usually because an older install source replaced them." >&2
    echo "  Reinstall extensions from the Homeboy source, e.g.: homeboy extension install https://github.com/Extra-Chill/homeboy --id nodejs" >&2
    exit 1
}

run_install() {
    local error_code
    error_code="$(lockfile_error_code)"
    if [ -n "$error_code" ]; then
        echo "$(lockfile_error_message)" >&2
        exit 64
    fi

    local command
    command="$(dependency_command)"
    echo "Installing Node.js dependencies with ${HOMEBOY_PROJECT_PACKAGE_MANAGER}: ${command}" >&2
    require_shared_install_helper
    cd "$HOMEBOY_PROJECT_DEPENDENCY_ROOT"
    # shellcheck source=/dev/null
    source "$SHARED_INSTALL_HELPER"
    if [ "$HOMEBOY_PROJECT_PACKAGE_MANAGER" = npm ]; then
        # npm defers lifecycle scripts until declared overrides are installed
        # (homeboy#18302). Overrides resolve against the component, not a
        # hoisted dependency root. Command strings are extension-owned argv
        # from the fixed allowlist above.
        # shellcheck disable=SC2086
        homeboy_npm_install_with_local_workspace "$HOMEBOY_PROJECT_DEPENDENCY_ROOT" "$HOMEBOY_PROJECT_ROOT" "${DEPS_RUNNER_DIR}/../../.." $command
        return
    fi
    # Command strings are extension-owned package-manager argv selected from a
    # fixed allowlist above; run through the shell so flags stay readable.
    $command
    # Resolve overrides against the component, not a hoisted dependency root.
    homeboy_apply_local_workspace_install "$HOMEBOY_PROJECT_ROOT" "${DEPS_RUNNER_DIR}/../../.."
}

case "$ACTION" in
    status)
        emit_status
        ;;
    install-command)
        emit_install_command
        ;;
    reusable)
        # npm writes this witness after completing an install. Without a known
        # witness (including other managers), conservatively install as before.
        [ "$HOMEBOY_PROJECT_PACKAGE_MANAGER" = npm ] || exit 1
        [ "${#LOCKFILES[@]}" -eq 1 ] || exit 1
        witness="${HOMEBOY_PROJECT_DEPENDENCY_ROOT}/node_modules/.package-lock.json"
        [ -f "$witness" ] || exit 1
        [ ! "${HOMEBOY_PROJECT_DEPENDENCY_ROOT}/${LOCKFILES[0]}" -nt "$witness" ] || exit 1
        [ ! "${HOMEBOY_PROJECT_DEPENDENCY_ROOT}/package.json" -nt "$witness" ] || exit 1
        ;;
    install)
        run_install
        ;;
    update)
        echo "nodejs deps update is not implemented" >&2
        exit 64
        ;;
    *)
        echo "unknown nodejs deps action: $ACTION" >&2
        exit 64
        ;;
esac
