#!/usr/bin/env bash
set -euo pipefail

TMPDIR="$(cd "$(mktemp -d)" && pwd -P)"
trap 'rm -rf "${TMPDIR}"' EXIT

SOURCE_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
NODE_BIN_DIR="$(dirname "$(command -v node)")"
FAKE_BIN="${TMPDIR}/bin"
HOME_DIR="${TMPDIR}/home"
EXTENSION_DIR="${TMPDIR}/extension"
GENERATION_ROOT="${TMPDIR}/runtime-generation"
ROOT_DIR="${GENERATION_ROOT}/setup-source/wordpress"
GITHUB_ENV_FILE="${TMPDIR}/github-env"
SOURCE_GITHUB_ENV_FILE="${TMPDIR}/source-github-env"
MISSING_RELEASE_GITHUB_ENV_FILE="${TMPDIR}/missing-release-github-env"
OVERRIDE_GITHUB_ENV_FILE="${TMPDIR}/override-github-env"
ARTIFACT_ROOT="${TMPDIR}/artifact-root"
ARTIFACT_PATH="${TMPDIR}/wp-codebox-cli-linux-x64.tar.gz"
UPDATE_CALLS="${TMPDIR}/update-calls"
export UPDATE_CALLS

mkdir -p "${FAKE_BIN}" "${HOME_DIR}" "${EXTENSION_DIR}/scripts/build" "${ROOT_DIR}" "${ARTIFACT_ROOT}/wp-codebox-cli/bin" "${ARTIFACT_ROOT}/wp-codebox-cli/node_modules/@automattic/wp-codebox-core/dist" "${ARTIFACT_ROOT}/wp-codebox-cli/node_modules/sharp"

# Setup executes from a copied, self-contained extension before its final
# installation directory exists.
cp -R "${SOURCE_ROOT}/scripts" "${ROOT_DIR}/scripts"
cp -R "${SOURCE_ROOT}/lib" "${ROOT_DIR}/lib"
cp -R "${SOURCE_ROOT}/wp-codebox-runtime" "${ROOT_DIR}/wp-codebox-runtime"
cp "${SOURCE_ROOT}/wordpress.json" "${ROOT_DIR}/wordpress.json"

for missing_sibling in "${GENERATION_ROOT}/extensions/wordpress" "${GENERATION_ROOT}/wordpress"; do
    if [ -e "${missing_sibling}" ]; then
        echo "Setup generation fixture must not contain preinstalled sibling: ${missing_sibling}" >&2
        exit 1
    fi
done

# Runtime selection is WordPress-owned and ships in the extension's own lib, so
# no shared pre-install shim stands in for it. The sibling assertions above are
# the remaining pre-install invariant.

cat > "${EXTENSION_DIR}/scripts/build/persist-wp-codebox-overrides.mjs" <<'NODE'
#!/usr/bin/env node
process.exit(0);
NODE

cat > "${ARTIFACT_ROOT}/wp-codebox-cli/bin/wp-codebox" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [ "${1:-}" = "--version" ]; then
    printf '%s\n' "${FAKE_WP_CODEBOX_VERSION-0.21.0}"
    exit 0
fi
if [ "${1:-}" = "runtime" ] && [ "${2:-}" = "descriptor" ] && [ "${3:-}" = "--json" ]; then
    if [ -n "${FAKE_RELEASE_DESCRIPTOR_LOG:-}" ]; then
        printf '%s\n' "$0" >> "${FAKE_RELEASE_DESCRIPTOR_LOG}"
    fi
    if [ "${FAKE_RELEASE_CAPABILITY_MISSING:-}" = 1 ]; then
        printf '%s\n' '{"schema":"wp-codebox/runtime-descriptor/v1"}'
        exit 0
    fi
    printf '%s\n' '{"schema":"wp-codebox/runtime-descriptor/v1","readiness":{"status":"available","browserRuntime":{"status":"ready"}},"contractManifest":{"schemas":{"runtimeBoundary":{"browserContainedSiteOpen":"wp-codebox/browser-contained-site-open/v1"}}}}'
    exit 0
fi
if [ "${1:-}" = "doctor" ] && [ "${2:-}" = "--json" ]; then
    version="${FAKE_WP_CODEBOX_VERSION-0.21.0}"
    printf '{"schema":"wp-codebox/doctor/v1","status":"ok","checks":[{"id":"wp-codebox.source","status":"ok","message":"packaged provenance verified","details":{"provenance":{"schema":"wp-codebox/cli-build-provenance/v1","package":{"name":"@automattic/wp-codebox-cli","version":"%s"},"dist":{"sha256":"release-dist"},"git":{}}}}]}\n' "${version}"
    exit 0
fi
printf '%s\n' 'wp-codebox release stub'
SH
chmod +x "${ARTIFACT_ROOT}/wp-codebox-cli/bin/wp-codebox"
printf '%s\n' 'module.exports = { fixture: true };' > "${ARTIFACT_ROOT}/wp-codebox-cli/node_modules/@automattic/wp-codebox-core/dist/index.js"
printf '%s\n' 'module.exports = { runtimeContractManifest() { return {}; } };' > "${ARTIFACT_ROOT}/wp-codebox-cli/node_modules/@automattic/wp-codebox-core/dist/contracts.js"
printf '%s\n' 'module.exports = require("./native.js");' > "${ARTIFACT_ROOT}/wp-codebox-cli/node_modules/sharp/index.js"
printf '%s\n' 'module.exports = { native: true };' > "${ARTIFACT_ROOT}/wp-codebox-cli/node_modules/sharp/native.js"
tar -czf "${ARTIFACT_PATH}" -C "${ARTIFACT_ROOT}" wp-codebox-cli

cat > "${FAKE_BIN}/curl" <<SH
#!/usr/bin/env bash
set -euo pipefail

if [ -n "\${FAKE_CURL_PROBE_LOG:-}" ] && [ "\$#" -ge 2 ] && [ "\${1}" = "-fsIL" ]; then
    printf '%s\n' "\${2}" >> "\${FAKE_CURL_PROBE_LOG}"
fi

if [ "\${FAKE_WP_CODEBOX_RELEASE_MISSING:-}" = "1" ]; then
    if [ "\$#" -ge 2 ] && [ "\${1}" = "-fsIL" ]; then
        exit 22
    fi

    printf 'unexpected download after missing release probe: %s\n' "\$*" >&2
    exit 1
fi

if [ "\$#" -ge 2 ] && [ "\${1}" = "-fsIL" ]; then
    exit 0
fi

out=""
resume=0
prev=""
for arg in "\$@"; do
    [ "\${prev}" = "-o" ] && out="\${arg}"
    [ "\${prev}" = "-C" ] && [ "\${arg}" = "-" ] && resume=1
    prev="\${arg}"
done
if [ -z "\${out}" ]; then
    printf 'unexpected curl invocation: %s\n' "\$*" >&2
    exit 1
