#!/usr/bin/env bash
#
# Retry the newest core release that was tagged but never published because
# GitHub had no runner for one of its builds (#21272).
#
# `release.yml` dispatches one recovery after a push run fails. A recovery run
# calls this script from `verify-published` to retry without waiting for the
# scheduled sweep in `release-integrity.yml`. Only a build that never got a
# runner is retried; any other failure is left for a person to inspect.
#
# Usage: release-tag-recovery.sh [calling recovery run ID]
# Without an ID, inspect the latest attempt at publishing the newest core tag.
#
# Environment:
#   GITHUB_REPOSITORY  (required) owner/repo
#   GH_TOKEN           (required by `gh`) needs actions: write, contents: read
#   RELEASE_BRANCH     (optional, default main) ref the dispatch runs from
#
# Exit 0 = dispatched, or nothing to retry.
# Exit 1 = a lookup or the dispatch failed. A failed lookup dispatches nothing.

set -euo pipefail

CALLING_RUN="${1:-}"
RELEASE_BRANCH="${RELEASE_BRANCH:-main}"
API="repos/${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

# To stderr, because callers redirect a lookup's stdout to a file.
lookup_failed() {
  echo "::error::Release tag recovery could not read $1; dispatching nothing." >&2
  sed 's/^/gh: /' "${WORK}/err" >&2
  exit 1
}

# lookup <description> <api path> <jq filter>: print the filtered response.
lookup() {
  if ! gh api "${API}/$2" > "${WORK}/response" 2> "${WORK}/err" ||
    ! jq -r "$3" "${WORK}/response" 2> "${WORK}/err"; then
    lookup_failed "$1"
  fi
}

lookup "the repository's tags" "git/matching-refs/tags/v" \
  '.[].ref | ltrimstr("refs/tags/")' > "${WORK}/tags"
# Extensions and the desktop app are tagged `<component-id>-vX.Y.Z`.
TAG="$(grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' "${WORK}/tags" | sort -V | tail -n 1 || true)"
if [ -z "${TAG}" ]; then
  echo "::notice::No core release tag exists."
  exit 0
fi

# This endpoint resolves published releases only; a draft is a 404 here.
if gh api "${API}/releases/tags/${TAG}" > /dev/null 2> "${WORK}/err"; then
  echo "::notice::${TAG} is published."
  exit 0
elif ! grep -Fq 'HTTP 404' "${WORK}/err"; then
  lookup_failed "the release for ${TAG}"
fi

# One response answers both "is a run active" and "which run came last", so a
# run cannot finish between the two questions.
lookup "the Release runs" "actions/workflows/release.yml/runs?per_page=100" \
  '.workflow_runs | sort_by(.run_started_at) | reverse | .[]
   | [.id, .status, .conclusion // "none", .head_sha, .display_title] | @tsv' > "${WORK}/runs"
ACTIVE="$(awk -F '\t' -v calling="${CALLING_RUN}" '$1 != calling && $2 != "completed" { print $1; exit }' "${WORK}/runs")"
if [ -n "${ACTIVE}" ]; then
  echo "::notice::${TAG} is not published, but Release run ${ACTIVE} is still active."
  exit 0
fi

# A recovery run carries its tag in its title (`run-name` in release.yml). Any
# other run that publishes this tag started from the tagged commit, or from its
# parent when the run created the release commit itself.
lookup "the commit of ${TAG}" "commits/${TAG}" '.sha, .parents[].sha' > "${WORK}/commits"

while IFS=$'\t' read -r RUN STATUS CONCLUSION HEAD TITLE; do
  # A calling recovery may retry only its own attempt at the newest tag.
  if [ -n "${CALLING_RUN}" ] && { [ "${RUN}" != "${CALLING_RUN}" ] || [ "${TITLE}" != "Release ${TAG}" ]; }; then
    continue
  fi
  if [ "${TITLE}" != "Release ${TAG}" ]; then
    # A run titled for another tag never published this one.
    if [[ "${TITLE}" =~ ^Release\ v[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
      ! grep -Fxq "${HEAD}" "${WORK}/commits"; then
      continue
    fi
  fi

  # `attempted`: `verify-published` runs exactly when the run had a tag to
  # publish. `unassigned`: cancelled builds that never got a runner. `other`:
  # builds that did not succeed for any other reason.
  lookup "the jobs of Release run ${RUN}" "actions/runs/${RUN}/jobs?per_page=100" '
    [.jobs[] | select(.name | startswith("build ("))] as $builds
    | def unassigned: .conclusion == "cancelled" and (.runner_id // 0) == 0;
    [ any(.jobs[]; .name == "Verify GitHub Release published" and .conclusion != "skipped"),
      ([$builds[] | select(unassigned)] | length),
      ([$builds[] | select(.conclusion != "success" and (unassigned | not))] | length)
    ] | @tsv' > "${WORK}/verdict"
  IFS=$'\t' read -r ATTEMPTED UNASSIGNED OTHER < "${WORK}/verdict"

  if [ "${TITLE}" != "Release ${TAG}" ] && [ "${ATTEMPTED}" != "true" ]; then
    continue
  fi

  # A run someone cancelled concludes `cancelled`; a runner shortage concludes
  # `failure`, because `verify-published` fails. When that job is calling us,
  # the run has no conclusion yet, so the finished builds decide.
  if { [ "${CONCLUSION}" != "failure" ] &&
    ! [[ "${RUN}" == "${CALLING_RUN}" && "${STATUS}" == "in_progress" && "${CONCLUSION}" == "none" ]]; } ||
    [ "${UNASSIGNED}" -eq 0 ] || [ "${OTHER}" -ne 0 ]; then
    echo "::warning::${TAG} is not published, and Release run ${RUN} (${CONCLUSION}) did not fail only for want of a runner. Inspect it, then recover with a workflow_dispatch Release run using release_tag=${TAG}."
    exit 0
  fi

  if ! gh workflow run release.yml --repo "${GITHUB_REPOSITORY}" --ref "${RELEASE_BRANCH}" -f release_tag="${TAG}"; then
    echo "::error::Could not dispatch recovery for ${TAG}."
    exit 1
  fi
  echo "::warning::Dispatched recovery for ${TAG}: a build in Release run ${RUN} was cancelled without getting a runner."
  exit 0
done < "${WORK}/runs"

echo "::warning::${TAG} is not published, and no recent Release run tried to publish it. Recover with a workflow_dispatch Release run using release_tag=${TAG}."
