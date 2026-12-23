#!/usr/bin/env bash

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RESOLVE_SCRIPT="${SCRIPT_DIR}/resolve.sh"

# Resolve against local history only, without fetching from the project remote.
test_dir="$(mktemp -d)"
trap 'rm -rf "${test_dir}"' EXIT
git init -q "${test_dir}/repo"
cd "${test_dir}/repo"
git -c user.name=Test -c user.email=test@example.com commit -q --allow-empty -m base
base_sha="$(git rev-parse HEAD)"
git -c user.name=Test -c user.email=test@example.com commit -q --allow-empty -m candidate

assert_env_contains() {
  local file="$1"
  local expected="$2"
  local label="$3"

  if grep -qx "${expected}" "${file}"; then
    printf 'PASS: %s\n' "${label}"
    return
  fi

  printf 'FAIL: %s\nexpected env line: %s\nactual:\n' "${label}" "${expected}"
  sed 's/^/  /' "${file}"
  exit 1
}

run_resolve() {
  local env_file output_file
  env_file="$(mktemp "${test_dir}/env.XXXXXX")"
  output_file="$(mktemp "${test_dir}/output.XXXXXX")"

  GITHUB_ENV="${env_file}" \
    GITHUB_OUTPUT="${output_file}" \
    "$@" \
    bash "${RESOLVE_SCRIPT}" >/dev/null

  printf '%s\n' "${env_file}"
}

env_file="$(run_resolve env GITHUB_EVENT_NAME=push SCOPE_INPUT=auto)"
assert_env_contains "${env_file}" "SCOPE_MODE=full" "auto push uses full scope"

for event in pull_request pull_request_target merge_group; do
  env_file="$(run_resolve env GITHUB_EVENT_NAME="${event}" SCOPE_INPUT=full BASE_SHA="${base_sha}")"
  assert_env_contains "${env_file}" "SCOPE_MODE=full" "explicit full ${event} keeps full candidate scope"
  assert_env_contains "${env_file}" "SCOPE_BASE_REF=${base_sha}" "explicit full ${event} resolves baseline ref"
done

for event in push schedule workflow_dispatch; do
  env_file="$(run_resolve env GITHUB_EVENT_NAME="${event}" SCOPE_INPUT=full BASE_SHA="${base_sha}")"
  assert_env_contains "${env_file}" "SCOPE_MODE=full" "explicit full ${event} keeps full scope"
  assert_env_contains "${env_file}" "SCOPE_BASE_REF=" "explicit full ${event} has no baseline ref"
done

for base in '' missing; do
  env_file="$(run_resolve env GITHUB_EVENT_NAME=pull_request SCOPE_INPUT=full BASE_SHA="${base}")"
  assert_env_contains "${env_file}" "SCOPE_MODE=full" "full PR without resolvable base keeps full scope"
  assert_env_contains "${env_file}" "SCOPE_BASE_REF=" "full PR without resolvable base has no baseline ref"
done

env_file="$(run_resolve env GITHUB_EVENT_NAME=workflow_dispatch SCOPE_INPUT=changed)"
assert_env_contains "${env_file}" "SCOPE_MODE=full" "changed scope without base falls back to full"

env_file="$(run_resolve env GITHUB_EVENT_NAME=push SCOPE_INPUT=unexpected)"
assert_env_contains "${env_file}" "SCOPE_MODE=full" "invalid scope falls back to auto"

for scope in auto changed; do
  env_file="$(run_resolve env GITHUB_EVENT_NAME=pull_request SCOPE_INPUT="${scope}" BASE_SHA="${base_sha}" PR_HEAD_REPO=Extra-Chill/homeboy-action GITHUB_REPOSITORY=Extra-Chill/homeboy-action)"
  assert_env_contains "${env_file}" "SCOPE_MODE=changed" "${scope} PR uses changed scope"
  assert_env_contains "${env_file}" "SCOPE_BASE_REF=${base_sha}" "${scope} PR records base ref"
done

