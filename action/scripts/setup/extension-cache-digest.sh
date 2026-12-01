#!/usr/bin/env bash
# Content digest for a rolling extension CI cache.
#
# Rolling caches hold content-addressed download stores (package-manager
# caches). GitHub Actions never overwrites an existing cache key, so a rolling
# cache is saved under a key derived from what it contains: a new entry only
# when the installs added files, and no duplicate when nothing changed.
#
# The digest covers relative file paths only. Stores like these name files by
# content hash, so new downloads always add paths, while index rewrites, mtimes
# and appended metadata do not trigger a new save.
#
# Only the repository's default branch saves. GitHub scopes caches by ref: an
# entry saved on a pull request or feature branch can only be restored by that
# ref, yet it counts toward the repository cache limit and evicts the
# default-branch caches every ref depends on. Other refs restore read-only.
#
# Usage:
#   CACHE_PATHS=<newline list> extension-cache-digest.sh snapshot
#     -> digest=<sha256 or empty>, files=<count>
#   CACHE_PATHS=<newline list> RESTORED_DIGEST=<digest> GITHUB_REF=<ref> \
#     DEFAULT_BRANCH=<branch> extension-cache-digest.sh plan-save
#     -> digest=<sha256 or empty>, files=<count>, save=true|false
#   GH_TOKEN=<token> GITHUB_REPOSITORY=<owner/repo> GITHUB_REF=<ref> \
#     CACHE_PREFIX=<os>-<namespace>-rolling- KEEP_KEY=<saved key> \
#     extension-cache-digest.sh prune
#
# Prune: restore only ever takes the newest entry under the prefix, so every
# older entry on the same ref is unreachable yet still counts toward the
# repository cache limit. After a successful save, delete the entries under
# the prefix on this ref that were created before the one just saved. Newer
# entries (a concurrent matrix job's save) are left alone so two jobs cannot
# delete each other's entries. Pruning needs `actions: write`; it is
# best-effort and never fails the run.
set -euo pipefail

mode="${1:-snapshot}"

prune() {
  local prefix="${CACHE_PREFIX:-}" keep="${KEEP_KEY:-}" ref="${GITHUB_REF:-}" repo="${GITHUB_REPOSITORY:-}"
  if [ -z "${prefix}" ] || [ -z "${keep}" ] || [ -z "${ref}" ] || [ -z "${repo}" ]; then
    echo "Rolling cache prune skipped: missing prefix, key, ref or repository."
    return 0
  fi
  if ! command -v gh >/dev/null 2>&1; then
    echo "Rolling cache prune skipped: gh CLI unavailable."
    return 0
  fi
  local listing
  if ! listing="$(gh api -X GET "repos/${repo}/actions/caches" --paginate \
      -f key="${prefix}" -f ref="${ref}" -F per_page=100 \
      --jq '.actions_caches[] | [(.id | tostring), .key, .created_at] | @tsv' 2>/dev/null)"; then
    echo "::warning::Rolling cache prune skipped: could not list caches on '${ref}'."
    return 0
  fi
  local kept_at
  kept_at="$(awk -F'\t' -v k="${keep}" '$2 == k { print $3; exit }' <<< "${listing}")"
  if [ -z "${kept_at}" ]; then
    echo "Rolling cache prune skipped: saved entry '${keep}' not listed on '${ref}'."
    return 0
  fi
  local id key created deleted=0 failed=0
  while IFS=$'\t' read -r id key created; do
    [ -n "${id}" ] || continue
    [ "${key}" != "${keep}" ] || continue
    [[ "${key}" == "${prefix}"* ]] || continue
    [[ "${created}" < "${kept_at}" ]] || continue
    if gh api -X DELETE "repos/${repo}/actions/caches/${id}" >/dev/null 2>&1; then
      deleted=$((deleted + 1))
    else
      failed=$((failed + 1))
    fi
  done <<< "${listing}"
  echo "Rolling cache prune: deleted ${deleted} superseded entries on '${ref}'."
  if [ "${failed}" -gt 0 ]; then
    echo "::warning::Rolling cache prune could not delete ${failed} entries (needs 'actions: write')."
  fi
  return 0
}

if [ "${mode}" = "prune" ]; then
  prune
  exit 0
fi

paths="${CACHE_PATHS:-}"

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | cut -d' ' -f1
  else
    shasum -a 256 | cut -d' ' -f1
  fi
}

listing=""
files=0
while IFS= read -r cache_path; do
  [ -n "${cache_path}" ] || continue
  [ -d "${cache_path}" ] || continue
  entries="$(cd "${cache_path}" && find . -type f | LC_ALL=C sort)"
  [ -n "${entries}" ] || continue
  count="$(printf '%s\n' "${entries}" | wc -l | tr -d ' ')"
  files=$((files + count))
  listing="${listing}== ${cache_path}"$'\n'"${entries}"$'\n'
done <<< "${paths}"

digest=""
if [ "${files}" -gt 0 ]; then
  digest="$(printf '%s' "${listing}" | sha256)"
fi

{
  echo "digest=${digest}"
  echo "files=${files}"
} >> "${GITHUB_OUTPUT}"

case "${mode}" in
  snapshot)
    echo "Rolling cache holds ${files} files."
    ;;
  plan-save)
    save=false
    default_ref=""
    [ -z "${DEFAULT_BRANCH:-}" ] || default_ref="refs/heads/${DEFAULT_BRANCH}"
    if [ -n "${digest}" ] && [ "${digest}" != "${RESTORED_DIGEST:-}" ]; then
      if [ -n "${default_ref}" ] && [ "${GITHUB_REF:-}" = "${default_ref}" ]; then
        save=true
      fi
    fi
    echo "save=${save}" >> "${GITHUB_OUTPUT}"
    if [ "${save}" = "true" ]; then
      echo "Rolling cache changed (${files} files); saving a new entry."
    elif [ -n "${digest}" ] && [ "${digest}" != "${RESTORED_DIGEST:-}" ]; then
      echo "Rolling cache changed (${files} files) on '${GITHUB_REF:-}', not the default branch; restore-only."
    else
      echo "Rolling cache unchanged (${files} files); nothing to save."
    fi
    ;;
  *)
    echo "::error::Unknown extension cache digest mode '${mode}'." >&2
    exit 1
    ;;
esac
