#!/usr/bin/env bash

set -euo pipefail

prepared_ref="${PREPARED_REF:-}"
release_branch="${RELEASE_BRANCH:-main}"
release_branch="${release_branch#refs/heads/}"

# GitHub's Git smart-HTTP endpoint authenticates with Basic credentials, using
# `x-access-token` as the username for both GITHUB_TOKEN and GitHub App
# installation tokens. It rejects a Bearer header with "invalid credentials",
# and git then falls back to prompting for a username, which fails in CI as
# "could not read Username". Bearer is correct for the REST API, not for Git.
remote_git() {
  if [ -n "${SOURCE_TOKEN:-}" ]; then
    local basic_credentials
    basic_credentials="$(printf 'x-access-token:%s' "${SOURCE_TOKEN}" | base64 | tr -d '\n')"
    git -c "http.extraheader=AUTHORIZATION: basic ${basic_credentials}" "$@"
  else
    git "$@"
  fi
}

remote_ls() {
  remote_git ls-remote origin "$@"
}

if [ -z "${prepared_ref}" ]; then
  echo "source-sha=$(git rev-parse HEAD)" >> "${GITHUB_OUTPUT}"
  echo "source-ref=event" >> "${GITHUB_OUTPUT}"
  exit 0
fi

if [[ "${prepared_ref}" =~ ^[0-9a-fA-F]{40}$ ]]; then
  source_sha="${prepared_ref,,}"
else
  refs="$(remote_ls \
    "refs/heads/${prepared_ref}" \
    "refs/tags/${prepared_ref}" \
    "refs/tags/${prepared_ref}^{}")"
  source_sha="$(printf '%s\n' "${refs}" | awk '$2 ~ /refs\/tags\/.*\^\{\}$/ {print $1; exit}')"
  [ -n "${source_sha}" ] || source_sha="$(printf '%s\n' "${refs}" | awk 'NF {print $1; exit}')"
fi

if ! [[ "${source_sha:-}" =~ ^[0-9a-f]{40}$ ]]; then
  echo "::error::prepared-ref '${prepared_ref}' did not resolve to a commit SHA."
  exit 1
fi

branch_sha="$(remote_ls "refs/heads/${release_branch}" | awk 'NF {print $1; exit}')"
if [ -z "${branch_sha}" ]; then
  echo "::error::release branch '${release_branch}' could not be resolved on origin."
  exit 1
fi

# The branch may move past the prepared source while it is being tested. With
# RELEASE_EXACT the release ships that source alone, so being on the branch is
# enough. Fetch the branch to check that: actions/checkout sets its
# remote-tracking ref to the commit that triggered the run, not to the tip.
if [ "${source_sha}" != "${branch_sha}" ] && [ "${RELEASE_EXACT:-false}" = "true" ]; then
  remote_git fetch --quiet --no-tags origin "refs/heads/${release_branch}"
  if ! git merge-base --is-ancestor "${source_sha}" FETCH_HEAD; then
    echo "::error::prepared-ref '${prepared_ref}' resolved to ${source_sha}, which is not on origin/${release_branch}."
    exit 1
  fi
elif [ "${source_sha}" != "${branch_sha}" ]; then
  message="prepared-ref '${prepared_ref}' resolved to ${source_sha}, but origin/${release_branch} is ${branch_sha}; superseded by ${branch_sha}; next run will release."
  echo "::notice::${message}"
  echo "stale=true" >> "${GITHUB_OUTPUT}"
  echo "### Release skipped: prepared source superseded" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
  echo "${message}" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
  exit 0
fi

echo "Resolved prepared-ref '${prepared_ref}' to ${source_sha} (origin/${release_branch} is ${branch_sha})."
{
  echo "source-sha=${source_sha}"
  echo "source-ref=${prepared_ref}"
  echo "stale=false"
} >> "${GITHUB_OUTPUT}"
