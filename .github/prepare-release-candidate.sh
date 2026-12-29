#!/usr/bin/env bash
# Called with the tested source checked out and the release extension installed.
set -euo pipefail

binary="$1"
result="$RUNNER_TEMP/prepare-release.json"
source_sha="$(git rev-parse HEAD)"
status=0
"$binary" --output "$result" release homeboy --path . --exact --prepare-only \
  --skip-checks --skip-publish --git-identity bot --apply || status=$?
if jq -e '.data.result.skipped_reason == "release-superseded"' "$result" >/dev/null; then
  echo '::notice::A newer release already contains this source; standing down.'
  exit 0
fi
if [ "$status" -ne 0 ]; then
  jq . "$result" >&2
  exit "$status"
fi
version=$(jq -er '.data.result | select(.status == "prepared") | .new_version' "$result")
tag=$(jq -er '.data.result.tag' "$result")
commit=$(git rev-parse HEAD)
[ "$(git show -s --format=%P "$commit")" = "$source_sha" ]
[ "$(git rev-parse "refs/tags/$tag^{commit}")" = "$commit" ]
printf 'release-version=%s\nrelease-tag=%s\nrelease-commit=%s\n' "$version" "$tag" "$commit" >> "$GITHUB_OUTPUT"
