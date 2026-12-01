#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT

store="${tmp}/home/.store/_content"
dists="${tmp}/home/.cache/pm"
paths="${store}"$'\n'"${dists}"

value() { sed -n "s/^$1=//p" "$2" | tail -1; }
fail() { echo "FAIL: $*" >&2; exit 1; }

digest() {
  local mode="$1" restored="$2" out="$3" ref="${4:-refs/heads/main}"
  CACHE_PATHS="${paths}" RESTORED_DIGEST="${restored}" GITHUB_OUTPUT="${out}" \
    GITHUB_REF="${ref}" DEFAULT_BRANCH=main \
    bash "${SCRIPT_DIR}/extension-cache-digest.sh" "${mode}" >/dev/null
}

# A cold runner: nothing restored, nothing to save if commands add nothing.
digest snapshot "" "${tmp}/cold"
[ -z "$(value digest "${tmp}/cold")" ] || fail 'empty stores must have an empty digest'
[ "$(value files "${tmp}/cold")" = "0" ] || fail 'empty stores must count zero files'
digest plan-save "" "${tmp}/cold-plan"
[ "$(value save "${tmp}/cold-plan")" = "false" ] || fail 'empty stores must not be saved'

# Installs filled the stores: save a new entry keyed by the content digest.
mkdir -p "${store}/sha512/aa" "${dists}/files/vendor"
printf 'tarball\n' > "${store}/sha512/aa/one"
printf 'dist\n' > "${dists}/files/vendor/pkg.zip"
digest plan-save "" "${tmp}/filled"
filled="$(value digest "${tmp}/filled")"
[[ "${filled}" =~ ^[0-9a-f]{64}$ ]] || fail "expected a sha256 digest, got '${filled}'"
[ "$(value files "${tmp}/filled")" = "2" ] || fail 'expected two cached files'
[ "$(value save "${tmp}/filled")" = "true" ] || fail 'filled stores must be saved'

# Pull requests and feature branches never save: their ref-scoped entries
# would only evict the default-branch caches every ref restores.
digest plan-save "" "${tmp}/pr" refs/pull/7/merge
[ "$(value save "${tmp}/pr")" = "false" ] || fail 'pull request refs must not save'
digest plan-save "" "${tmp}/feature" refs/heads/feature
[ "$(value save "${tmp}/feature")" = "false" ] || fail 'feature branches must not save'
CACHE_PATHS="${paths}" GITHUB_OUTPUT="${tmp}/no-default" GITHUB_REF=refs/heads/main DEFAULT_BRANCH= \
  bash "${SCRIPT_DIR}/extension-cache-digest.sh" plan-save >/dev/null
[ "$(value save "${tmp}/no-default")" = "false" ] || fail 'an unknown default branch must not save'

# Restored and unchanged: no duplicate save. Rewritten metadata (same paths,
# different bytes) is not new content in a content-addressed store.
digest snapshot "" "${tmp}/restored"
restored="$(value digest "${tmp}/restored")"
[ "${restored}" = "${filled}" ] || fail 'digest must be stable for identical stores'
printf 'tarball, index rewritten\n' > "${store}/sha512/aa/one"
digest plan-save "${restored}" "${tmp}/unchanged"
[ "$(value save "${tmp}/unchanged")" = "false" ] || fail 'unchanged paths must not be saved again'

# A new download adds a path: the cache rolls forward under a new key.
mkdir -p "${store}/sha512/bb"
printf 'another tarball\n' > "${store}/sha512/bb/two"
digest plan-save "${restored}" "${tmp}/grown"
grown="$(value digest "${tmp}/grown")"
[ "$(value save "${tmp}/grown")" = "true" ] || fail 'new downloads must be saved'
[ "${grown}" != "${restored}" ] || fail 'new downloads must change the cache key'

# The same file name in a different store is different content.
mv "${dists}/files/vendor/pkg.zip" "${store}/pkg.zip"
mkdir -p "${dists}/files/vendor" && printf 'x\n' > "${dists}/files/vendor/other.zip"
digest snapshot "" "${tmp}/moved"
[ "$(value digest "${tmp}/moved")" != "${grown}" ] || fail 'store membership must be part of the digest'

if CACHE_PATHS="${paths}" GITHUB_OUTPUT="${tmp}/bad" bash "${SCRIPT_DIR}/extension-cache-digest.sh" bogus 2>/dev/null; then
  fail 'unknown mode must be rejected'
fi

# Prune: after a save, delete the older entries under the prefix on this ref;
# keep the saved entry and anything newer (a concurrent matrix job's save).
fakebin="${tmp}/fakebin"
mkdir -p "${fakebin}"
cat > "${fakebin}/gh" <<'GH'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${GH_LOG}"
case "$*" in
  *"-X DELETE"*) [ "${GH_DELETE_FAIL:-}" != "1" ] ;;
  *"-X GET"*)
    [ "${GH_LIST_FAIL:-}" != "1" ] || exit 1
    printf '1\tLinux-deps-rolling-old\t2026-12-01T10:00:00Z\n'
    printf '2\tLinux-deps-rolling-mine\t2026-12-01T12:00:00Z\n'
    printf '3\tLinux-deps-rolling-newer\t2026-12-01T12:00:05Z\n'
    printf '4\tLinux-deps-rolling-older\t2026-12-01T11:00:00Z\n'
    printf '5\tLinux-deps-other\t2026-12-01T09:00:00Z\n'
    ;;
esac
GH
chmod +x "${fakebin}/gh"

prune() {
  PATH="${fakebin}:${PATH}" GH_LOG="${tmp}/gh-$1.log" GITHUB_REPOSITORY=acme/site GITHUB_REF=refs/heads/main \
    CACHE_PREFIX=Linux-deps-rolling- KEEP_KEY=Linux-deps-rolling-mine \
    bash "${SCRIPT_DIR}/extension-cache-digest.sh" prune >"${tmp}/prune-$1.out"
}
prune ok || fail 'prune must succeed'
log="${tmp}/gh-ok.log"
grep -q 'repos/acme/site/actions/caches .*-f key=Linux-deps-rolling- -f ref=refs/heads/main' "${log}" \
  || fail 'prune must list caches by prefix on the current ref'
grep -qx 'api -X DELETE repos/acme/site/actions/caches/1' "${log}" || fail 'oldest entry must be pruned'
grep -qx 'api -X DELETE repos/acme/site/actions/caches/4' "${log}" || fail 'older entry must be pruned'
! grep -q 'caches/2$' "${log}" || fail 'the entry just saved must be kept'
! grep -q 'caches/3$' "${log}" || fail 'a newer concurrent entry must be kept'
! grep -q 'caches/5$' "${log}" || fail 'entries outside the prefix must be kept'
grep -q 'deleted 2 superseded' "${tmp}/prune-ok.out" || fail 'prune must report deletions'

# Best-effort: a token without actions: write never fails the run.
GH_DELETE_FAIL=1 prune delete-fail || fail 'failed deletes must not fail the run'
grep -q 'could not delete 2 entries' "${tmp}/prune-delete-fail.out" || fail 'failed deletes must be logged'
GH_LIST_FAIL=1 prune list-fail || fail 'a failed listing must not fail the run'
grep -q 'could not list caches' "${tmp}/prune-list-fail.out" || fail 'a failed listing must be logged'
! grep -q 'DELETE' "${tmp}/gh-list-fail.log" || fail 'nothing is deleted when listing fails'

echo 'Extension cache digest tests passed'
