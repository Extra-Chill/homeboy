#!/usr/bin/env bash
# Project the final verdict into one operator report for logs, triage, and comments.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "${script_dir}/lib.sh"
source "${script_dir}/../pr/comment/timeout-triage.sh"

command="${COMMAND:?}"
phase="${TERMINAL_PHASE:-reconciliation}"
status="$(jq -r --arg command "${command}" '.[$command] // empty' <<< "${RESULTS:-}" 2>/dev/null || true)"
case "${status}" in
  timeout|fail|invalid_evidence|no_comparable_evidence|no_measurement) ;;
  *) status=error ;;
esac
verdict="${status}"
if [ "${CANDIDATE_STATUS:-}" = timeout ]; then status=timeout; fi
budget=null
payload=''
if [ -n "${HOMEBOY_OUTPUT_DIR:-}" ]; then
  payload="${HOMEBOY_OUTPUT_DIR}/$(command_result_filename "${command}")"
fi
if [ "${status}" = timeout ]; then
  fallback="$(timeout_fallback_budget "${command}")"
  if [ -f "${payload}" ]; then
    phase="$(timeout_payload_phase "${payload}")"
    budget="$(timeout_payload_budget "${payload}" "${fallback}")"
  else
    phase=command_execution
    budget="${fallback}"
  fi
  budget="$(timeout_safe_uint "${budget}")"
  if [ "${budget}" = unknown ]; then budget=null; else budget="$((10#${budget}))"; fi
elif [ "${status}" = fail ] && [ -f "${payload}" ]; then
  phase="$(jq -r --arg fallback "${phase}" '.data.failure.phase // $fallback' "${payload}" 2>/dev/null || printf '%s' "${phase}")"
fi

phase="$(timeout_safe_phase "${phase}")"
label="$(jq -nr --arg command "${command}" '$command[0:160] | gsub("[^A-Za-z0-9 ._-]"; "?")')"
pr_url="${GITHUB_PR_URL:-}"
triage=''
if [[ "${pr_url}" =~ ^https://[A-Za-z0-9.-]+/[A-Za-z0-9._-]+/[A-Za-z0-9._-]+/pull/[0-9]+$ ]]; then
  triage="homeboy review ci triage ${pr_url}"
fi
import="$(artifact_import_command || true)"
artifact=''
[ -z "${import}" ] || artifact="${HOMEBOY_OBSERVATIONS_ARTIFACT}"
run="${GITHUB_RUN_URL:-}"
# job.check_run_id is the ID used by GitHub's /job/ links.
job=''
if [[ "${JOB_CHECK_RUN_ID:-}" =~ ^[0-9]+$ ]] && [ -n "${run}" ]; then
  job="${run}/job/${JOB_CHECK_RUN_ID}"
fi
retry='Repair the failed phase, then rerun the workflow.'
if [ "${status}" = timeout ]; then
  retry='Reduce the selected workload or review the timeout budget, then rerun the workflow.'
fi

report="$(jq -cn --arg command "${label}" --arg status "${status}" --arg verdict "${verdict}" --arg phase "${phase}" --argjson budget "${budget}" \
  --arg artifact "${artifact}" --arg run "${run}" --arg job "${job}" --arg triage "${triage}" --arg import "${import}" --arg retry "${retry}" \
  '{command:$command,status:$status,verdict:$verdict,phase:$phase,budget_seconds:$budget,artifact:$artifact,run_url:$run,job_url:$job,triage_command:$triage,import_command:$import,next_action:$retry}')"
printf 'HOMEBOY_RECONCILIATION_V1 %s\n' "${report}"

{
  printf '#### Failed reconciliation\n\n- `%s`: `%s` in `%s`\n' "${label}" "${status}" "${phase}"
  [ "${status}" = "${verdict}" ] || printf -- '- Final verdict: `%s`\n' "${verdict}"
  [ "${budget}" = null ] || printf -- '- Timeout budget: `%ss`\n' "${budget}"
  [ -z "${run}" ] || printf -- '- [Failed run](%s)\n' "${run}"
  [ -z "${job}" ] || printf -- '- [Failed job](%s)\n' "${job}"
  [ -z "${artifact}" ] || printf -- '- Retained artifact: `%s`\n' "${artifact}"
  [ -z "${triage}" ] || printf -- '- `%s`\n' "${triage}"
  [ -z "${import}" ] || printf -- '- `%s`\n' "${import}"
  printf -- '- Next action: %s\n' "${retry}"
} | tee "${RECONCILIATION_REPORT:?}"
# Keep the machine-readable record in the sticky comment without duplicating
# the operator-facing instructions. Encode > so data cannot close the marker.
printf '\n<!-- homeboy:reconciliation-v1 %s -->\n' "${report//>/\\u003e}" >> "${RECONCILIATION_REPORT}"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  cat "${RECONCILIATION_REPORT}" >> "${GITHUB_STEP_SUMMARY}"
fi
