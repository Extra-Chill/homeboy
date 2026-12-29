#!/usr/bin/env bash
set -euo pipefail

binary="$1"
bundle="$RUNNER_TEMP/release-candidate/release.bundle"
result="$RUNNER_TEMP/push-release.json"

tag_ref="refs/tags/$CANDIDATE_TAG"
[ "$(git rev-parse HEAD)" = "$SOURCE_SHA" ]
# Import into a separate ref first, preserving any remote tag of the same name.
git fetch --no-tags "$bundle" "$tag_ref:refs/homeboy/candidate"
commit=$(git rev-parse 'refs/homeboy/candidate^{commit}')
[ "$commit" = "$CANDIDATE_COMMIT" ]
[ "$(git show -s --format=%P "$commit")" = "$SOURCE_SHA" ]
remote_tag=$(git rev-parse --verify "$tag_ref" 2>/dev/null || true)
git update-ref "$tag_ref" refs/homeboy/candidate
git checkout --detach "$commit"
chmod +x "$binary"

push_prepared() {
  rm -f "$result"
  "$binary" --output "$result" release homeboy --path . --exact \
    --push-prepared "$SOURCE_SHA" --git-identity bot --apply
}

use_early=true
if ! push_prepared; then
  if ! jq -e '.data.result.run.result.steps[] | select(.id == "git.push") | .data.reason == "release-version-taken"' "$result" >/dev/null; then
    exit 1
  fi
  echo '::notice::The candidate version was taken; preparing again from the tested source.'
  git checkout --detach "$SOURCE_SHA"
  if [ -n "$remote_tag" ]; then
    git update-ref "$tag_ref" "$remote_tag"
  else
    git update-ref -d "$tag_ref"
  fi
  git fetch origin --tags
  "$binary" extension install "$GITHUB_WORKSPACE/extensions/rust"
  # Do not publish the replacement's outputs until the push succeeds.
  replacement="$RUNNER_TEMP/replacement-outputs"
  : > "$replacement"
  GITHUB_OUTPUT="$replacement" bash .github/prepare-release-candidate.sh "$binary"
  [ -s "$replacement" ] || exit 0  # Covered by a newer release.
  push_prepared
  use_early=false
fi
version=$(jq -er '.data.result.new_version' "$result")
tag=$(jq -er '.data.result.tag' "$result")
prefix="artifacts-late-$(git rev-parse HEAD)"
if [ "$use_early" = true ]; then prefix="artifacts-early-$commit"; fi
printf 'release-version=%s\nrelease-tag=%s\nprepared=true\nartifact-prefix=%s\nuse-early=%s\n' \
  "$version" "$tag" "$prefix" "$use_early" >> "$GITHUB_OUTPUT"
