#!/usr/bin/env bash

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
script="${root}/scripts/setup/auto-setup-environment.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT

mkdir -p "${tmp}/bin" "${tmp}/remote" "${tmp}/seed"
git -C "${tmp}/remote" init -q --bare
git -C "${tmp}/seed" init -q
git -C "${tmp}/seed" config user.email test@example.com
git -C "${tmp}/seed" config user.name 'Test User'
git -C "${tmp}/seed" remote add origin "${tmp}/remote"
printf 'first\n' > "${tmp}/seed/source"
git -C "${tmp}/seed" add source
git -C "${tmp}/seed" commit -qm first
pinned_sha="$(git -C "${tmp}/seed" rev-parse HEAD)"
git -C "${tmp}/seed" branch -M main
git -C "${tmp}/seed" push -q -u origin main

# Advance the moving ref after setup resolved its build provenance identity.
printf 'second\n' > "${tmp}/seed/source"
git -C "${tmp}/seed" commit -qam second
moving_sha="$(git -C "${tmp}/seed" rev-parse HEAD)"
git -C "${tmp}/seed" push -q origin main

cat > "${tmp}/bin/homeboy" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${HOMEBOY_CALL_LOG}"
if [ "$1 $2" = 'component setup' ]; then
  exit 0
fi
[ "$*" = 'extension setup wordpress' ]
git clone -q "${WP_CODEBOX_TEST_SOURCE}" "${WP_CODEBOX_TEST_CHECKOUT}"
git -C "${WP_CODEBOX_TEST_CHECKOUT}" checkout -q "${HOMEBOY_WP_CODEBOX_REF:-main}"
head_sha="$(git -C "${WP_CODEBOX_TEST_CHECKOUT}" rev-parse HEAD)"
printf 'ref=%s\nhead=%s\nprovenance=%s\n' \
  "${HOMEBOY_WP_CODEBOX_REF:-main}" "${head_sha}" "${WP_CODEBOX_SOURCE_SHA:-}" > "${WP_CODEBOX_TEST_LOG}"
[ "${head_sha}" = "${WP_CODEBOX_SOURCE_SHA:-}" ]
STUB
chmod +x "${tmp}/bin/homeboy"

mkdir -p "${tmp}/component"
# Package-manager binaries that must never be invoked by the action itself:
# dependency policy belongs to core and the extensions.
for tool in composer npm pnpm yarn; do
  printf '#!/usr/bin/env bash\necho "FAIL: action invoked %s directly" >&2\nexit 99\n' "${tool}" > "${tmp}/bin/${tool}"
  chmod +x "${tmp}/bin/${tool}"
done
printf '{"name":"demo"}\n' > "${tmp}/component/package.json"
printf '{"name":"demo/demo"}\n' > "${tmp}/component/composer.json"

PATH="${tmp}/bin:${PATH}" \
  HOMEBOY_CALL_LOG="${tmp}/calls.log" \
  COMPONENT_DIR="${tmp}/component" \
  PORTABLE_NODE=24 \
  PORTABLE_EXTENSION=wordpress \
  WP_CODEBOX_SOURCE_SHA="${pinned_sha}" \
  WP_CODEBOX_TEST_SOURCE="${tmp}/remote" \
  WP_CODEBOX_TEST_CHECKOUT="${tmp}/checkout" \
  WP_CODEBOX_TEST_LOG="${tmp}/setup.log" \
  bash "${script}" >/dev/null

grep -Fxq "ref=${pinned_sha}" "${tmp}/setup.log"
grep -Fxq "head=${pinned_sha}" "${tmp}/setup.log"
grep -Fxq "provenance=${pinned_sha}" "${tmp}/setup.log"
if grep -Fq "${moving_sha}" "${tmp}/setup.log"; then
  echo 'FAIL: setup retry checked out the advanced moving ref' >&2
  exit 1
fi