fi

# Like curl: \`-C -\` continues an existing file, otherwise it starts over.
# FAKE_CURL_INTERRUPT_ONCE cuts the first transfer off after a prefix.
have=0
if [ "\${resume}" = "1" ] && [ -f "\${out}" ]; then
    have="\$(wc -c < "\${out}" | tr -d ' ')"
    [ -n "\${FAKE_CURL_LOG:-}" ] && printf 'resumed from %s\n' "\${have}" >> "\${FAKE_CURL_LOG}"
else
    : > "\${out}"
fi
if [ -n "\${FAKE_CURL_INTERRUPT_ONCE:-}" ] && [ ! -e "\${FAKE_CURL_INTERRUPT_ONCE}" ]; then
    : > "\${FAKE_CURL_INTERRUPT_ONCE}"
    head -c 100 "${ARTIFACT_PATH}" > "\${out}"
    exit 18
fi
tail -c +"\$((have + 1))" "${ARTIFACT_PATH}" >> "\${out}"
SH
chmod +x "${FAKE_BIN}/curl"

cat > "${ROOT_DIR}/scripts/build/update-wp-codebox-cache.sh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail

source=""
ref=""
cache_dir=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --source) source="$2"; shift 2 ;;
        --ref) ref="$2"; shift 2 ;;
        --cache-dir) cache_dir="$2"; shift 2 ;;
        *) shift ;;
    esac
done

if [ -n "${FAKE_EXPECT_WP_CODEBOX_CLI+x}" ] && [ "${WP_CODEBOX_CLI:-}" != "${FAKE_EXPECT_WP_CODEBOX_CLI}" ]; then
    printf 'expected explicit external WP_CODEBOX_CLI to survive source fallback: %s\n' "${WP_CODEBOX_CLI:-}" >&2
    exit 1
fi
if [ -n "${FAKE_EXPECT_WP_CODEBOX_CORE_MODULE+x}" ] && [ "${WP_CODEBOX_CORE_MODULE:-}" != "${FAKE_EXPECT_WP_CODEBOX_CORE_MODULE}" ]; then
    printf 'expected explicit external WP_CODEBOX_CORE_MODULE to survive source fallback: %s\n' "${WP_CODEBOX_CORE_MODULE:-}" >&2
    exit 1
fi

printf '%s|%s|%s\n' "$source" "$ref" "$cache_dir" >> "$UPDATE_CALLS"
release_dir="${cache_dir}.releases/fixture.$$"
rm -rf "$cache_dir" "$release_dir"
mkdir -p "$release_dir"
if [ -d "$source/.git" ]; then
    git clone --quiet "$source" "$release_dir"
    git -C "$release_dir" checkout --quiet "$ref"
else
    git init --quiet "$release_dir"
    git -C "$release_dir" remote add origin "$source"
fi
git -C "$release_dir" config user.email smoke@example.com
git -C "$release_dir" config user.name Smoke
printf '%s\n' '{}' > "$release_dir/package-lock.json"
git -C "$release_dir" add package-lock.json
git -C "$release_dir" diff --cached --quiet || git -C "$release_dir" commit --quiet -m 'promoted source fixture'
source_sha="$(git -C "$release_dir" rev-parse HEAD)"

mkdir -p "$release_dir/node_modules/@automattic/wp-codebox-core/dist" "$release_dir/node_modules/sharp" "$release_dir/packages/cli/dist"
printf '%s\n' 'module.exports = { fixture: true };' > "$release_dir/node_modules/@automattic/wp-codebox-core/dist/index.js"
printf '%s\n' 'module.exports = { runtimeContractManifest() { return {}; } };' > "$release_dir/node_modules/@automattic/wp-codebox-core/dist/contracts.js"
printf '%s\n' 'module.exports = require("./native.js");' > "$release_dir/node_modules/sharp/index.js"
printf '%s\n' 'module.exports = { native: true };' > "$release_dir/node_modules/sharp/native.js"
cat > "$release_dir/packages/cli/dist/index.js" <<'NODE'
#!/usr/bin/env node
if (process.argv.includes('--version')) { process.stdout.write(process.env.FAKE_WP_CODEBOX_SOURCE_VERSION ?? '0.21.0'); process.exit(0); }
if (process.argv.slice(-3).join(' ') === 'runtime descriptor --json') { process.stdout.write(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } })); process.exit(0); }
if (process.argv.includes('doctor') && process.argv.includes('--json')) {
  const identity = JSON.parse(require('node:fs').readFileSync(require('node:path').join(__dirname, '../../../.homeboy-runtime-identity.json'), 'utf8'));
  const ref = identity.source_ref;
  const commit = identity.source_sha;
  process.stdout.write(JSON.stringify({ schema: 'wp-codebox/doctor/v1', status: 'ok', checks: [{ id: 'wp-codebox.source', status: 'ok', message: 'source provenance verified; no configured upstream is available and remote fetch was not attempted', details: { provenance: { schema: 'wp-codebox/cli-build-provenance/v1', package: { name: '@automattic/wp-codebox-cli', version: process.env.FAKE_WP_CODEBOX_SOURCE_VERSION ?? '0.21.0' }, dist: { sha256: 'source-dist' }, git: { ref, commit } }, git: { evidence: 'unavailable', reason: 'no configured upstream', remoteFetch: 'not-attempted' } } }] }) + '\n');
  process.exit(0);
}
console.log('wp-codebox source stub');
NODE
chmod +x "$release_dir/packages/cli/dist/index.js"
cli_sha256="$(shasum -a 256 "$release_dir/packages/cli/dist/index.js" | awk '{print $1}')"
printf '%s\n' "{\"schema\":\"homeboy/wp-codebox-managed-runtime-identity/v1\",\"source_ref\":\"$ref\",\"source_sha\":\"$source_sha\",\"cli_sha256\":\"$cli_sha256\",\"required_capabilities\":[\"wp-codebox/browser-contained-site-open/v1\"]}" > "$release_dir/.homeboy-runtime-identity.json"
ln -s "$release_dir" "$cache_dir"
SH
chmod +x "${ROOT_DIR}/scripts/build/update-wp-codebox-cache.sh"

cat > "${FAKE_BIN}/npm" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" == "ci --quiet --no-fund --no-audit" ]]
printf '%s\n' "$*" >> "${FAKE_NPM_CALLS}"
# Exercise setup's lockfile restoration on both success and failure.
printf '%s\n' 'rewritten by npm' > package-lock.json
[[ "${FAKE_NPM_FAIL:-0}" != 1 ]]
rm -rf node_modules
mkdir node_modules
SH
chmod +x "${FAKE_BIN}/npm"
export FAKE_NPM_CALLS="${TMPDIR}/npm-calls"
printf '%s\n' '{}' > "${EXTENSION_DIR}/package.json"
printf '%s\n' '{}' > "${EXTENSION_DIR}/package-lock.json"

