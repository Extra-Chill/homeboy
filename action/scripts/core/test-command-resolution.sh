#!/usr/bin/env bash

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RESOLVE_COMMANDS="${SCRIPT_DIR}/resolve-commands.sh"
ENFORCE_STATUS="${SCRIPT_DIR}/enforce-final-status.sh"

assert_equals() {
  local expected="$1"
  local actual="$2"
  local label="$3"

  if [ "${expected}" != "${actual}" ]; then
    printf 'FAIL: %s\nexpected: %s\nactual:   %s\n' "${label}" "${expected}" "${actual}"
    exit 1
  fi

  printf 'PASS: %s\n' "${label}"
}

assert_contains() {
  local needle="$1"
  local haystack="$2"
  local label="$3"

  if [[ "${haystack}" != *"${needle}"* ]]; then
    printf 'FAIL: %s\nmissing: %s\noutput:  %s\n' "${label}" "${needle}" "${haystack}"
    exit 1
  fi

  printf 'PASS: %s\n' "${label}"
}

make_temp_file() {
  mktemp "${TMPDIR:-/tmp}/homeboy-action-test.XXXXXX"
}

get_output() {
  local file="$1"
  local key="$2"

  grep -E "^${key}=" "${file}" | tail -1 | cut -d= -f2-
}

run_resolve() {
  local commands="$1"
  local context="${2:-manual}"
  local output_file env_file

  output_file="$(make_temp_file)"
  env_file="$(make_temp_file)"

  GITHUB_OUTPUT="${output_file}" \
    GITHUB_ENV="${env_file}" \
    COMMANDS_INPUT="${commands}" \
    SCOPE_CONTEXT="${context}" \
    bash "${RESOLVE_COMMANDS}" >/dev/null

  printf '%s\n' "${output_file}"
}

release_only_output="$(run_resolve "release")"
assert_equals "" "$(get_output "${release_only_output}" "resolved-commands")" "release-only has no quality commands"
assert_equals "release" "$(get_output "${release_only_output}" "release-commands")" "release-only populates release bucket"
assert_equals "" "$(get_output "${release_only_output}" "operations-commands")" "release-only has no operations commands"

mixed_output="$(run_resolve "review lint,release")"
assert_equals "review lint" "$(get_output "${mixed_output}" "resolved-commands")" "mixed review lint/release keeps lint in quality bucket"
assert_equals "release" "$(get_output "${mixed_output}" "release-commands")" "mixed lint/release keeps release in release bucket"

quality_output="$(run_resolve "review lint,review test,review build")"
assert_equals "review lint,review test,review build" "$(get_output "${quality_output}" "resolved-commands")" "normal review quality commands stay in quality bucket"
assert_equals "" "$(get_output "${quality_output}" "release-commands")" "normal quality commands have no release bucket"
assert_equals "" "$(get_output "${quality_output}" "operations-commands")" "normal quality commands have no operations bucket"

bench_output="$(run_resolve "bench")"
assert_equals "bench" "$(get_output "${bench_output}" "resolved-commands")" "bench enters structured command bucket"
assert_equals "" "$(get_output "${bench_output}" "release-commands")" "bench has no release bucket"
assert_equals "" "$(get_output "${bench_output}" "operations-commands")" "bench has no operations bucket"

cron_output="$(run_resolve "" "cron")"
assert_equals "" "$(get_output "${cron_output}" "resolved-commands")" "cron default has no quality commands"
assert_equals "release" "$(get_output "${cron_output}" "release-commands")" "cron default populates release bucket"

prepare_output="$(HOMEBOY_PREPARE_ONLY=true run_resolve "review test")"
assert_equals "" "$(get_output "${prepare_output}" "resolved-commands")" "prepare-only suppresses quality commands"
assert_equals "" "$(get_output "${prepare_output}" "release-commands")" "prepare-only suppresses release commands"