expected_calls="$(printf 'extension setup wordpress\ncomponent setup --path %s' "${tmp}/component")"
if [ "$(cat "${tmp}/calls.log")" != "${expected_calls}" ]; then
  printf 'FAIL: auto-setup must delegate dependency setup to core\nexpected:\n%s\nactual:\n%s\n' \
    "${expected_calls}" "$(cat "${tmp}/calls.log")" >&2
  exit 1
fi

# The CLI still owns package-manager selection; exercise the action's retry
# boundary with a stub CLI that delegates the install to a stub package manager.
cat > "${tmp}/bin/homeboy" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
[ "$*" = "component setup --path ${COMPONENT_DIR}" ]
exec "${INSTALL_TOOL}" install
STUB
cat > "${tmp}/bin/npm" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${INSTALL_CALL_LOG}"
if [ "$(wc -l < "${INSTALL_CALL_LOG}")" -gt "${INSTALL_FAILURES}" ]; then
  exit 0
fi
printf '%s\n' "${INSTALL_ERROR}" >&2
exit 42
STUB
cp "${tmp}/bin/npm" "${tmp}/bin/pnpm"
cp "${tmp}/bin/npm" "${tmp}/bin/composer"
# Record backoff without waiting in the test.
cat > "${tmp}/bin/sleep" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${BACKOFF_LOG}"
STUB
chmod +x "${tmp}/bin/sleep"

assert_install() {
  local tool="$1" failures="$2" diagnostic="$3" expected_status="$4" expected_calls="$5" expected_message="$6"
  local status=0 output
  : > "${tmp}/install-calls.log"
  : > "${tmp}/backoff.log"
  output="$(PATH="${tmp}/bin:${PATH}" AUTO_SETUP=true PORTABLE_EXTENSION='' \
    COMPONENT_DIR="${tmp}/component" INSTALL_TOOL="${tool}" INSTALL_FAILURES="${failures}" \
    INSTALL_ERROR="${diagnostic}" INSTALL_CALL_LOG="${tmp}/install-calls.log" \
    BACKOFF_LOG="${tmp}/backoff.log" bash "${script}" 2>&1)" || status=$?
  if [ "${status}" -ne "${expected_status}" ] || \
    [ "$(wc -l < "${tmp}/install-calls.log")" -ne "${expected_calls}" ] || \
    [[ "${output}" != *"${diagnostic}"* || "${output##*$'\n'}" != *"${expected_message}"* ]]; then
    printf 'FAIL: %s install: expected exit %s, %s calls, and final message containing %s; got exit %s and output:\n%s\n' \
      "${tool}" "${expected_status}" "${expected_calls}" "${expected_message}" "${status}" "${output}" >&2
    exit 1
  fi
  [ "$(wc -l < "${tmp}/backoff.log")" -eq "$((expected_calls - 1))" ]
}

assert_install npm 1 $'npm warn ERESOLVE overriding peer dependency\nnpm error code EIDLETIMEOUT' \
  0 2 'Auto-setup complete'
assert_install npm 3 'npm error code EIDLETIMEOUT' 42 3 'transient network failure after 3 attempts (exit 42).'
mapfile -t backoffs < "${tmp}/backoff.log"
[ "${backoffs[0]}" -gt 0 ]
[ "${backoffs[1]}" -gt "${backoffs[0]}" ]
assert_install npm 3 'npm error code EUSAGE: package.json and package-lock.json are not in sync' \
  42 1 'deterministic failure (exit 42).'
assert_install npm 3 $'npm http fetch GET https://registry.npmjs.org/foo: 503\nnpm error code ERESOLVE' \
  42 1 'deterministic failure (exit 42).'
assert_install pnpm 1 'ERR_PNPM_FETCH_503 GET https://registry.npmjs.org/foo: Service Unavailable' \
  0 2 'Auto-setup complete'
assert_install composer 1 'curl error 28 while downloading https://repo.packagist.org/packages.json' \
  0 2 'Auto-setup complete'
assert_install composer 1 'The download failed (HTTP/2 500)' \
  0 2 'Auto-setup complete'

echo 'Auto-setup environment tests passed'
