#!/usr/bin/env bash
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/import-release-candidate.sh"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

repo="$scratch/source"
checkout="$scratch/checkout"
bundle="$scratch/release.bundle"
tag=v1.0.1

git init -q -b main "$repo"
git -C "$repo" config user.name 'Homeboy Test'
git -C "$repo" config user.email homeboy@example.test
git -C "$repo" commit -qm base --allow-empty
git -C "$repo" commit -qm 'fix: tested source' --allow-empty
source_sha=$(git -C "$repo" rev-parse HEAD)
git -C "$repo" switch -q --detach
git -C "$repo" commit -qm "release: $tag" --allow-empty
release_sha=$(git -C "$repo" rev-parse HEAD)
git -C "$repo" tag -am "Release $tag" "$tag"
git -C "$repo" bundle create "$bundle" "refs/tags/$tag" "^$source_sha"

git clone -q --depth=1 --no-tags -b main "file://$repo" "$checkout"
cd "$checkout"
git switch -q --detach "$source_sha"
test "$(git rev-parse --is-shallow-repository)" = true
for expected in '' "$source_sha"; do
  if bash "$script" "$bundle" "$tag" "$expected"; then
    echo "Import unexpectedly accepted expected commit '${expected:-<empty>}'" >&2
    exit 1
  fi
  test "$(git rev-parse HEAD)" = "$source_sha"
  test -z "$(git tag --list "$tag")"
done

bash "$script" "$bundle" "$tag" "$release_sha"
test "$(git rev-parse HEAD)" = "$release_sha"
test "$(git rev-parse "refs/tags/$tag")" = "$(git -C "$repo" rev-parse "refs/tags/$tag")"
echo 'Release candidate import tests passed.'
