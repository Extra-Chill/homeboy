#!/usr/bin/env bash
set -euo pipefail

SCRIPT="$(cd "$(dirname "$0")" && pwd)/extension-release-compatibility.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
mkdir -p bin extensions/fixture
printf '%s\n' '{"name":"Fixture","version":"1.0.0"}' > extensions/fixture/fixture.json
export PATH="$work/bin:$PATH" GITHUB_REPOSITORY=Extra-Chill/homeboy
export CALLS="$work/calls" FIXTURE_MANIFEST="$work/extensions/fixture/fixture.json"

cat > bin/gh <<'STUB'
#!/usr/bin/env bash
set -eu
printf '%s\n' "$*" >> "$CALLS"
case "$*" in
  'api repos/Extra-Chill/homeboy/releases/latest --jq .tag_name') echo v1.2.3 ;;
  'release download v1.2.3 --repo Extra-Chill/homeboy --pattern homeboy-x86_64-unknown-linux-gnu.tar.xz --dir '*)
    [[ "$CASE" != download_failed ]] || exit 1
    cp "$ARCHIVE" "$9/homeboy-x86_64-unknown-linux-gnu.tar.xz"
    ;;
  "run list --repo Extra-Chill/homeboy --workflow extensions-release.yml --branch trunk --status completed --limit 1 --json conclusion --jq .[0].conclusion // \"\"")
    [[ "$CASE" != lookup_failed ]] || exit 1
    printf '%s\n' "${CONCLUSION:-}"
    ;;
  'workflow run extensions-release.yml --repo Extra-Chill/homeboy --ref trunk')
    [[ "$CASE" != dispatch_failed ]]
    ;;
  *) exit 99 ;;
esac
STUB

mkdir payload
cat > payload/homeboy <<'STUB'
#!/usr/bin/env bash
set -eu
[[ "$*" == 'extension show fixture' ]]
[[ -d "$HOMEBOY_CONFIG_ROOT" && "$HOMEBOY_CONFIG_ROOT" != "$PWD" ]]
cmp "$FIXTURE_MANIFEST" "$HOMEBOY_CONFIG_ROOT/extensions/fixture/fixture.json"
case "$CASE" in
  readable) echo '{"success":true}' ;;
  refused)
    echo '{"success":false,"diagnostics":{"message":"Invalid manifest","details":{"category":"manifest_deserialize_incompatible","diagnostic":"unknown field"}}}'
    exit 2
    ;;
  requires_newer)
    echo '{"success":true,"data":{"extension":{"core_compatibility":{"status":"incompatible","requires_homeboy":">=2.0.0"}}}}'
    ;;
  unexpected) echo 'unexpected output'; exit 1 ;;
  *) exit 99 ;;
esac
STUB
chmod +x bin/gh payload/homeboy
export ARCHIVE="$work/homeboy.tar.xz"
tar -cJf "$ARCHIVE" payload

fail() { echo "FAIL: $*" >&2; exit 1; }

: > "$CALLS"
bash "$SCRIPT" check desktop
[[ ! -s "$CALLS" ]] || fail 'desktop must skip the published binary check'
CASE=readable bash "$SCRIPT" check extensions/fixture
for CASE in refused requires_newer download_failed unexpected; do
  if output=$(CASE="$CASE" bash "$SCRIPT" check extensions/fixture 2>&1); then
    fail "${CASE} unexpectedly passed"
  fi
  case "$CASE" in
    refused) expected='unknown field' ;;
    requires_newer) expected='requires Homeboy >=2.0.0' ;;
    download_failed) expected='Could not download published Homeboy' ;;
    unexpected) expected='could not complete the manifest check' ;;
  esac
  grep -Fq "$expected" <<< "$output" || fail "${CASE}: ${output}"
  grep -Fq 'v1.2.3' <<< "$output" || fail "${CASE} did not name the release"
  if [[ "$CASE" == refused || "$CASE" == requires_newer ]]; then
    grep -Fq 'retried after the next core release' <<< "$output" || fail "${CASE} did not explain the retry"
  fi
done

for conclusion in failure success cancelled ''; do
  : > "$CALLS"
  CASE=retry CONCLUSION="$conclusion" bash "$SCRIPT" retry trunk
  if grep -q '^workflow run ' "$CALLS"; then
    [[ "$conclusion" == failure ]] || fail "dispatched after ${conclusion}"
  else
    [[ "$conclusion" != failure ]] || fail 'did not dispatch after failure'
  fi
done
for CASE in lookup_failed dispatch_failed; do
  output=$(CASE="$CASE" CONCLUSION=failure bash "$SCRIPT" retry trunk 2>&1)
  grep -q '^::warning::' <<< "$output" || fail "${CASE} did not warn"
done

echo 'Extension release compatibility tests passed'
