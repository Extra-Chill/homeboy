#!/usr/bin/env bash
# release.publish retries transient GitHub failures on asset upload
# (homeboy#20725) and fails fast on anything else.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="${ROOT_DIR}/scripts/release/publish.sh"
TMP_DIR="$(mktemp -d -t homeboy-release-publish-retry.XXXXXX)"
trap 'rm -rf "${TMP_DIR}"' EXIT

BIN_DIR="${TMP_DIR}/bin"
WORK_DIR="${TMP_DIR}/work"
mkdir -p "${BIN_DIR}" "${WORK_DIR}/build"

# Fails the first $GH_FAILURES calls with $GH_FAILURE_MESSAGE, then succeeds.
cat > "${BIN_DIR}/gh" <<'SH'
#!/usr/bin/env bash
count_file="${GH_STUB_DIR}/calls"
count=$(( $(cat "${count_file}" 2>/dev/null || echo 0) + 1 ))
echo "${count}" > "${count_file}"
printf '%s\n' "$*" >> "${GH_STUB_DIR}/log"
if (( count <= GH_FAILURES )); then
  printf '%s\n' "${GH_FAILURE_MESSAGE}" >&2
  exit 1
fi
SH
chmod +x "${BIN_DIR}/gh"

python3 -c "
import zipfile
with zipfile.ZipFile('${WORK_DIR}/build/demo-plugin.zip', 'w') as z:
    z.writestr('demo-plugin/demo-plugin.php', '<?php\n/**\n * Plugin Name: Demo Plugin\n * Version: 1.2.3\n */')
"
git -C "${WORK_DIR}" init -q
git -C "${WORK_DIR}" remote add origin https://github.com/owner/demo-plugin.git

export PATH="${BIN_DIR}:${PATH}"
export GH_TOKEN=test-token
export HOMEBOY_RELEASE_GH_RETRY_DELAYS="0"
export HOMEBOY_SETTINGS_JSON='{"release":{"tag":"v1.2.3","component_id":"demo-plugin"}}'

run_case() {
  export GH_STUB_DIR="${TMP_DIR}/$1"
  export GH_FAILURES="$2" GH_FAILURE_MESSAGE="$3"
  mkdir -p "${GH_STUB_DIR}"
  set +e
  (cd "${WORK_DIR}" && bash "${SCRIPT}") > "${GH_STUB_DIR}/stdout" 2> "${GH_STUB_DIR}/stderr"
  local rc=$?
  set -e
  printf '%s' "${rc}"
}
calls() { cat "${TMP_DIR}/$1/calls"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; cat "${TMP_DIR}/${2:-}/stderr" 2>/dev/null >&2 || true; exit 1; }

# One transient 502, as seen in Extra-Chill/extrachill release run 49782414206.
rc=$(run_case transient 1 'HTTP 502: Server Error (https://api.github.com/repos/owner/demo-plugin/releases/assets/1)')
[[ "${rc}" == 0 ]] || fail "transient 502 should be retried and succeed (rc=${rc})" transient
[[ "$(calls transient)" == 2 ]] || fail "expected 2 upload attempts, saw $(calls transient)" transient
grep -q 'Transient GitHub error' "${TMP_DIR}/transient/stderr" || fail "retry was not reported" transient
jq -e '.success == true' "${TMP_DIR}/transient/stdout" >/dev/null || fail "publish did not report success" transient

# A persistent outage gives up after the bounded number of attempts.
rc=$(run_case outage 99 'HTTP 503: Service Unavailable')
[[ "${rc}" != 0 ]] || fail "persistent 503 should fail" outage
[[ "$(calls outage)" == 4 ]] || fail "expected 4 attempts on a persistent outage, saw $(calls outage)" outage

# A non-transient error is not retried.
rc=$(run_case permanent 99 'HTTP 422: Validation Failed')
[[ "${rc}" != 0 ]] || fail "422 should fail" permanent
[[ "$(calls permanent)" == 1 ]] || fail "422 must not be retried, saw $(calls permanent) attempts" permanent

printf 'release.publish upload retry smoke passed\n'
