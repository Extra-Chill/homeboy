# Sourced by the differential reconciliation test, after its timeout fixture.
(
  export GITHUB_REPOSITORY=example/repo GITHUB_SERVER_URL=https://github.com
  export GITHUB_PR_URL=https://github.com/example/repo/pull/42 PR_NUMBER=42 HEAD_SHA=candidate
  export GITHUB_RUN_ID=123 GITHUB_RUN_URL=https://github.com/example/repo/actions/runs/123 JOB_CHECK_RUN_ID=456
  export COMMAND='review test' COMMANDS='review test' HOMEBOY_TEST_TIMEOUT_SECONDS=999
  export COMPONENT_NAME=component
  HOMEBOY_OUTPUT_DIR="$(awk -F= '$1 == "output-dir" { print $2 }' "${tmp}/output")"
  HOMEBOY_OBSERVATIONS_ARTIFACT="$(awk -F= '$1 == "artifact-name" { print $2 }' "${tmp}/output")"
  RESULTS="$(awk '/^results<</ { getline; print }' "${tmp}/output" | jq -c .)"
  CANDIDATE_STATUS="$(awk -F= '$1 == "candidate-status" { print $2 }' "${tmp}/output")"
  export HOMEBOY_OUTPUT_DIR HOMEBOY_OBSERVATIONS_ARTIFACT RESULTS CANDIDATE_STATUS
  export RECONCILIATION_REPORT="${tmp}/recovery.md"
  bash "${ROOT}/scripts/core/report-reconciliation-failure.sh" > "${tmp}/recovery.log"
  triage='homeboy review ci triage https://github.com/example/repo/pull/42'
  import="homeboy runs import --from-gh-actions --component component --repo example/repo --artifact-glob 'homeboy-differential-candidate-fixture-key-2' --run-id 123"
  grep -F "${triage}" "${tmp}/recovery.log" >/dev/null
  grep -F "${import}" "${tmp}/recovery.log" >/dev/null
  grep '^HOMEBOY_RECONCILIATION_V1 ' "${tmp}/recovery.log" | cut -d' ' -f2- | jq -e \
    --arg triage "${triage}" --arg import "${import}" '
      .status == "timeout" and .phase == "command_execution" and .budget_seconds == 1500 and
      .triage_command == $triage and .import_command == $import and
      .job_url == "https://github.com/example/repo/actions/runs/123/job/456"
    ' >/dev/null

  export FIXTURE="${tmp}"
  mkdir -p "${tmp}/recovery-bin" "${tmp}/operator"
  python3 - "${HOMEBOY_OUTPUT_DIR}/.." "${tmp}/artifact.zip" <<'PY'
from pathlib import Path
import sys
from zipfile import ZipFile
root = Path(sys.argv[1]).resolve()
with ZipFile(sys.argv[2], 'w') as archive:
    for file in root.rglob('*.json'):
        archive.write(file, Path('candidate') / file.relative_to(root))
PY
  cat > "${tmp}/recovery-bin/gh" <<'GH'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${FIXTURE}/gh-calls"
case "$1 $2" in
  '--version '| 'auth status') exit 0 ;;
  'pr view') printf 'OPEN\n' ;;
  'api repos/example/repo/pulls/42') echo '{"number":42,"state":"open","head":{"sha":"candidate"}}' ;;
  'api repos/example/repo/actions/runs?head_sha='*) echo '{"workflow_runs":[{"id":123,"name":"CI","conclusion":"failure","run_attempt":3}]}' ;;
  'api repos/example/repo/commits/candidate/statuses?'*) echo '[]' ;;
  'api repos/example/repo/commits/candidate/check-runs?'*) echo '{"total_count":0,"check_runs":[]}' ;;
  'api repos/example/repo/actions/runs/123/attempts/3/jobs?'*) echo '{"jobs":[{"id":456,"name":"Test","conclusion":"failure","steps":[{"name":"Reconcile provenance-bound phase evidence","conclusion":"failure"},{"name":"Report failed reconciliation","conclusion":"success"}]}]}' ;;
  'api repos/example/repo/actions/jobs/456/logs') awk '{print "2026-01-01T00:00:00Z " $0}' "${FIXTURE}/recovery.log" ;;
  'api repos/example/repo/actions/runs/123') echo '{"id":123,"name":"CI","conclusion":"failure"}' ;;
  'api --paginate')
    case "$3" in
      repos/example/repo/issues/42/comments*) echo '[]' ;;
      repos/example/repo/actions/runs/123/artifacts*) echo '{"artifacts":[{"id":789,"name":"homeboy-differential-candidate-fixture-key-2","expired":false}]}' ;;
      *) exit 99 ;;
    esac ;;
  'api repos/example/repo/issues/42/comments?'*) echo '[]' ;;
  'api repos/example/repo/issues/42/comments')
    for arg in "$@"; do
      case "${arg}" in
        body=@*) cp "${arg#body=@}" "${FIXTURE}/posted.md" ;;
        body=*) printf '%s\n' "${arg#body=}" > "${FIXTURE}/posted.md" ;;
      esac
    done
    echo 'https://github.com/example/repo/pull/42#issuecomment-1' ;;
  'api repos/example/repo/actions/artifacts/789/zip') cat "${FIXTURE}/artifact.zip" ;;
  *) exit 99 ;;
