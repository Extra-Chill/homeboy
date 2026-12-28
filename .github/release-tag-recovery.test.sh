#!/usr/bin/env bash
# Tests for release-tag-recovery.sh. A stub `gh` serves fixture responses and
# records every dispatch.
set -euo pipefail

SCRIPT="$(cd "$(dirname "$0")" && pwd)/release-tag-recovery.sh"
SCRATCH="$(mktemp -d)"
trap 'rm -rf "${SCRATCH}"' EXIT

mkdir -p "${SCRATCH}/bin"
cat > "${SCRATCH}/bin/gh" <<'STUB'
#!/usr/bin/env bash
if [ "$1 $2" = "workflow run" ]; then
  echo "$*" >> "${FIXTURE}/dispatches"
  exit 0
fi
[ "$1" = "api" ] || { echo "unexpected gh $*" >&2; exit 2; }
case "$2" in
  repos/o/r/git/matching-refs/tags/v) file=tags ;;
  repos/o/r/releases/tags/v1.10.0) file=release ;;
  repos/o/r/actions/workflows/release.yml/runs\?*) file=runs ;;
  repos/o/r/commits/v1.10.0) file=commit ;;
  repos/o/r/actions/runs/*/jobs\?*) file="${2#repos/o/r/actions/runs/}"; file="jobs-${file%%/*}" ;;
  *) echo "unexpected gh $*" >&2; exit 2 ;;
esac
if [ "${file}" = "${FAIL_LOOKUP:-}" ]; then
  echo "gh: Server Error (HTTP 502)" >&2
  exit 1
fi
if [ ! -f "${FIXTURE}/${file}" ]; then
  echo '{"message":"Not Found","status":"404"}'
  echo "gh: Not Found (HTTP 404)" >&2
  exit 1
fi
cat "${FIXTURE}/${file}"
STUB
chmod +x "${SCRATCH}/bin/gh"
export PATH="${SCRATCH}/bin:${PATH}" GITHUB_REPOSITORY=o/r

# run_json <id> <minute started> <status> <conclusion> <head sha> <title>
run_json() {
  jq -nc --argjson id "$1" --arg at "2026-01-01T00:$2:00Z" --arg status "$3" \
    --arg conclusion "$4" --arg sha "$5" --arg title "$6" \
    '{id: $id, run_started_at: $at, status: $status, head_sha: $sha, display_title: $title,
      conclusion: (if $conclusion == "" then null else $conclusion end)}'
}

runs() { printf '%s\n' "$@" | jq -s '{workflow_runs: .}' > "${FIXTURE}/runs"; }

# jobs <run id> <verify conclusion> <macOS conclusion> <macOS runner id> [linux conclusion]
jobs() {
  jq -n --arg verify "$2" --arg mac "$3" --argjson runner "$4" --arg linux "${5:-success}" \
    '{jobs: [
      {name: "Build", conclusion: "success", runner_id: 7},
      {name: "build (aarch64-apple-darwin)", conclusion: $mac, runner_id: $runner},
      {name: "build (x86_64-unknown-linux-gnu)", conclusion: $linux, runner_id: 8},
      {name: "Verify GitHub Release published", conclusion: (if $verify == "" then null else $verify end), runner_id: 9}]}' \
    > "${FIXTURE}/jobs-$1"
}

# Each case starts from the incident: v1.10.0 is tagged but not published. The
# push run that tagged it and the immediate recovery both got no macOS runner.
# The push of the release commit itself runs nothing.
PUSH="$(run_json 1 10 completed failure parent 'fix: something')"
RELEASE_COMMIT="$(run_json 2 20 completed skipped tagged 'release: v1.10.0')"
RECOVERY="$(run_json 3 30 completed failure tagged 'Release v1.10.0')"
CALLING_RECOVERY="$(run_json 3 30 in_progress '' tagged 'Release v1.10.0')"
begin() {
  CASE="$1"
  FIXTURE="$(mktemp -d "${SCRATCH}/case.XXXXXX")"
  export FIXTURE
  unset FAIL_LOOKUP
  # Newest by version, not by text or position; extension tags are not core.
  echo '[{"ref":"refs/tags/v1.10.0"},{"ref":"refs/tags/v1.9.0"},{"ref":"refs/tags/v2"},
    {"ref":"refs/tags/wordpress-v1.2.3"},{"ref":"refs/tags/wordpress-v9.0.0"}]' > "${FIXTURE}/tags"
  echo '{"sha":"tagged","parents":[{"sha":"parent"}]}' > "${FIXTURE}/commit"
  runs "${RECOVERY}" "${RELEASE_COMMIT}" "${PUSH}"
  jobs 1 failure cancelled 0
  jobs 2 skipped skipped null skipped
  jobs 3 failure cancelled 0
}

# expect <exit status> <dispatch count> <output text> [calling run ID]
expect() {
  local status=0 output want=""
  output="$(bash "${SCRIPT}" "${@:4}" 2>&1)" || status=$?
  [ "$2" -eq 0 ] || want="workflow run release.yml --repo o/r --ref main -f release_tag=v1.10.0"
  if [ "${status}" -ne "$1" ] || [[ "${output}" != *"$3"* ]] ||
    [ "$(cat "${FIXTURE}/dispatches" 2> /dev/null || true)" != "${want}" ]; then
    echo "FAIL: ${CASE}: exit ${status}, dispatches: $(cat "${FIXTURE}/dispatches" 2> /dev/null || echo none)"
    echo "${output}"
    exit 1
  fi
  echo "ok: ${CASE}"
}

begin "a recovery that got no runner is dispatched once"
expect 0 1 "Dispatched recovery for v1.10.0"

begin "a calling recovery run that got no runner is dispatched once"
runs "${CALLING_RECOVERY}" "${RELEASE_COMMIT}" "${PUSH}"
jobs 3 '' cancelled 0
expect 0 1 "Release run 3 was cancelled without getting a runner" 3

begin "a calling run with a real build failure waits for a person"
runs "${CALLING_RECOVERY}" "${PUSH}"
jobs 3 '' cancelled 0 failure
expect 0 0 "Release run 3 (none) did not fail only for want of a runner" 3

begin "another active run wins while the calling run is active"
runs "${CALLING_RECOVERY}" "$(run_json 4 25 in_progress '' other 'feat: next')" "${PUSH}"
jobs 3 '' cancelled 0
expect 0 0 "Release run 4 is still active" 3

begin "a calling run for an older tag does not retry a different tag"
runs "$(run_json 3 30 in_progress '' tagged 'Release v1.9.0')" "${PUSH}"
jobs 3 '' cancelled 0
expect 0 0 "no recent Release run tried to publish it" 3

begin "a push run that got no runner is dispatched once"
runs "${RELEASE_COMMIT}" "${PUSH}"
expect 0 1 "Release run 1 "

begin "a published tag is left alone"
echo '{"tag_name":"v1.10.0"}' > "${FIXTURE}/release"
expect 0 0 "v1.10.0 is published"

for status in queued in_progress; do
  begin "a Release run that is ${status} is left to finish"
  runs "$(run_json 4 40 "${status}" '' other 'feat: next')" "${RECOVERY}" "${PUSH}"
  expect 0 0 "Release run 4 is still active"
done

begin "a real build failure waits for a person"
jobs 3 failure failure 6
expect 0 0 "Release run 3 (failure) did not fail only for want of a runner"

begin "a real build failure beside a missing runner waits for a person"
jobs 3 failure cancelled 0 failure
expect 0 0 "did not fail only for want of a runner"

begin "a build cancelled on its runner waits for a person"
jobs 3 failure cancelled 6
expect 0 0 "did not fail only for want of a runner"

begin "a run a person cancelled is not restarted"
runs "$(run_json 3 30 completed cancelled tagged 'Release v1.10.0')" "${PUSH}"
expect 0 0 "Release run 3 (cancelled)"

begin "the latest attempt decides, even when an older run was rerun"
runs "${RECOVERY}" "$(run_json 1 50 completed failure parent 'fix: something')"
jobs 1 failure failure 6
expect 0 0 "Release run 1 (failure)"

begin "a recovery of another tag is not an attempt at this one"
runs "$(run_json 4 40 completed failure tagged 'Release v1.9.0')" "${PUSH}"
jobs 4 failure failure 6
expect 0 1 "Release run 1 "

begin "a tag nothing tried to publish is reported"
runs "${RELEASE_COMMIT}"
expect 0 0 "no recent Release run tried to publish it"

for lookup in tags release runs commit jobs-3; do
  begin "a failed ${lookup} lookup dispatches nothing"
  export FAIL_LOOKUP="${lookup}"
  expect 1 0 "dispatching nothing"
done

begin "an unreadable response dispatches nothing"
echo '{}' > "${FIXTURE}/runs"
expect 1 0 "dispatching nothing"