npm_setup() (
    cd "${EXTENSION_DIR}"
    HOME="${HOME_DIR}" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="https://example.test/wp-codebox-cli-linux-x64.tar.gz" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "$1"
)
FAKE_RELEASE_DESCRIPTOR_LOG="${TMPDIR}/fresh-descriptors" npm_setup "${TMPDIR}/setup.out"

if ! grep -q 'WordPress extension setup complete.' "${TMPDIR}/setup.out"; then
    echo "Expected copied-generation setup to complete without a preinstalled WordPress sibling" >&2
    cat "${TMPDIR}/setup.out" >&2
    exit 1
fi

if ! grep -q '^HOMEBOY_WP_CODEBOX_BIN=' "${GITHUB_ENV_FILE}"; then
    echo "Expected setup to export HOMEBOY_WP_CODEBOX_BIN" >&2
    exit 1
fi

if ! grep -q '^HOMEBOY_WP_CODEBOX_CORE_MODULE=' "${GITHUB_ENV_FILE}"; then
    echo "Expected setup to export HOMEBOY_WP_CODEBOX_CORE_MODULE" >&2
    exit 1
fi

wp_codebox_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"

if [ ! -x "${wp_codebox_bin}" ]; then
    echo "Expected wp-codebox wrapper to be executable" >&2
    exit 1
fi

if [ "$("${wp_codebox_bin}")" != "wp-codebox release stub" ]; then
    echo "Expected wp-codebox wrapper to execute release artifact CLI" >&2
    exit 1
fi

release_identity="${HOME_DIR}/.cache/homeboy/wp-codebox/managed-release-identity.json"
release_cli_hash="$(shasum -a 256 "${wp_codebox_bin}" | awk '{print $1}')"
assert_release_capability_proof() {
    jq -e --arg hash "${release_cli_hash}" '
        .version == "0.21.0" and .dist_sha256 == "release-dist" and
        .cli_sha256 == $hash and
        .required_capabilities == ["wp-codebox/browser-contained-site-open/v1"]
    ' "${release_identity}" >/dev/null
}
assert_release_capability_proof
[ "$(wc -l < "${TMPDIR}/fresh-descriptors")" -eq 1 ]

for setup_case in matching changed-lock missing-tree failed-install retry; do
    case "${setup_case}" in
        matching) expected_calls=1 ;;
        changed-lock)
            printf '%s\n' '{"lockfileVersion":3}' > "${EXTENSION_DIR}/package-lock.json"
            expected_calls=2
            ;;
        missing-tree)
            rm -rf "${EXTENSION_DIR}/node_modules"
            expected_calls=3
            ;;
        failed-install)
            printf '%s\n' '{"lockfileVersion":2}' > "${EXTENSION_DIR}/package-lock.json"
            expected_calls=4
            ;;
        retry) expected_calls=5 ;;
    esac

    cp "${EXTENSION_DIR}/package-lock.json" "${TMPDIR}/expected-package-lock.json"
    if [[ "${setup_case}" == failed-install ]]; then
        FAKE_NPM_FAIL=1 npm_setup "${TMPDIR}/npm-setup.out"
        grep -q 'Warning: npm ci failed' "${TMPDIR}/npm-setup.out"
        [[ ! -e "${EXTENSION_DIR}/node_modules/.homeboy-npm-ci" ]]
    else
        npm_setup "${TMPDIR}/npm-setup.out"
    fi
    if [[ "$(wc -l < "${FAKE_NPM_CALLS}")" -ne "${expected_calls}" ]]; then
        echo "Unexpected npm ci call count for ${setup_case}" >&2
        exit 1
    fi
    if [[ "${setup_case}" == matching ]]; then
        grep -q '^npm dependencies already current (lock [0-9a-f]\{8\})$' "${TMPDIR}/npm-setup.out"
    fi
    cmp "${TMPDIR}/expected-package-lock.json" "${EXTENSION_DIR}/package-lock.json"
    grep -q 'WordPress runtime helpers verified.' "${TMPDIR}/npm-setup.out"
done
rm "${EXTENSION_DIR}/package.json" "${EXTENSION_DIR}/package-lock.json"

# Release availability comes from the pinned release itself, not a platform
# list: a published asset installs the release artifact; an absent one selects
# the managed source ref before any download is attempted.
PUBLISHED_PIN="$(jq -r '.wp_codebox.ref' "${ROOT_DIR}/wordpress.json")"
for availability_case in published:release absent:source; do
    availability="${availability_case%%:*}"
    expected_stub="wp-codebox ${availability_case#*:} stub"
    availability_dir="${TMPDIR}/availability-${availability}"
    mkdir -p "${availability_dir}"
    (
        cd "${EXTENSION_DIR}"
        export HOME="${availability_dir}/home"
        export PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin"
        export GITHUB_ENV="${availability_dir}/github-env"
        export HOMEBOY_WP_CODEBOX_INSTALL_DIR="${availability_dir}/install"
        export FAKE_CURL_PROBE_LOG="${availability_dir}/probes"
        export FAKE_WP_CODEBOX_VERSION="${PUBLISHED_PIN#v}"
        export FAKE_WP_CODEBOX_SOURCE_VERSION="${PUBLISHED_PIN#v}"
        if [ "${availability}" = "absent" ]; then
            export FAKE_WP_CODEBOX_RELEASE_MISSING=1
        fi
        bash "${ROOT_DIR}/scripts/build/setup.sh" > "${availability_dir}/setup.out" 2>&1
    )
    availability_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${availability_dir}/github-env" | tail -n 1 | cut -d= -f2-)"
    if [ "$(PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" "${availability_bin}")" != "${expected_stub}" ]; then
        echo "Expected ${availability} release artifact to install '${expected_stub}'" >&2
        cat "${availability_dir}/setup.out" >&2
        exit 1
    fi
    if ! grep -q "^https://github.com/Automattic/wp-codebox/releases/download/${PUBLISHED_PIN}/wp-codebox-cli-.*\.tar\.gz$" "${availability_dir}/probes"; then
        echo "Expected setup to probe the pinned release asset for availability" >&2
        cat "${availability_dir}/probes" >&2
        exit 1
    fi
    if [ "${availability}" = "absent" ] && ! grep -q "WP Codebox publishes no release artifact for .*; using managed source ref ${PUBLISHED_PIN}" "${availability_dir}/setup.out"; then
        echo "Expected an absent release artifact to select the managed source ref" >&2
        cat "${availability_dir}/setup.out" >&2
        exit 1
    fi
done