# The base branch advanced after the candidate branched: only the branch point
# belongs in PR diffs and differential baselines, including explicit full scope.
candidate_sha="$(git rev-parse HEAD)"
git checkout -q --detach "${base_sha}"
git -c user.name=Test -c user.email=test@example.com commit -q --allow-empty -m base-advanced
base_tip="$(git rev-parse HEAD)"
git checkout -q --detach "${candidate_sha}"
[ "${base_tip}" != "${base_sha}" ]
for event in pull_request pull_request_target merge_group; do
  for scope in auto changed full; do
    env_file="$(run_resolve env GITHUB_EVENT_NAME="${event}" SCOPE_INPUT="${scope}" BASE_SHA="${base_tip}")"
    assert_env_contains "${env_file}" "SCOPE_BASE_REF=${base_sha}" "${scope} ${event} uses merge base, not advanced base tip"
    expected_mode=changed
    [ "${scope}" != full ] || expected_mode=full
    assert_env_contains "${env_file}" "SCOPE_MODE=${expected_mode}" "${scope} ${event} preserves scope mode"
  done
done

# A shallow checkout may not contain the PR head. Make it available for lint
# without changing the checked-out commit that the quality commands will run on.
git branch checkout-tip "${base_tip}"
git branch pr-head "${candidate_sha}"
git clone -q --depth=1 --branch checkout-tip "file://${test_dir}/repo" "${test_dir}/shallow"
(
  cd "${test_dir}/shallow"
  ! git cat-file -e "${candidate_sha}^{commit}" 2>/dev/null
  env_file="$(run_resolve env GITHUB_EVENT_NAME=pull_request BASE_SHA="${base_sha}" PR_HEAD_SHA="${candidate_sha}")"
  assert_env_contains "${env_file}" "SCOPE_MODE=changed" "shallow PR stays scoped"
  [ "$(git merge-base "${base_sha}" "${candidate_sha}")" = "${base_sha}" ]
  [ "$(git rev-parse HEAD)" = "${base_tip}" ]
)

# A failed PR-head fetch keeps the existing scope instead of aborting.
git clone -q --depth=1 --branch checkout-tip "file://${test_dir}/repo" "${test_dir}/unfetchable"
(
  cd "${test_dir}/unfetchable"
  missing_head="$(printf '%040d' 1)"
  env_file="$(run_resolve env GITHUB_EVENT_NAME=pull_request BASE_SHA="${base_sha}" PR_HEAD_SHA="${missing_head}")"
  assert_env_contains "${env_file}" "SCOPE_MODE=changed" "failed PR head fetch keeps changed scope"
)

# Explicit changed scope on pushes retains its existing base-tip behavior.
env_file="$(run_resolve env GITHUB_EVENT_NAME=push SCOPE_INPUT=changed BASE_SHA="${base_tip}")"
assert_env_contains "${env_file}" "SCOPE_BASE_REF=${base_tip}" "changed push preserves supplied base"

# A differentially gated push takes the commit it replaced as its baseline and
# keeps full candidate scope, whatever scope was requested.
assert_push_baseline() {
  local label="$1" before="$2" expected="$3" env_file
  shift 3
  env_file="$(run_resolve env GITHUB_EVENT_NAME=push HOMEBOY_DIFFERENTIAL_GATING=true PUSH_BEFORE_SHA="${before}" "$@")"
  assert_env_contains "${env_file}" "SCOPE_BASE_REF=${expected}" "${label}: baseline ref"
  assert_env_contains "${env_file}" "SCOPE_MODE=full" "${label}: full candidate scope"
  assert_env_contains "${env_file}" "SCOPE_CONTEXT=push" "${label}: push context"
}
for scope in auto changed full; do
  assert_push_baseline "${scope} push" "${base_sha}" "${base_sha}" SCOPE_INPUT="${scope}"
done
# A force push replaces a commit HEAD does not descend from.
assert_push_baseline "force push" "${base_tip}" "${base_tip}"
assert_push_baseline "all-zero before" "$(printf '%040d' 0)" ""
assert_push_baseline "unreachable before" "$(printf '%040d' 1)" ""
assert_push_baseline "ungated push" "${base_sha}" "" HOMEBOY_DIFFERENTIAL_GATING=false
for commands in 'deploy extrachill' release 'review test, release' none; do
  assert_push_baseline "push running '${commands}'" "${base_sha}" "" COMMANDS_INPUT="${commands}"
done
git clone -q --depth=1 --branch pr-head "file://${test_dir}/repo" "${test_dir}/shallow-push"
(
  cd "${test_dir}/shallow-push"
  ! git cat-file -e "${base_sha}^{commit}" 2>/dev/null
  assert_push_baseline "shallow push fetches before" "${base_sha}" "${base_sha}"
  git cat-file -e "${base_sha}^{commit}"
)

