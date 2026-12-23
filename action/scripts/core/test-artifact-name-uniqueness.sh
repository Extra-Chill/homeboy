#!/usr/bin/env bash

# Artifact names must be unique per workflow run.
#
# Regression guard for #483: two operations invocations in one job produced
# byte-identical artifact suffixes, so the second upload failed with
#
#   Failed to CreateArtifact: (409) Conflict: an artifact with this name
#   already exists on the workflow run
#
# and reported the whole job as failed even though every command in it
# succeeded. The cause was that `resolved-commands` — the only field meant to
# distinguish invocations — is empty for deploy/git, which route to
# `operations-commands` instead. This asserts the suffix distinguishes
# invocations by operations commands AND by the step's own instance id, so
# even two identical command lists in one job cannot collide.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fail=0
check() { if [ "$2" = "$3" ]; then echo "PASS: $1"; else echo "FAIL: $1 (expected '$3', got '$2')"; fail=1; fi; }
differs() { if [ "$2" != "$3" ]; then echo "PASS: $1"; else echo "FAIL: $1 (both '$2')"; fail=1; fi; }

# Mirror of the suffix construction in action.yml's "Resolve artifact names".
suffix() {
  local artifact_suffix="${1}-${2}-${3}-${4}-${5}-${6}"
  [ -n "${7:-}" ] && artifact_suffix="${artifact_suffix}-php${7}"
  [ -n "${8:-}" ] && artifact_suffix="${artifact_suffix}-node${8}"
  artifact_suffix="$(printf '%s' "${artifact_suffix}" | tr -cs 'A-Za-z0-9._-' '-')"
  artifact_suffix="${artifact_suffix#-}"
  artifact_suffix="${artifact_suffix%-}"
  [ -z "${artifact_suffix}" ] && artifact_suffix="${4:-homeboy}"
  printf '%s' "${artifact_suffix}"
}

# The exact #483 shape: same component, job, runner; deploy then verify.
# resolved-commands is empty for both because operations commands route
# elsewhere — this is what made the old suffix collapse.
a="$(suffix extrachill-network '' 'deploy extrachill-site data-machine-events --version 0.63.4' deploy __run Linux 8.4 24)"
b="$(suffix extrachill-network '' 'deploy extrachill-site --check' deploy __run_2 Linux 8.4 24)"
differs "deploy and verify invocations get distinct suffixes" "$a" "$b"

# Two invocations of the *same* command list must still differ: the instance
# id is what guarantees it, not the command text.
c="$(suffix extrachill-network '' 'deploy prod --check' ops __run Linux '' '')"
d="$(suffix extrachill-network '' 'deploy prod --check' ops __run_2 Linux '' '')"
differs "identical command lists in one job still differ by instance id" "$c" "$d"

# Quality invocations keep distinguishing on resolved-commands.
e="$(suffix my-plugin 'review lint' '' quality __run Linux 8.3 20)"
f="$(suffix my-plugin 'review test' '' quality __run_2 Linux 8.3 20)"
differs "quality invocations still differ by resolved commands" "$e" "$f"

# Sanity: the suffix is still a valid artifact name (no forbidden characters).
for s in "$a" "$b" "$c" "$d" "$e" "$f"; do
  case "$s" in
    *[!A-Za-z0-9._-]*) echo "FAIL: suffix contains an invalid character: $s"; fail=1 ;;
  esac
  [ -n "$s" ] || { echo "FAIL: empty suffix"; fail=1; }
done
echo "PASS: every suffix is a valid, non-empty artifact name"

# The action must actually feed both disambiguators into that construction.
grep -q 'OPERATIONS_COMMANDS_VALUE: ${{ steps.resolve-commands.outputs.operations-commands }}' "${ROOT_DIR}/action.yml" \
  && echo "PASS: action.yml passes operations-commands into the suffix" \
  || { echo "FAIL: action.yml does not pass operations-commands into the suffix"; fail=1; }
grep -q 'ACTION_INSTANCE_VALUE: ${{ github.action }}' "${ROOT_DIR}/action.yml" \
  && echo "PASS: action.yml passes the step instance id into the suffix" \
  || { echo "FAIL: action.yml does not pass the step instance id into the suffix"; fail=1; }

# Every uploaded artifact must derive its name from the shared suffix.
# #483 was fixed for homeboy-ci-results while homeboy-phase-progress kept its
# own `${{ github.job }}-${{ runner.os }}` name, which is identical for two
# invocations in one job — so the job still failed on a 409, just on a
# different artifact. One suffix, one place, no exceptions.
bypassed="$(grep -nE '^\s+name: homeboy-' "${ROOT_DIR}/action.yml" || true)"
if [ -n "${bypassed}" ]; then
  echo "FAIL: an artifact name bypasses the shared suffix:"
  printf '%s\n' "${bypassed}"
  fail=1
else
  echo "PASS: no artifact name bypasses the shared suffix"
fi

for out in homeboy-ci-results homeboy-observations homeboy-phase-progress; do
  grep -q "echo \"${out}=${out}-\${artifact_suffix}\"" "${ROOT_DIR}/action.yml" \
    && echo "PASS: ${out} is derived from the shared suffix" \
    || { echo "FAIL: ${out} is not derived from the shared suffix"; fail=1; }
done

# A generated composite calls the action twice for one component, setup then
# release, and both see `github.action` as `__self`. Run the real step twice
# with identical values: the names must still differ, and the first stays as is.
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT
awk '/^    - name: Resolve artifact names$/ { step = 1; next }
     step && /^    - name: / { exit }
     step && /^      run: \|$/ { body = 1; next }
     body { sub(/^        /, ""); print }' "${ROOT_DIR}/action.yml" > "${work}/step.sh"
invoke() {
  : > "${work}/$1"
  PORTABLE_ID_VALUE="$2" COMMANDS_VALUE='' OPERATIONS_COMMANDS_VALUE='' PHP_VALUE=8.5 NODE_VALUE=24 \
    JOB_VALUE=monorepo ACTION_INSTANCE_VALUE=__self RUNNER_OS_VALUE=Linux \
    RUNNER_TEMP="${work}" GITHUB_OUTPUT="${work}/$1" bash --noprofile --norc -e -o pipefail "${work}/step.sh"
}
name() { sed -n "s/^$2=//p" "${work}/$1"; }
invoke setup extrachill-docs
invoke other extrachill-docs-extra
invoke release extrachill-docs
for out in homeboy-ci-results homeboy-observations homeboy-phase-progress operations-stem; do
  differs "nested setup and release invocations get distinct ${out}" "$(name setup "${out}")" "$(name release "${out}")"
done
check "a first invocation keeps its plain name" "$(name setup homeboy-ci-results)" \
  "homeboy-ci-results-extrachill-docs-monorepo-__self-Linux-php8.5-node24"
check "another component is not counted as a repeat" "$(name other homeboy-ci-results)" \
  "homeboy-ci-results-extrachill-docs-extra-monorepo-__self-Linux-php8.5-node24"

[ "$fail" -eq 0 ] || exit 1
echo "All artifact name uniqueness checks passed."