# A runnable global workspace package must not shadow an already-current
# managed release, and the no-op path must not contact the release authority.
GLOBAL_BIN="${TMPDIR}/global-bin"
CURRENT_GITHUB_ENV_FILE="${TMPDIR}/current-github-env"
mkdir -p "${GLOBAL_BIN}"
cat > "${GLOBAL_BIN}/wp-codebox" <<'SH'
#!/usr/bin/env bash
if [ "${1:-}" = "--version" ]; then printf '%s\n' '0.21.0'; exit 0; fi
if [ "${1:-}" = "doctor" ]; then
    printf '%s\n' '{"schema":"wp-codebox/doctor/v1","status":"ok","checks":[{"id":"wp-codebox.source","status":"ok","message":"stale packaged provenance","details":{"provenance":{"schema":"wp-codebox/cli-build-provenance/v1","package":{"name":"@automattic/wp-codebox-cli","version":"0.21.0"},"dist":{"sha256":"stale-global-dist"},"git":{}}}}]}'
    exit 0
fi
printf '%s\n' 'stale global wp-codebox'
SH
chmod +x "${GLOBAL_BIN}/wp-codebox"

(
    jq 'del(.cli_sha256, .required_capabilities)' "${release_identity}" > "${release_identity}.old"
    mv "${release_identity}.old" "${release_identity}"
    cd "${EXTENSION_DIR}"
    export HOME="${HOME_DIR}"
    export PATH="${GLOBAL_BIN}:${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin"
    export GITHUB_ENV="${CURRENT_GITHUB_ENV_FILE}"
    export HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="https://example.test/wp-codebox-cli-linux-x64.tar.gz"
    export FAKE_RELEASE_DESCRIPTOR_LOG="${TMPDIR}/warm-descriptors"
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/current-setup.out"
    assert_release_capability_proof
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/current-reuse.out"
    grep -q 'WP Codebox managed release is already current' "${TMPDIR}/current-reuse.out"
    [ "$(wc -l < "${FAKE_RELEASE_DESCRIPTOR_LOG}")" -eq 1 ]
)

