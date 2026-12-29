#!/usr/bin/env bash
set -euo pipefail

scripts="$(cd "$(dirname "$0")" && pwd)"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

# Stand in for the CLI's structured responses; refs, bundles and pushes use Git.
binary="$scratch/homeboy"
cat > "$binary" <<'SH'
#!/usr/bin/env bash
set -euo pipefail

if [[ "$*" == "extension install $GITHUB_WORKSPACE/extensions/rust" ]]; then
  exit 0
fi
output=$2
head=$(git rev-parse HEAD)
case "$*" in
  "--output $output release homeboy --path . --exact --prepare-only --skip-checks --skip-publish --git-identity bot --apply")
    test "$head" = "$SOURCE_SHA"
    if git merge-base --is-ancestor "$SOURCE_SHA" 'refs/tags/v1.0.1^{commit}'; then
      printf '%s\n' '{"data":{"result":{"skipped_reason":"release-superseded"}}}' > "$output"
      exit 0
    fi
    git commit -qm 'release: v1.0.2' --allow-empty
    git tag -am 'Release v1.0.2' v1.0.2
    printf '%s\n' '{"data":{"result":{"status":"prepared","new_version":"1.0.2","tag":"v1.0.2"}}}' > "$output"
    ;;
  "--output $output release homeboy --path . --exact --push-prepared $SOURCE_SHA --git-identity bot --apply")
    test "$(git show -s --format=%P HEAD)" = "$SOURCE_SHA"
    tag=$(git describe --exact-match HEAD)
    if [[ -n "$(git ls-remote --refs origin "refs/tags/$tag")" ]]; then
      printf '%s\n' '{"data":{"result":{"run":{"result":{"steps":[{"id":"git.push","data":{"reason":"release-version-taken"}}]}}}}}' > "$output"
      exit 1
    fi
    if ! git push -q --atomic origin HEAD:refs/heads/main "refs/tags/$tag"; then
      printf '%s\n' '{"data":{"result":{"run":{"result":{"steps":[{"id":"git.push","data":{"success":false}}]}}}}}' > "$output"
      exit 1
    fi
    jq -n --arg version "${tag#v}" --arg tag "$tag" '{data:{result:{new_version:$version,tag:$tag}}}' > "$output"
    ;;
  *) echo "Unexpected Homeboy invocation: $*" >&2; exit 1 ;;
esac
SH

run_case() (
  outcome=$1 expected_status=$2 expected_tag=$3 expected_prefix=$4 expected_early=$5
  echo "Testing release handoff: $outcome"
  repo="$scratch/$outcome/source"
  remote="$scratch/$outcome/remote.git"
  export GITHUB_WORKSPACE="$scratch/$outcome/checkout"
  export RUNNER_TEMP="$scratch/$outcome/runner"
  export GITHUB_OUTPUT="$RUNNER_TEMP/outputs"
  export CANDIDATE_TAG=v1.0.1
  mkdir -p "$RUNNER_TEMP/release-candidate"
  : > "$GITHUB_OUTPUT"

  git init -q --bare -b main "$remote"
  git init -q -b main "$repo"
  cd "$repo"
  git config user.name 'Homeboy Test'
  git config user.email homeboy@example.test
  git remote add origin "$remote"
  mkdir .github
  cp "$scripts/prepare-release-candidate.sh" .github/
  git add .github
  git commit -qm base
  base=$(git rev-parse HEAD)
  git commit -qm 'fix: tested source' --allow-empty
  SOURCE_SHA=$(git rev-parse HEAD)
  export SOURCE_SHA
  git push -q origin main

  git switch -q --detach
  git commit -qm 'release: v1.0.1' --allow-empty
  CANDIDATE_COMMIT=$(git rev-parse HEAD)
  export CANDIDATE_COMMIT
  git tag -am 'Release v1.0.1' "$CANDIDATE_TAG"
  git bundle create "$RUNNER_TEMP/release-candidate/release.bundle" "refs/tags/$CANDIDATE_TAG" "^$SOURCE_SHA"
  git tag -d "$CANDIDATE_TAG" >/dev/null
  git switch -q main

  case "$outcome" in
    replaced)
      # A competing release took the version but did not include the tested source.
      git tag -am 'Competing release' "$CANDIDATE_TAG" "$base"
      git push -q origin "refs/tags/$CANDIDATE_TAG"
      ;;
    covered)
      git commit -qm 'release: competing release covers tested source' --allow-empty
      git tag -am 'Competing release' "$CANDIDATE_TAG"
      git push -q --atomic origin main "refs/tags/$CANDIDATE_TAG"
      ;;
    rejected)
      printf '#!/bin/sh\nexit 1\n' > "$remote/hooks/pre-receive"
      chmod +x "$remote/hooks/pre-receive"
      ;;
  esac
  refs_before=$(git -C "$remote" show-ref)

  git clone -q "$remote" "$GITHUB_WORKSPACE"
  cd "$GITHUB_WORKSPACE"
  git config user.name 'Homeboy Test'
  git config user.email homeboy@example.test
  git switch -q --detach "$SOURCE_SHA"

  status=0
  bash "$scripts/push-release-candidate.sh" "$binary" || status=$?
  test "$status" = "$expected_status"
  if [[ -z "$expected_tag" ]]; then
    test ! -s "$GITHUB_OUTPUT"
    test "$(git -C "$remote" show-ref)" = "$refs_before"
    if [[ "$outcome" == covered ]]; then
      jq -e '.data.result.skipped_reason == "release-superseded"' "$RUNNER_TEMP/prepare-release.json" >/dev/null
    else
      test ! -e "$RUNNER_TEMP/prepare-release.json"
      jq -e '.data.result.run.result.steps[] | select(.id == "git.push") | .data.success == false' "$RUNNER_TEMP/push-release.json" >/dev/null
    fi
    exit 0
  fi

  commit=$(git -C "$remote" rev-parse "refs/tags/$expected_tag^{commit}")
  test "$(git -C "$remote" rev-parse main)" = "$commit"
  test "$(git show -s --format=%P "$commit")" = "$SOURCE_SHA"
  if [[ "$expected_early" == true ]]; then
    test "$commit" = "$CANDIDATE_COMMIT"
  else
    test "$(git -C "$remote" rev-parse "refs/tags/$CANDIDATE_TAG^{commit}")" = "$base"
  fi
  printf 'release-version=%s\nrelease-tag=%s\nprepared=true\nartifact-prefix=%s-%s\nuse-early=%s\n' \
    "${expected_tag#v}" "$expected_tag" "$expected_prefix" "$commit" "$expected_early" > "$RUNNER_TEMP/expected"
  diff -u "$RUNNER_TEMP/expected" "$GITHUB_OUTPUT"
)

while read -r outcome status tag prefix use_early; do
  run_case "$outcome" "$status" "$tag" "$prefix" "$use_early"
done <<'CASES'
pushed   0 v1.0.1 artifacts-early true
replaced 0 v1.0.2 artifacts-late  false
covered  0
rejected 1
CASES

echo 'Release candidate push tests passed.'
