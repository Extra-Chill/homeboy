#!/usr/bin/env bash
set -euo pipefail

bundle="$1"
tag_ref="refs/tags/$2"
expected_commit="$3"

if [ -z "$expected_commit" ]; then
  echo '::error::An expected commit is required to import a release candidate.' >&2
  exit 1
fi

# Verify the bundled tag before replacing any local tag or switching HEAD.
git fetch --no-tags "$bundle" "$tag_ref"
commit=$(git rev-parse --verify 'FETCH_HEAD^{commit}')
if [ "$commit" != "$expected_commit" ]; then
  echo "::error::Bundled release tag points to $commit, expected $expected_commit." >&2
  exit 1
fi

git update-ref "$tag_ref" FETCH_HEAD
git checkout --detach "$commit"
git submodule update --init --recursive