provision_output="$(EXTENSION_SETUP_INPUT=always run_resolve "none")"
assert_equals "" "$(get_output "${provision_output}" "resolved-commands")" "none runs no quality commands"
assert_equals "" "$(get_output "${provision_output}" "release-commands")" "none runs no release"
assert_equals "true" "$(get_output "${provision_output}" "extension-setup")" "none can still set up extensions"

review_test_output="$(run_resolve "review test")"
assert_equals "true" "$(get_output "${review_test_output}" "has-test")" "review test enables the test budget"
bare_test_output="$(run_resolve "test")"
assert_equals "true" "$(get_output "${bare_test_output}" "has-test")" "bare test enables the test budget"
contest_output="$(run_resolve "contest,review latest")"
assert_equals "false" "$(get_output "${contest_output}" "has-test")" "unrelated commands containing test do not enable the test budget"

git_output="$(run_resolve "git subtree php-transformer abc123 --apply --branch-only")"
assert_equals "git subtree php-transformer abc123 --apply --branch-only" "$(get_output "${git_output}" "operations-commands")" "native git commands preserve their argv in the operations bucket"
assert_equals "" "$(get_output "${git_output}" "resolved-commands")" "native git commands stay out of the quality bucket"
assert_equals "" "$(get_output "${git_output}" "release-commands")" "native git commands stay out of the release bucket"

git_with_quality_output="$(run_resolve "review lint,git subtree php-transformer abc123 --apply")"
assert_equals "review lint" "$(get_output "${git_with_quality_output}" "resolved-commands")" "quality commands remain routed beside a native git command"
assert_equals "git subtree php-transformer abc123 --apply" "$(get_output "${git_with_quality_output}" "operations-commands")" "a native git command routes to operations beside quality commands"

deploy_output="$(run_resolve "deploy extrachill --outdated --dry-run")"
assert_equals "deploy extrachill --outdated --dry-run" "$(get_output "${deploy_output}" "operations-commands")" "deploy routes to the operations bucket"
assert_equals "false" "$(get_output "${deploy_output}" "extension-setup")" "operations-only invocation skips extension runtime setup"
assert_equals "false" "$(get_output "${git_output}" "extension-setup")" "native git invocation skips extension runtime setup"
assert_equals "true" "$(get_output "${review_test_output}" "extension-setup")" "review test runs extension runtime setup"
assert_equals "true" "$(get_output "${release_only_output}" "extension-setup")" "release runs extension runtime setup"
assert_equals "true" "$(get_output "${git_with_quality_output}" "extension-setup")" "quality beside operations runs extension runtime setup"
forced_output="$(EXTENSION_SETUP_INPUT=always run_resolve "deploy extrachill --dry-run")"
assert_equals "true" "$(get_output "${forced_output}" "extension-setup")" "extension-setup: always forces setup for operations-only invocations"
if EXTENSION_SETUP_INPUT=sometimes GITHUB_OUTPUT="$(make_temp_file)" GITHUB_ENV="$(make_temp_file)" \
  COMMANDS_INPUT="deploy extrachill" bash "${RESOLVE_COMMANDS}" >/dev/null 2>&1; then
  printf 'FAIL: invalid extension-setup value is rejected\n'
  exit 1
fi
printf 'PASS: invalid extension-setup value is rejected\n'

for inferred_context in pr push cron manual; do
  inferred_output="$(run_resolve "" "${inferred_context}")"
  assert_equals "" "$(get_output "${inferred_output}" "operations-commands")" "${inferred_context} context never infers an operations command"
done

enforce_output="$(RESULTS='{}' COMMANDS='' OPERATIONS_RESULTS='' PR_ACTIVE='' bash "${ENFORCE_STATUS}")"
assert_contains "No quality gate commands to enforce" "${enforce_output}" "release-only final status skips quality enforcement"

git_failure_output="$(RESULTS='{}' COMMANDS='' OPERATIONS_RESULTS='{"git subtree php-transformer abc123 --apply":"fail"}' PR_ACTIVE='' bash "${ENFORCE_STATUS}" || true)"
assert_contains "One or more operations commands failed" "${git_failure_output}" "a failed native git operation fails the final status"

printf 'All command resolution checks passed.\n'
