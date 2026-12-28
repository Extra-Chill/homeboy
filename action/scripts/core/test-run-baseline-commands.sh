#!/usr/bin/env bash

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
RUNNER="${ROOT_DIR}/scripts/core/run-baseline-commands.sh"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

mkdir -p "${TMP_DIR}/bin" "${TMP_DIR}/workspace"
cat > "${TMP_DIR}/bin/homeboy" <<'SH'
#!/usr/bin/env bash

set -euo pipefail

output=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output) output="$2"; shift 2 ;;
    *) shift ;;
  esac
done

mkdir -p "$(dirname "${output}")"
case "${FAKE_HOMEBOY_MODE:-}" in
  missing) : ;;
  malformed) printf '%s\n' 'not json' > "${output}" ;;
  *) printf '%s\n' '{"schema":"homeboy/command-result/v3","command":"review","success":true,"status":"succeeded","exit_code":0,"data":{}}' > "${output}" ;;
esac

case "${FAKE_HOMEBOY_MODE:-}" in
  descendant)
    sleep 30 &
    echo "$!" > "${FAKE_HOMEBOY_CHILD_PID_FILE}"
    printf 'baseline output retained\n'
    ;;
  timeout)
    sleep 30
    ;;
  containment) exit 125 ;;
esac
SH
chmod +x "${TMP_DIR}/bin/homeboy"

cd "${TMP_DIR}/workspace"
git init -q -b main
git config user.email test@example.com
git config user.name test
touch fixture
git add fixture
git commit -qm fixture
git checkout -qb feature

run_baseline() {
  local mode="$1"
  local log_file="$2"
  local label="${3:-${mode}}"
  local env_file="${TMP_DIR}/github-env-${label}"

  set +e
  PATH="${TMP_DIR}/bin:${PATH}" \
  GITHUB_ACTION_PATH="${ROOT_DIR}" \
  GITHUB_WORKSPACE="${TMP_DIR}/workspace" \
  GITHUB_ENV="${env_file}" \
  COMMANDS='review test' \
  COMPONENT_NAME='fixture' \
  BASELINE_COMMANDS='auto' \
  CANDIDATE_RESULTS="${CANDIDATE_RESULTS_FIXTURE:-}" \
  HOMEBOY_DIFFERENTIAL_GATING=true \
  SCOPE_CONTEXT="${SCOPE_CONTEXT_FIXTURE:-pr}" \
  SCOPE_BASE_REF="${SCOPE_BASE_REF_FIXTURE-main}" \
  HOMEBOY_ACTION_EXECUTION_TIMEOUT_SECONDS=1 \
  HOMEBOY_ACTION_CLEANUP_TIMEOUT_SECONDS=1 \
  RUN_GROUP_PREFIX='baseline test' \
  FAKE_HOMEBOY_MODE="${mode}" \
  FAKE_HOMEBOY_CHILD_PID_FILE="${TMP_DIR}/child-${label}.pid" \
  bash "${RUNNER}" >"${log_file}" 2>&1
  local exit_code=$?
  set -e

  if [ "${exit_code}" -ne 0 ]; then
    printf 'FAIL: baseline runner exits 0 to preserve differential result processing, got %s\n' "${exit_code}"
    exit 1
  fi

  local output_dir
  output_dir="$(awk -F= '/^HOMEBOY_BASE_OUTPUT_DIR=/{print $2}' "${env_file}")"
  printf '%s\n' "${output_dir}"
}

descendant_log="${TMP_DIR}/descendant.log"
descendant_output_dir="$(run_baseline descendant "${descendant_log}")"
child_pid="$(<"${TMP_DIR}/child-descendant.pid")"
if kill -0 "${child_pid}" 2>/dev/null; then
  printf 'FAIL: baseline finalization leaves descendant process %s alive\n' "${child_pid}"
  exit 1