current_wp_codebox_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${CURRENT_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
if [ "${current_wp_codebox_bin}" != "${HOME_DIR}/.cache/homeboy/wp-codebox/release/wp-codebox-cli/bin/wp-codebox" ]; then
    echo "Expected current managed release to win over stale global CLI, got: ${current_wp_codebox_bin}" >&2
    cat "${TMPDIR}/current-setup.out" >&2
    exit 1
fi
if ! grep -q 'WP Codebox managed release is already current' "${TMPDIR}/current-setup.out" || grep -q 'Installing WP Codebox CLI' "${TMPDIR}/current-setup.out"; then
    echo "Expected an already-current managed release to be a no-op" >&2
    cat "${TMPDIR}/current-setup.out" >&2
    exit 1
fi

(
    cd "${EXTENSION_DIR}"
    HOME="${HOME_DIR}" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${SOURCE_GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_INSTALL_MODE="source" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${TMPDIR}/source-install" \
    HOMEBOY_WP_CODEBOX_SOURCE="https://example.test/wp-codebox.git" \
    HOMEBOY_WP_CODEBOX_REF="main" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/source-setup.out"
)

source_wp_codebox_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${SOURCE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
source_wp_codebox_core_module="$(grep '^HOMEBOY_WP_CODEBOX_CORE_MODULE=' "${SOURCE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"

if [ "$(PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" "${source_wp_codebox_bin}")" != "wp-codebox source stub" ]; then
    echo "Expected source fallback wrapper to execute built CLI" >&2
    exit 1
fi

if [ "${source_wp_codebox_bin}" != "${TMPDIR}/source-install/source/packages/cli/dist/index.js" ]; then
    echo "Expected source fallback to export the built WP Codebox CLI, got: ${source_wp_codebox_bin}" >&2
    exit 1
fi

if [ ! -f "${source_wp_codebox_core_module}" ]; then
    echo "Expected source fallback to export built runtime core module" >&2
    exit 1
fi

if [ ! -L "${TMPDIR}/source-install/source" ]; then
    echo "Expected setup to consume the updater's stable source pointer" >&2
    exit 1
fi
if ! grep -q "^https://example.test/wp-codebox.git|main|${TMPDIR}/source-install/source$" "${UPDATE_CALLS}"; then
    echo "Expected source fallback to delegate source, ref, and cache path to the updater" >&2
    cat "${UPDATE_CALLS}" >&2
    exit 1
fi

# Resolve a caller-relative local source before delegation. The updater always
# receives one authority independent of its candidate checkout location.
RELATIVE_SOURCE="-requested-wp-codebox.git"
RELATIVE_SOURCE_PATH="${EXTENSION_DIR}/${RELATIVE_SOURCE}"
RELATIVE_INSTALL_DIR="${TMPDIR}/relative-source-install"
RELATIVE_GITHUB_ENV_FILE="${TMPDIR}/relative-source-github-env"
mkdir -p "${RELATIVE_SOURCE_PATH}"
(
    cd "${EXTENSION_DIR}"
    HOME="${TMPDIR}/relative-source-home" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${RELATIVE_GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_INSTALL_MODE="source" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${RELATIVE_INSTALL_DIR}" \
    HOMEBOY_WP_CODEBOX_SOURCE="${RELATIVE_SOURCE}" \
    HOMEBOY_WP_CODEBOX_REF="main" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/relative-source-setup.out"
)

if ! grep -q "^${RELATIVE_SOURCE_PATH}|main|${RELATIVE_INSTALL_DIR}/source$" "${UPDATE_CALLS}"; then
    echo "Expected setup to resolve the caller-relative source before updater delegation" >&2
    cat "${UPDATE_CALLS}" >&2
    exit 1
fi

# An older release artifact is never accepted just because it responds to
# `commands`: setup must continue through its existing source provider path.
OLD_RELEASE_GITHUB_ENV_FILE="${TMPDIR}/old-release-github-env"
(
    cd "${EXTENSION_DIR}"
    HOME="${TMPDIR}/old-release-home" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${OLD_RELEASE_GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${TMPDIR}/old-release-install" \
    HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="https://example.test/wp-codebox-cli-linux-x64.tar.gz" \
    FAKE_WP_CODEBOX_VERSION="0.20.1" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/old-release-setup.out" 2>&1
)

old_release_wp_codebox_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${OLD_RELEASE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
old_release_wp_codebox_core_module="$(grep '^HOMEBOY_WP_CODEBOX_CORE_MODULE=' "${OLD_RELEASE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
if [ "${old_release_wp_codebox_bin}" != "${TMPDIR}/old-release-install/source/packages/cli/dist/index.js" ]; then
    echo "Expected incompatible release runtime to be repaired through source setup, got: ${old_release_wp_codebox_bin}" >&2
    cat "${TMPDIR}/old-release-setup.out" >&2
    exit 1
fi

if [ "${old_release_wp_codebox_core_module}" != "${TMPDIR}/old-release-install/source/node_modules/@automattic/wp-codebox-core/dist/contracts.js" ]; then
    echo "Expected incompatible release fallback to export the source WP Codebox core module, got: ${old_release_wp_codebox_core_module}" >&2
    cat "${TMPDIR}/old-release-setup.out" >&2
    exit 1
fi

if ! grep -q 'wp_codebox_version_too_old' "${TMPDIR}/old-release-setup.out"; then
    echo "Expected incompatible release runtime to report the adapter version preflight" >&2
    cat "${TMPDIR}/old-release-setup.out" >&2
    exit 1
fi

# A runtime without a parseable version is equally unsafe to dispatch. Setup
# repairs the release through the configured source provider before tests run.
MISSING_VERSION_GITHUB_ENV_FILE="${TMPDIR}/missing-version-github-env"
(
    cd "${EXTENSION_DIR}"
    HOME="${TMPDIR}/missing-version-home" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${MISSING_VERSION_GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${TMPDIR}/missing-version-install" \
    HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="https://example.test/wp-codebox-cli-linux-x64.tar.gz" \
    FAKE_WP_CODEBOX_VERSION="" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/missing-version-setup.out" 2>&1
)

missing_version_wp_codebox_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${MISSING_VERSION_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
if [ "${missing_version_wp_codebox_bin}" != "${TMPDIR}/missing-version-install/source/packages/cli/dist/index.js" ]; then
    echo "Expected release without a version to be repaired through source setup, got: ${missing_version_wp_codebox_bin}" >&2
    cat "${TMPDIR}/missing-version-setup.out" >&2
    exit 1
fi

if ! grep -q 'provenance_identity_incomplete' "${TMPDIR}/missing-version-setup.out"; then
    echo "Expected release without an immutable version identity to report the provenance rejection" >&2
    cat "${TMPDIR}/missing-version-setup.out" >&2
    exit 1
fi

# A release missing the browser capability cannot write a capability proof.
# Seed a matching proof without an installed CLI to exercise replacement too.
NO_CAPABILITY_INSTALL="${TMPDIR}/no-capability-install"
mkdir -p "${NO_CAPABILITY_INSTALL}"
cp "${release_identity}" "${NO_CAPABILITY_INSTALL}/managed-release-identity.json"
(
    cd "${EXTENSION_DIR}"
    HOME="${TMPDIR}/no-capability-home" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${TMPDIR}/no-capability-github-env" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${NO_CAPABILITY_INSTALL}" \
    HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="https://example.test/wp-codebox-cli-linux-x64.tar.gz" \
    FAKE_RELEASE_CAPABILITY_MISSING=1 \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/no-capability-setup.out" 2>&1
)
grep -q 'wp_codebox_browser_preview_capability_missing' "${TMPDIR}/no-capability-setup.out"
grep -qx "HOMEBOY_WP_CODEBOX_BIN=${NO_CAPABILITY_INSTALL}/source/packages/cli/dist/index.js" "${TMPDIR}/no-capability-github-env"
[ ! -e "${NO_CAPABILITY_INSTALL}/managed-release-identity.json" ]

# A configured source that cannot meet the manifest minimum must fail during
# setup with the same operator repair command used by the test adapter.
SOURCE_MINIMUM_ERROR="${TMPDIR}/source-minimum.err"
if (
    cd "${EXTENSION_DIR}"
    HOME="${TMPDIR}/source-minimum-home" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    HOMEBOY_WP_CODEBOX_INSTALL_MODE="source" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${TMPDIR}/source-minimum-install" \
    FAKE_WP_CODEBOX_SOURCE_VERSION="0.20.1" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" >/dev/null 2> "${SOURCE_MINIMUM_ERROR}"
); then
    echo "An incompatible configured source runtime must fail setup" >&2
    exit 1
fi

if ! grep -q 'WP Codebox wp_codebox_version_too_old: required >=0.21.0, observed 0.20.1' "${SOURCE_MINIMUM_ERROR}" || ! grep -q 'Run homeboy extension setup wordpress\.' "${SOURCE_MINIMUM_ERROR}"; then
    echo "Expected exact WP Codebox minimum-version repair command" >&2
    cat "${SOURCE_MINIMUM_ERROR}" >&2
    exit 1
fi

if ! grep -q '^WP_CODEBOX_SOURCE_REF=main$' "${SOURCE_GITHUB_ENV_FILE}"; then
    echo "Expected source fallback to export the requested WP Codebox ref" >&2
    cat "${SOURCE_GITHUB_ENV_FILE}" >&2
    exit 1
fi

promoted_source_sha="$(git -C "${TMPDIR}/source-install/source" rev-parse HEAD)"
if ! grep -q "^WP_CODEBOX_SOURCE_SHA=${promoted_source_sha}$" "${SOURCE_GITHUB_ENV_FILE}"; then
    echo "Expected source fallback to export the resolved WP Codebox SHA" >&2
    cat "${SOURCE_GITHUB_ENV_FILE}" >&2
    exit 1
fi

# Cached native-runtime regression: `commands` can succeed while a lazy native
# dependency is unavailable. Setup must probe sharp and rebuild from the source
# lockfile instead of trusting the cached node_modules tree.
COLD_HOME="${TMPDIR}/cold-home"
COLD_INSTALL_DIR="${TMPDIR}/cold-install"
COLD_GITHUB_ENV_FILE="${TMPDIR}/cold-github-env"
COLD_BIN="${COLD_HOME}/.local/bin/wp-codebox"

mkdir -p \
    "${COLD_HOME}/.local/bin" \
    "${COLD_INSTALL_DIR}/source/node_modules/@automattic/wp-codebox-core/dist"

cat > "${COLD_BIN}" <<'SH'
#!/usr/bin/env bash
printf '%s\n' 'wp-codebox cached stub'
SH
chmod +x "${COLD_BIN}"
printf '%s\n' 'module.exports = { fixture: true };' > "${COLD_INSTALL_DIR}/source/node_modules/@automattic/wp-codebox-core/dist/index.js"
printf '%s\n' 'module.exports = { runtimeContractManifest() { return {}; } };' > "${COLD_INSTALL_DIR}/source/node_modules/@automattic/wp-codebox-core/dist/contracts.js"
mkdir -p "${COLD_INSTALL_DIR}/source/node_modules/sharp"
printf '%s\n' 'module.exports = require("./native.js");' > "${COLD_INSTALL_DIR}/source/node_modules/sharp/index.js"

(
    cd "${EXTENSION_DIR}"
    HOME="${COLD_HOME}" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${COLD_GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_BIN="${COLD_BIN}" \
    HOMEBOY_WP_CODEBOX_CORE_MODULE="${COLD_INSTALL_DIR}/source/packages/runtime-core/dist/index.js" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${COLD_INSTALL_DIR}" \
    FAKE_WP_CODEBOX_RELEASE_MISSING="1" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/cold-setup.out"
)

if ! grep -q '^HOMEBOY_WP_CODEBOX_CORE_MODULE=' "${COLD_GITHUB_ENV_FILE}"; then
    echo "Expected cold-cache setup to re-derive and export HOMEBOY_WP_CODEBOX_CORE_MODULE" >&2
    cat "${TMPDIR}/cold-setup.out" >&2
    exit 1
fi

cold_core_module="$(grep '^HOMEBOY_WP_CODEBOX_CORE_MODULE=' "${COLD_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
if [ "${cold_core_module}" != "${COLD_INSTALL_DIR}/source/node_modules/@automattic/wp-codebox-core/dist/contracts.js" ]; then
    echo "Expected cold-cache setup to rebuild and export the runtime core module, got: ${cold_core_module}" >&2
    exit 1
fi

if ! grep -q 'Installing WP Codebox CLI' "${TMPDIR}/cold-setup.out"; then
    echo "Broken cached runtime must be rebuilt instead of reused" >&2
    cat "${TMPDIR}/cold-setup.out" >&2
    exit 1
fi

if ! node -e 'require(require.resolve("sharp", { paths: [ process.argv[1] ] }));' "${COLD_INSTALL_DIR}/source"; then
    echo "Expected source hydration to restore the cached native runtime dependency" >&2
    exit 1
fi

EXTERNAL_CORE_ERROR="${TMPDIR}/external-core.err"
if (
    cd "${EXTENSION_DIR}"
    HOME="${COLD_HOME}" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${COLD_INSTALL_DIR}" \
    HOMEBOY_WP_CODEBOX_CORE_MODULE="${TMPDIR}/external/missing-core.js" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" >/dev/null 2> "${EXTERNAL_CORE_ERROR}"
); then
    echo "Missing external WP Codebox core overrides must fail closed" >&2
    exit 1
fi

if ! grep -q 'Explicit WP Codebox core module override is not a file' "${EXTERNAL_CORE_ERROR}"; then
    echo "Expected an explicit external core override diagnostic" >&2
    cat "${EXTERNAL_CORE_ERROR}" >&2
    exit 1
fi

STALE_ROOT="${TMPDIR}/stale-wp-codebox"
CURRENT_ROOT="${TMPDIR}/wp-codebox-main-current"
mkdir -p \
    "${STALE_ROOT}/packages/cli/dist" \
    "${STALE_ROOT}/packages/runtime-core/dist" \
    "${CURRENT_ROOT}/packages/cli/dist" \
    "${CURRENT_ROOT}/packages/runtime-core/dist" \
    "${CURRENT_ROOT}/node_modules/sharp"

cat > "${STALE_ROOT}/packages/cli/dist/index.js" <<'NODE'
#!/usr/bin/env node
console.log('stale wp-codebox');
NODE
chmod +x "${STALE_ROOT}/packages/cli/dist/index.js"
printf '%s\n' 'module.exports = { runtimeContractManifest() { return { fixture: "stale" }; } };' > "${STALE_ROOT}/packages/runtime-core/dist/index.js"

cat > "${CURRENT_ROOT}/packages/cli/dist/index.js" <<'NODE'
#!/usr/bin/env node
if (process.argv.includes('--version')) { process.stdout.write('0.21.0'); process.exit(0); }
if (process.argv.slice(-3).join(' ') === 'runtime descriptor --json') { process.stdout.write(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } })); process.exit(0); }
if (process.argv.includes('doctor') && process.argv.includes('--json')) {
  process.stdout.write(JSON.stringify({ schema: 'wp-codebox/doctor/v1', status: 'ok', checks: [{ id: 'wp-codebox.source', status: 'ok', message: 'packaged provenance verified', details: { provenance: { schema: 'wp-codebox/cli-build-provenance/v1', package: { name: '@automattic/wp-codebox-cli', version: '0.21.0' }, dist: { sha256: 'override-dist' }, git: {} } } }] }) + '\n');
  process.exit(0);
}
console.log('current wp-codebox');
NODE
chmod +x "${CURRENT_ROOT}/packages/cli/dist/index.js"
printf '%s\n' 'module.exports = { runtimeContractManifest() { return { fixture: "current" }; } };' > "${CURRENT_ROOT}/packages/runtime-core/dist/index.js"
printf '%s\n' 'module.exports = require("./native.js");' > "${CURRENT_ROOT}/node_modules/sharp/index.js"
printf '%s\n' 'module.exports = { native: true };' > "${CURRENT_ROOT}/node_modules/sharp/native.js"

OVERRIDE_INSTALL_DIR="${TMPDIR}/override-install"
OVERRIDE_DOWNLOAD_URL="https://example.test/override-wp-codebox-cli-linux-x64.tar.gz"
mkdir -p "${OVERRIDE_INSTALL_DIR}"
node -e 'const { createHash } = require("node:crypto"); const fs = require("node:fs"); fs.writeFileSync(process.argv[2], JSON.stringify({ schema: "homeboy-wordpress/wp-codebox-managed-release/v1", authority_sha256: createHash("sha256").update(process.argv[1]).digest("hex"), version: "0.21.0", dist_sha256: "override-dist" }));' "${OVERRIDE_DOWNLOAD_URL}" "${OVERRIDE_INSTALL_DIR}/managed-release-identity.json"

(
    cd "${EXTENSION_DIR}"
    HOME="${HOME_DIR}" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${OVERRIDE_GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${OVERRIDE_INSTALL_DIR}" \
    HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="${OVERRIDE_DOWNLOAD_URL}" \
    HOMEBOY_WP_CODEBOX_BIN="${STALE_ROOT}/packages/cli/dist/index.js" \
    HOMEBOY_WP_CODEBOX_CORE_MODULE="${STALE_ROOT}/packages/runtime-core/dist/index.js" \
    WP_CODEBOX_CLI="${CURRENT_ROOT}/packages/cli/dist/index.js" \
    WP_CODEBOX_CORE_MODULE="${CURRENT_ROOT}/packages/runtime-core/dist/index.js" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/override-setup.out"
)

override_wp_codebox_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${OVERRIDE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
override_wp_codebox_core_module="$(grep '^HOMEBOY_WP_CODEBOX_CORE_MODULE=' "${OVERRIDE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"

if [ "${override_wp_codebox_bin}" != "${CURRENT_ROOT}/packages/cli/dist/index.js" ]; then
    echo "Expected explicit WP_CODEBOX_CLI to replace stale configured CLI, got: ${override_wp_codebox_bin}" >&2
    cat "${TMPDIR}/override-setup.out" >&2
    exit 1
fi

if [ "${override_wp_codebox_core_module}" != "${CURRENT_ROOT}/packages/runtime-core/dist/index.js" ]; then
    echo "Expected explicit WP_CODEBOX_CORE_MODULE to replace stale configured core module, got: ${override_wp_codebox_core_module}" >&2
    cat "${TMPDIR}/override-setup.out" >&2
    exit 1
fi

if grep -q "${STALE_ROOT}" "${OVERRIDE_GITHUB_ENV_FILE}"; then
    echo "Explicit override reinstall must not export stale WP Codebox paths" >&2
    cat "${OVERRIDE_GITHUB_ENV_FILE}" >&2
    exit 1
fi

SOURCE_PRECEDENCE_HOME="${TMPDIR}/source-precedence-home"
SOURCE_PRECEDENCE_INSTALL_DIR="${TMPDIR}/source-precedence-install"
SOURCE_PRECEDENCE_GITHUB_ENV_FILE="${TMPDIR}/source-precedence-github-env"
SOURCE_PRECEDENCE_STALE_BIN="${SOURCE_PRECEDENCE_HOME}/.local/bin/wp-codebox"

mkdir -p "${SOURCE_PRECEDENCE_HOME}/.local/bin"
cat > "${SOURCE_PRECEDENCE_STALE_BIN}" <<'SH'
#!/usr/bin/env bash
printf '%s\n' 'stale configured wp-codebox'
SH
chmod +x "${SOURCE_PRECEDENCE_STALE_BIN}"

(
    cd "${EXTENSION_DIR}"
    HOME="${SOURCE_PRECEDENCE_HOME}" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${SOURCE_PRECEDENCE_GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_BIN="${SOURCE_PRECEDENCE_STALE_BIN}" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${SOURCE_PRECEDENCE_INSTALL_DIR}" \
    HOMEBOY_WP_CODEBOX_SOURCE="https://example.test/wp-codebox.git" \
    HOMEBOY_WP_CODEBOX_REF="main" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/source-precedence-setup.out"
)

source_precedence_wp_codebox_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${SOURCE_PRECEDENCE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"

if [ "${source_precedence_wp_codebox_bin}" != "${SOURCE_PRECEDENCE_INSTALL_DIR}/source/packages/cli/dist/index.js" ]; then
    echo "Expected HOMEBOY_WP_CODEBOX_SOURCE to replace stale configured CLI, got: ${source_precedence_wp_codebox_bin}" >&2
    cat "${TMPDIR}/source-precedence-setup.out" >&2
    exit 1
fi

if [ "$(PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" "${source_precedence_wp_codebox_bin}")" != "wp-codebox source stub" ]; then
    echo "Expected source-precedence setup to execute built WP Codebox CLI" >&2
    exit 1
fi

MISSING_RELEASE_INSTALL_DIR="${TMPDIR}/missing-release-install"
MISSING_RELEASE_RUNTIME_DIR="${MISSING_RELEASE_INSTALL_DIR}/release/wp-codebox-cli"
MISSING_RELEASE_HOME="${TMPDIR}/missing-release-home"
MISSING_RELEASE_WRAPPER="${MISSING_RELEASE_HOME}/.local/bin/wp-codebox"
mkdir -p "${MISSING_RELEASE_RUNTIME_DIR}/bin" "${MISSING_RELEASE_RUNTIME_DIR}/node_modules/@automattic/wp-codebox-core/dist"
cat > "${MISSING_RELEASE_RUNTIME_DIR}/bin/wp-codebox" <<'SH'
#!/usr/bin/env bash
if [ "${1:-}" = "--version" ]; then
    printf '%s\n' '0.20.1'
    exit 0
fi
printf '%s\n' 'persisted release wp-codebox'
SH
chmod +x "${MISSING_RELEASE_RUNTIME_DIR}/bin/wp-codebox"
printf '%s\n' 'module.exports = { runtimeContractManifest() { return { fixture: "persisted-release" }; } };' > "${MISSING_RELEASE_RUNTIME_DIR}/node_modules/@automattic/wp-codebox-core/dist/contracts.js"
mkdir -p "$(dirname "${MISSING_RELEASE_WRAPPER}")"
cat > "${MISSING_RELEASE_WRAPPER}" <<EOF
#!/usr/bin/env bash
exec "${MISSING_RELEASE_RUNTIME_DIR}/bin/wp-codebox" "\$@"
EOF
chmod +x "${MISSING_RELEASE_WRAPPER}"

(
    cd "${EXTENSION_DIR}"
    HOME="${MISSING_RELEASE_HOME}" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${MISSING_RELEASE_GITHUB_ENV_FILE}" \
    FAKE_WP_CODEBOX_RELEASE_MISSING="1" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${MISSING_RELEASE_INSTALL_DIR}" \
    HOMEBOY_WP_CODEBOX_BIN="${MISSING_RELEASE_WRAPPER}" \
    HOMEBOY_WP_CODEBOX_CORE_MODULE="${MISSING_RELEASE_RUNTIME_DIR}/node_modules/@automattic/wp-codebox-core/dist/contracts.js" \
    HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="https://example.test/wp-codebox-cli-linux-x64.tar.gz" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/missing-release-setup.out" 2> "${TMPDIR}/missing-release-setup.err"
)

missing_release_wp_codebox_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${MISSING_RELEASE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
missing_release_wp_codebox_core_module="$(grep '^HOMEBOY_WP_CODEBOX_CORE_MODULE=' "${MISSING_RELEASE_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"

if [ "$(PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" "${missing_release_wp_codebox_bin}")" != "wp-codebox source stub" ]; then
    echo "Expected missing release artifact to fall back to built CLI" >&2
    exit 1
fi

if [ "${missing_release_wp_codebox_bin}" != "${MISSING_RELEASE_INSTALL_DIR}/source/packages/cli/dist/index.js" ]; then
    echo "Expected missing release fallback to export the built WP Codebox CLI, got: ${missing_release_wp_codebox_bin}" >&2
    exit 1
fi

if [ "${missing_release_wp_codebox_core_module}" != "${MISSING_RELEASE_INSTALL_DIR}/source/node_modules/@automattic/wp-codebox-core/dist/contracts.js" ]; then
    echo "Expected missing release fallback to export the source WP Codebox core module, got: ${missing_release_wp_codebox_core_module}" >&2
    cat "${TMPDIR}/missing-release-setup.out" >&2
    exit 1
fi

if ! grep -q 'WP Codebox release artifact is unavailable from the configured authority' "${TMPDIR}/missing-release-setup.err"; then
    echo "Missing release artifact must use the source fallback" >&2
    cat "${TMPDIR}/missing-release-setup.err" >&2
    exit 1
fi

# Source fallback must not erase caller-owned CLI/core values outside its
# managed release cache. This runs under setup's `set -e`; the rejected release
# must still converge the source cache after the final preserved override makes
# the wrapper predicate return false.
EXTERNAL_CLI="${TMPDIR}/external/wp-codebox"
EXTERNAL_CORE_MODULE="${TMPDIR}/external/contracts.js"
EXTERNAL_CLI_GITHUB_ENV_FILE="${TMPDIR}/external-cli-github-env"
mkdir -p "$(dirname "${EXTERNAL_CLI}")"
cat > "${EXTERNAL_CLI}" <<'SH'
#!/usr/bin/env bash
if [ "${1:-}" = "--version" ]; then
    printf '%s\n' '0.20.1'
    exit 0
fi
printf '%s\n' 'external wp-codebox'
SH
chmod +x "${EXTERNAL_CLI}"
printf '%s\n' 'module.exports = { runtimeContractManifest() { return { fixture: "external" }; } };' > "${EXTERNAL_CORE_MODULE}"
(
    cd "${EXTENSION_DIR}"
    HOME="${TMPDIR}/external-cli-home" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${EXTERNAL_CLI_GITHUB_ENV_FILE}" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${TMPDIR}/external-cli-install" \
    HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="https://example.test/wp-codebox-cli-linux-x64.tar.gz" \
    FAKE_WP_CODEBOX_RELEASE_MISSING="1" \
    WP_CODEBOX_CLI="${EXTERNAL_CLI}" \
    WP_CODEBOX_CORE_MODULE="${EXTERNAL_CORE_MODULE}" \
    FAKE_EXPECT_WP_CODEBOX_CLI="${EXTERNAL_CLI}" \
    FAKE_EXPECT_WP_CODEBOX_CORE_MODULE="${EXTERNAL_CORE_MODULE}" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/external-cli-setup.out"
)

external_cli_source_bin="$(grep '^HOMEBOY_WP_CODEBOX_BIN=' "${EXTERNAL_CLI_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
if [ "${external_cli_source_bin}" != "${TMPDIR}/external-cli-install/source/packages/cli/dist/index.js" ]; then
    echo "Expected incompatible explicit external CLI to use source fallback, got: ${external_cli_source_bin}" >&2
    cat "${TMPDIR}/external-cli-setup.out" >&2
    exit 1
fi

external_cli_core_module="$(grep '^HOMEBOY_WP_CODEBOX_CORE_MODULE=' "${EXTERNAL_CLI_GITHUB_ENV_FILE}" | tail -n 1 | cut -d= -f2-)"
if [ "${external_cli_core_module}" != "${EXTERNAL_CORE_MODULE}" ]; then
    echo "Expected source fallback to preserve the explicit external core module, got: ${external_cli_core_module}" >&2
    cat "${TMPDIR}/external-cli-setup.out" >&2
    exit 1
fi

if [ ! -x "${TMPDIR}/external-cli-install/source/packages/cli/dist/index.js" ]; then
    echo "Expected source fallback to converge the WP Codebox cache" >&2
    cat "${TMPDIR}/external-cli-setup.out" >&2
    exit 1
fi

# Warm source caches must converge to the manifest pin, not merely satisfy
# minimum_version. A matching pin is a no-op; a moving override checks origin.
PIN_SOURCE="${TMPDIR}/pin-origin"
PIN_INSTALL="${TMPDIR}/pin-install"
PIN_REF="$(jq -r '.wp_codebox.ref' "${ROOT_DIR}/wordpress.json")"
git init --quiet -b main "${PIN_SOURCE}"
git -C "${PIN_SOURCE}" config user.email smoke@example.com
git -C "${PIN_SOURCE}" config user.name Smoke
printf '%s\n' '{}' > "${PIN_SOURCE}/package-lock.json"
git -C "${PIN_SOURCE}" add .
git -C "${PIN_SOURCE}" commit --quiet -m old
git -C "${PIN_SOURCE}" tag v0.33.0
git -C "${PIN_SOURCE}" commit --quiet --allow-empty -m pinned
git -C "${PIN_SOURCE}" tag "${PIN_REF}"

pin_setup() {
    (
        cd "${EXTENSION_DIR}"
        HOME="${TMPDIR}/pin-home" \
        PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
        HOMEBOY_WP_CODEBOX_INSTALL_MODE=source \
        HOMEBOY_WP_CODEBOX_INSTALL_DIR="${PIN_INSTALL}" \
        HOMEBOY_WP_CODEBOX_SOURCE="${PIN_SOURCE}" \
        HOMEBOY_WP_CODEBOX_REF="$1" \
        bash "${ROOT_DIR}/scripts/build/setup.sh" > "$2" 2>&1
    )
}
pin_setup v0.33.0 "${TMPDIR}/pin-old.out"
pin_setup '' "${TMPDIR}/pin-refresh.out"
grep -q 'Installing WP Codebox CLI' "${TMPDIR}/pin-refresh.out"
[ "$(git -C "${PIN_INSTALL}/source" rev-parse HEAD)" = "$(git -C "${PIN_SOURCE}" rev-parse "${PIN_REF}")" ]
pin_setup '' "${TMPDIR}/pin-current.out"
grep -q 'managed source is already current' "${TMPDIR}/pin-current.out"
! grep -q 'Installing WP Codebox CLI' "${TMPDIR}/pin-current.out"
pin_setup main "${TMPDIR}/branch-first.out"
git -C "${PIN_SOURCE}" commit --quiet --allow-empty -m advanced
pin_setup main "${TMPDIR}/branch-refresh.out"
grep -q 'Installing WP Codebox CLI' "${TMPDIR}/branch-refresh.out"
[ "$(git -C "${PIN_INSTALL}/source" rev-parse HEAD)" = "$(git -C "${PIN_SOURCE}" rev-parse HEAD)" ]

# A release download cut off mid-transfer resumes into the same partial file
# instead of restarting, so a large artifact on a slow link still converges.
RESUME_MARKER="${TMPDIR}/resume-interrupted"
(
    cd "${EXTENSION_DIR}"
    HOME="${TMPDIR}/resume-home" \
    PATH="${FAKE_BIN}:${NODE_BIN_DIR}:/usr/bin:/bin:/usr/sbin:/sbin" \
    GITHUB_ENV="${TMPDIR}/resume-github-env" \
    HOMEBOY_WP_CODEBOX_INSTALL_DIR="${TMPDIR}/resume-install" \
    HOMEBOY_WP_CODEBOX_DOWNLOAD_URL="https://example.test/wp-codebox-cli-linux-x64.tar.gz" \
    FAKE_CURL_INTERRUPT_ONCE="${RESUME_MARKER}" \
    FAKE_CURL_LOG="${TMPDIR}/resume-curl.log" \
    bash "${ROOT_DIR}/scripts/build/setup.sh" > "${TMPDIR}/resume-setup.out" 2>&1
) || { cat "${TMPDIR}/resume-setup.out" >&2; exit 1; }
if [ ! -e "${RESUME_MARKER}" ] \
    || ! grep -q 'download attempt 1 failed (curl exit 18); resuming' "${TMPDIR}/resume-setup.out" \
    || ! grep -qx 'resumed from 100' "${TMPDIR}/resume-curl.log" \
    || ! grep -q 'WP Codebox installed:' "${TMPDIR}/resume-setup.out" \
    || ls "${TMPDIR}/resume-install/"*.part >/dev/null 2>&1; then
    echo "Expected an interrupted WP Codebox download to resume and install from one partial file" >&2
    cat "${TMPDIR}/resume-setup.out" >&2
    exit 1
fi

echo "WP Codebox setup smoke passed"