esac
GH
  cat > "${tmp}/recovery-bin/homeboy" <<'HOMEBOY'
#!/usr/bin/env bash
if [ -n "${HOMEBOY_RECOVERY_TEST_BINARY:-}" ]; then
  exec "${HOMEBOY_RECOVERY_TEST_BINARY}" --placement local "$@"
elif [ "${1:-}" = git ]; then
  shift
  while [ "$#" -gt 0 ]; do
    if [ "$1" = --body-file ]; then
      cp "$2" "${FIXTURE}/posted.md"
      echo '{"data":{"action":"created"}}'
      exit 0
    fi
    shift
  done
  echo '--expected-head-sha'
fi
HOMEBOY
  chmod +x "${tmp}/recovery-bin/gh" "${tmp}/recovery-bin/homeboy"
  export PATH="${tmp}/recovery-bin:${PATH}" GH_TOKEN=fixture GITHUB_ACTION_PATH="${ROOT}"
  bash "${ROOT}/scripts/pr/post-reconciled-comment.sh"
  grep -F "${triage}" "${tmp}/posted.md" >/dev/null || { printf '%s\n' "$(<"${tmp}/gh-calls")"; exit 1; }
  grep -F "${import}" "${tmp}/posted.md" >/dev/null
  grep -F "${GITHUB_RUN_URL}/job/456" "${tmp}/posted.md" >/dev/null
  awk '/^<!-- homeboy:reconciliation-v1 / {sub(/^<!-- homeboy:reconciliation-v1 /, ""); sub(/ -->$/, ""); print}' "${tmp}/posted.md" |
    jq -e --arg triage "${triage}" --arg import "${import}" '.triage_command == $triage and .import_command == $import' >/dev/null

  # Action-only CI can test the publisher without compiling Rust. With a built
  # CLI, replay the exact commands from the comment in an empty checkout/store.
  if [ -n "${HOMEBOY_RECOVERY_TEST_BINARY:-}" ]; then
    cd "${tmp}/operator"
    git init -q
    export HOMEBOY_ROOT="${tmp}/operator-home" XDG_CONFIG_HOME="${tmp}/config" XDG_DATA_HOME="${tmp}/data" XDG_CACHE_HOME="${tmp}/cache"
    bash -c "${triage}" > "${tmp}/triage.json" || { jq . "${tmp}/triage.json"; exit 1; }
    jq -e '.data.runs[0].jobs[0] |
      (.next_action_hint | contains("rerun the workflow")) and
      (.reconciliation | .status == "timeout" and .phase == "command_execution" and
        .budget_seconds == 1500 and .artifact == "homeboy-differential-candidate-fixture-key-2")' \
      "${tmp}/triage.json" >/dev/null || { jq . "${tmp}/triage.json"; exit 1; }
    bash -c "${import}" > "${tmp}/import.json"
    payload="$(jq -er '.data.payload.artifacts[] | select(.file_name == "candidate/homeboy-ci-results/review-test.json" and .gh_artifact_id == 789) | .path' "${tmp}/import.json")"
    jq -e '.exit_code == 124 and .data.timeout.budget_seconds == 1500' "${payload}" >/dev/null
  fi
  printf 'PASS: failed timeout reconciliation publishes the same recovery commands in the log and PR comment\n'
)