fi
if ! grep -q 'finalization terminated surviving command containment' "${descendant_log}"; then
  printf 'FAIL: baseline finalization did not report descendant cleanup\n'
  exit 1
fi
if ! grep -q 'baseline output retained' "${descendant_log}"; then
  printf 'FAIL: baseline did not emit retained command output after finalization\n'
  exit 1
fi
if ! jq -e '."review test" | .status == "pass" and .exit_code == 0 and .structured_output == true' "${descendant_output_dir}/baseline-status.json" >/dev/null; then
  printf 'FAIL: descendant cleanup changed a successful baseline result\n'
  exit 1
fi
printf 'PASS: baseline finalization cleans descendants and preserves successful results\n'

timeout_log="${TMP_DIR}/timeout.log"
timeout_output_dir="$(run_baseline timeout "${timeout_log}")"
if ! grep -q 'baseline homeboy review test exceeded its 1s execution timeout' "${timeout_log}"; then
  printf 'FAIL: baseline timeout did not emit actionable liveness evidence\n'
  exit 1
fi
if ! jq -e '."review test" | .status == "timeout" and .exit_code == 124 and .structured_output == false' "${timeout_output_dir}/baseline-status.json" >/dev/null; then
  printf 'FAIL: baseline timeout did not preserve differential failure semantics\n'
  exit 1
fi
printf 'PASS: baseline timeout records actionable failure evidence\n'

containment_log="${TMP_DIR}/containment.log"
containment_output_dir="$(run_baseline containment "${containment_log}")"
if ! jq -e '."review test" | .status == "fail" and .exit_code == 125' "${containment_output_dir}/baseline-status.json" >/dev/null \
  || ! grep -Fq 'baseline homeboy review test: containment failed (exit code 125)' "${containment_log}" \
  || grep -qi 'timed out' "${containment_log}"; then
  printf 'FAIL: baseline did not record exit 125 as a containment failure\n'
  exit 1
fi
printf 'PASS: baseline records containment failure without reporting a timeout\n'

for output_mode in missing malformed; do
  output_log="${TMP_DIR}/${output_mode}.log"
  output_dir="$(run_baseline "${output_mode}" "${output_log}")"
  if ! jq -e '."review test" | .status == "fail" and .exit_code == 0 and .structured_output == false' "${output_dir}/baseline-status.json" >/dev/null || ! grep -q 'did not write valid structured output' "${output_log}"; then
    printf 'FAIL: zero-exit baseline %s structured output fails closed\n' "${output_mode}"
    exit 1
  fi
done
printf 'PASS: zero-exit baseline missing and malformed structured output fail closed\n'

# A baseline exists to excuse a FAILING candidate. When the candidate passed,
# rerunning the whole command at the base ref cannot change the verdict. It was
# unconditional: on Extra-Chill/homeboy Lint's baseline was 110s against 137s
# of real work (homeboy#11751 W1-10).
passing_log="${TMP_DIR}/candidate-passed.log"
set +e
PATH="${TMP_DIR}/bin:${PATH}" \
GITHUB_ACTION_PATH="${ROOT_DIR}" \
GITHUB_WORKSPACE="${TMP_DIR}/workspace" \
GITHUB_ENV="${TMP_DIR}/github-env-passing" \
COMMANDS='review test' \
COMPONENT_NAME='fixture' \
BASELINE_COMMANDS='auto' \
CANDIDATE_RESULTS='{"review test":"pass"}' \
HOMEBOY_DIFFERENTIAL_GATING=true \
SCOPE_CONTEXT=pr \
SCOPE_BASE_REF=main \
RUN_GROUP_PREFIX='baseline test' \
FAKE_HOMEBOY_MODE=success \
bash "${RUNNER}" >"${passing_log}" 2>&1
passing_exit=$?
set -e
if [ "${passing_exit}" -ne 0 ]; then
  printf 'FAIL: skipping a passing baseline must still exit 0, got %s\n' "${passing_exit}"
  exit 1