# Operations-only invocations never read changed-file scope: skip base ancestry.
for commands in 'deploy extrachill --outdated' 'git subtree php-transformer abc123 --apply' 'deploy extrachill,git status'; do
  log="$(GITHUB_ENV="${test_dir}/ops-env" GITHUB_OUTPUT="${test_dir}/ops-output" GITHUB_EVENT_NAME=pull_request \
    BASE_SHA="${base_tip}" COMMANDS_INPUT="${commands}" bash "${RESOLVE_SCRIPT}")"
  if [[ "${log}" != *"skipping changed-scope resolution"* ]] || [[ "${log}" == *"Fetching base ancestry"* ]]; then
    printf 'FAIL: operations-only PR (%s) skips base ancestry\n%s\n' "${commands}" "${log}"
    exit 1
  fi
  printf 'PASS: operations-only PR (%s) skips base ancestry\n' "${commands}"
  assert_env_contains "${test_dir}/ops-env" "SCOPE_MODE=full" "operations-only PR (${commands}) uses full scope"
  assert_env_contains "${test_dir}/ops-env" "SCOPE_BASE_REF=" "operations-only PR (${commands}) has no base ref"
  assert_env_contains "${test_dir}/ops-env" "SCOPE_CONTEXT=pr" "operations-only PR (${commands}) keeps PR context"
  rm -f "${test_dir}/ops-env" "${test_dir}/ops-output"
done

# Quality commands beside operations keep changed scope.
env_file="$(run_resolve env GITHUB_EVENT_NAME=pull_request BASE_SHA="${base_tip}" COMMANDS_INPUT='review lint,deploy extrachill')"
assert_env_contains "${env_file}" "SCOPE_MODE=changed" "quality beside operations keeps changed scope"

# A baseline ref must not imply changed-file behaviour in context helpers.
(
  source "${SCRIPT_DIR}/context.sh"
  export SCOPE_MODE=full SCOPE_BASE_REF="${base_sha}"
  if is_scoped || [ -n "$(scope_note_for lint)" ] || [ -n "$(scope_note_for test)" ]; then
    printf 'FAIL: full scope with baseline must not be described as changed-only\n'
    exit 1
  fi
  [ "$(scope_base_ref)" = "${base_sha}" ]
)
printf 'PASS: full scope context retains baseline without changed-only notes\n'

# --- scope_flags_for -------------------------------------------------------

assert_flags() {
  local cmd="$1" gating="$2" expected="$3" label="$4" actual
  actual="$(
    SCOPE_MODE=changed SCOPE_BASE_REF=origin/main HOMEBOY_DIFFERENTIAL_GATING="${gating}" \
    bash -c "source '${SCRIPT_DIR}/flags.sh'; scope_flags_for '${cmd}'"
  )"
  if [ "${actual}" != "${expected}" ]; then
    printf 'FAIL: %s (expected %s, got %s)\n' "${label}" "'${expected}'" "'${actual}'"
    exit 1
  fi
  printf 'PASS: %s\n' "${label}"
}

assert_flags lint true '--changed-since origin/main' 'lint stays scoped under differential gating'
assert_flags lint false '--changed-since origin/main' 'lint is scoped without differential gating'
assert_flags review true '--changed-since origin/main' 'review stays scoped'

# Homeboy turns this one changed ref into the extension's exact changed-test
# selection. Without the CLI flag, no selection contract is produced and every
# differential Test silently expands to the full suite (homeboy#11751 W1-3).
assert_flags test true '--changed-since origin/main' 'test is scoped under differential gating'
assert_flags test false '--changed-since origin/main' 'test is scoped without differential gating'

# Never-scoped commands must stay unscoped regardless of gating.
assert_flags release true '' 'release is never scoped'
assert_flags deploy true '' 'deploy is never scoped'

# Nothing is scoped when there is no changed scope to apply.
no_scope="$(SCOPE_MODE=full SCOPE_BASE_REF=origin/main bash -c "source '${SCRIPT_DIR}/flags.sh'; scope_flags_for lint")"
[ -z "${no_scope}" ] || { printf 'FAIL: full scope must not emit --changed-since, got %s\n' "${no_scope}"; exit 1; }
missing_base="$(SCOPE_MODE=changed SCOPE_BASE_REF= bash -c "source '${SCRIPT_DIR}/flags.sh'; scope_flags_for lint")"
[ -z "${missing_base}" ] || { printf 'FAIL: absent base ref must not emit --changed-since, got %s\n' "${missing_base}"; exit 1; }
printf 'PASS: no changed scope emits no flag\n'

printf 'All scope resolver checks passed.\n'