fi
if ! grep -q 'Every requested command passed on the candidate' "${passing_log}"; then
  printf 'FAIL: a passing candidate still reran its baseline\n'
  exit 1
fi
if grep -q 'Running baseline' "${passing_log}"; then
  printf 'FAIL: a passing candidate executed a baseline command\n'
  exit 1
fi
printf 'PASS: a passing candidate skips its baseline run\n'

# Failing, timed-out and unrecorded candidates are exactly what a differential
# comparison exists to adjudicate, so each must still run its baseline. An absent
# CANDIDATE_RESULTS is the fail-safe: keep every baseline rather than silently
# skipping the comparison.
run_expecting_baseline() {
  local label="$1"
  local fixture="$2"
  local dir
  dir="$(CANDIDATE_RESULTS_FIXTURE="${fixture}" run_baseline success "${TMP_DIR}/${label}.log" "${label}")"
  if ! jq -e '."review test" | .status == "pass"' "${dir}/baseline-status.json" >/dev/null; then
    printf 'FAIL: %s did not run its baseline\n' "${label}"
    exit 1
  fi
}
run_expecting_baseline candidate-fail '{"review test":"fail"}'
run_expecting_baseline candidate-timeout '{"review test":"timeout"}'
run_expecting_baseline candidate-other-command '{"review lint":"pass"}'
run_expecting_baseline candidate-absent ''
printf 'PASS: failing, timed-out, unrecorded and absent candidate results all run their baseline\n'

# A push compares against the commit before it under the same rules.
SCOPE_CONTEXT_FIXTURE=push run_expecting_baseline push-fail '{"review test":"fail"}'
expect_no_push_baseline() {
  local label="$1" results="$2" base_ref="$3" message="$4"
  local log="${TMP_DIR}/${label}.log"
  : > "${TMP_DIR}/github-env-${label}"
  SCOPE_CONTEXT_FIXTURE=push SCOPE_BASE_REF_FIXTURE="${base_ref}" CANDIDATE_RESULTS_FIXTURE="${results}" \
    run_baseline success "${log}" "${label}" >/dev/null
  if grep -q 'Running baseline' "${log}" || ! grep -q "${message}" "${log}"; then
    printf 'FAIL: %s did not skip its baseline\n' "${label}"
    cat "${log}"
    exit 1
  fi
}
expect_no_push_baseline push-pass '{"review test":"pass"}' main 'Every requested command passed on the candidate'
expect_no_push_baseline push-without-base '{"review test":"fail"}' '' 'requires PR or push context with a resolved base ref'
# The runner is only reachable on push when the composite action wires it up.
python3 - "${ROOT_DIR}/action.yml" <<'PY'
import sys, yaml
steps = {s.get('id'): s for s in yaml.safe_load(open(sys.argv[1]))['runs']['steps']}
assert "github.event_name == 'push'" in steps['run-baseline-commands']['if']
env = steps['resolve-scope']['env']
assert env['PUSH_BEFORE_SHA'] == "${{ github.event_name == 'push' && github.event.before || '' }}"
assert env['HOMEBOY_DIFFERENTIAL_GATING'] == '${{ inputs.differential-gating }}'
assert 'event.before' not in env['BASE_SHA']
PY
printf 'PASS: a push runs its baseline only for a failed command with a base ref\n'

# Extra-Chill/homeboy-action#507: when the candidate escalated a command to
# the full suite because Homeboy reported
# `changed_scope_zero_tests_for_harness_change`, the baseline run for that
# same command must also drop --changed-since. A scoped baseline diffed
# against itself would trivially select zero tests, and comparing the
# candidate's full-suite evidence against that empty baseline would blame
# the PR for any pre-existing failure.
mkdir -p "${TMP_DIR}/bin-argv-capture"
cat > "${TMP_DIR}/bin-argv-capture/homeboy" <<'SH'
#!/usr/bin/env bash

set -euo pipefail

output=""
args=("$@")
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output) output="$2"; shift 2 ;;
    *) shift ;;
  esac
done

mkdir -p "$(dirname "${output}")"
printf '%s\n' "${args[*]}" >> "${ARGV_CAPTURE_FILE}"
printf '%s\n' '{"schema":"homeboy/command-result/v3","command":"review","success":true,"status":"succeeded","exit_code":0,"data":{}}' > "${output}"
SH
chmod +x "${TMP_DIR}/bin-argv-capture/homeboy"

argv_capture_file="${TMP_DIR}/argv-capture.log"
: > "${argv_capture_file}"
PATH="${TMP_DIR}/bin-argv-capture:${PATH}" \
GITHUB_ACTION_PATH="${ROOT_DIR}" \
GITHUB_WORKSPACE="${TMP_DIR}/workspace" \
GITHUB_ENV="${TMP_DIR}/github-env-harness-retry" \
COMMANDS='review test' \
COMPONENT_NAME='fixture' \
BASELINE_COMMANDS='auto' \
CANDIDATE_RESULTS='{"review test":"fail"}' \
HOMEBOY_DIFFERENTIAL_GATING=true \
SCOPE_CONTEXT=pr \
SCOPE_MODE=changed \
SCOPE_BASE_REF=main \
HOMEBOY_HARNESS_FULL_SUITE_RETRY_COMMANDS='review test' \
RUN_GROUP_PREFIX='baseline test' \
ARGV_CAPTURE_FILE="${argv_capture_file}" \
bash "${RUNNER}" >"${TMP_DIR}/harness-retry.log" 2>&1

if grep -q -- '--changed-since' "${argv_capture_file}"; then
  printf 'FAIL: baseline for a harness-escalated command must not pass --changed-since\n'
  cat "${TMP_DIR}/harness-retry.log"
  cat "${argv_capture_file}"
  exit 1
fi
if ! grep -q 'candidate escalated to the full suite for a test-harness config change' "${TMP_DIR}/harness-retry.log"; then
  printf 'FAIL: baseline does not announce the fairness-matched unscoped rerun\n'
  cat "${TMP_DIR}/harness-retry.log"
  exit 1
fi
printf 'PASS: baseline for a harness-escalated command drops --changed-since to match the candidate\n'

# A command the candidate did NOT escalate stays scoped as usual.
argv_capture_file_unescalated="${TMP_DIR}/argv-capture-unescalated.log"
: > "${argv_capture_file_unescalated}"
PATH="${TMP_DIR}/bin-argv-capture:${PATH}" \
GITHUB_ACTION_PATH="${ROOT_DIR}" \
GITHUB_WORKSPACE="${TMP_DIR}/workspace" \
GITHUB_ENV="${TMP_DIR}/github-env-not-escalated" \
COMMANDS='review test' \
COMPONENT_NAME='fixture' \
BASELINE_COMMANDS='auto' \
CANDIDATE_RESULTS='{"review test":"fail"}' \
HOMEBOY_DIFFERENTIAL_GATING=true \
SCOPE_CONTEXT=pr \
SCOPE_MODE=changed \
SCOPE_BASE_REF=main \
HOMEBOY_HARNESS_FULL_SUITE_RETRY_COMMANDS='review lint' \
RUN_GROUP_PREFIX='baseline test' \
ARGV_CAPTURE_FILE="${argv_capture_file_unescalated}" \
bash "${RUNNER}" >"${TMP_DIR}/not-escalated.log" 2>&1

if ! grep -q -- '--changed-since main' "${argv_capture_file_unescalated}"; then
  printf 'FAIL: baseline for a non-escalated command must stay scoped to --changed-since\n'
  cat "${TMP_DIR}/not-escalated.log"
  cat "${argv_capture_file_unescalated}"
  exit 1
fi
printf 'PASS: baseline for a non-escalated command keeps its changed-scope selection\n'
