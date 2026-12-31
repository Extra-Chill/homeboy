#!/usr/bin/env bash
# Exercise the real selector, Action resolver, installer and checksum verifier.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export RUNNER_TEMP="$tmp/runner" GITHUB_OUTPUT="$tmp/output" FIXTURE="$tmp"
export HOMEBOY_CI_RESULTS_DIR="$tmp/results" HOMEBOY_ASSET_RETRY_ATTEMPTS=1
export PATH="$tmp/bin:$PATH"
unset GITHUB_ENV
mkdir -p "$tmp/bin" "$tmp/repo" "$tmp/archive"
cd "$tmp/repo"
ln -s "$root/action" action
mkdir -p extensions/rust
printf '{"extensions":{"rust":{}}}\n' > homeboy.json
printf '{}\n' > extensions/rust/rust.json
git init -q
git add homeboy.json extensions
git -c user.name=Fixture -c user.email=fixture@example.com commit -qm initial
git tag v1.2.3

cat > "$tmp/archive/homeboy" <<'STUB'
#!/bin/sh
echo published >> "$FIXTURE/executed"
echo 'homeboy 1.2.3+fixture'
STUB
tar -cJf "$tmp/archive.tar.xz" -C "$tmp/archive" homeboy
openssl dgst -sha256 -r "$tmp/archive.tar.xz" > "$tmp/good.sha256"
printf '%064d  archive.tar.xz\n' 0 > "$tmp/bad.sha256"

cat > "$tmp/bin/uname" <<'STUB'
#!/usr/bin/env bash
case "$1" in -s) echo Linux ;; -m) echo aarch64 ;; *) exit 99 ;; esac
STUB
cat > "$tmp/bin/gh" <<'STUB'
#!/usr/bin/env bash
echo "$2" >> "$FIXTURE/lookups"
[[ "$1 $2" == 'api repos/Extra-Chill/homeboy/releases/latest' && "$MODE" != no-release ]] || exit 1
printf 'v1.2.3\thomeboy-aarch64-unknown-linux-gnu.tar.xz\n'
STUB
cat > "$tmp/bin/curl" <<'STUB'
#!/usr/bin/env bash
echo "$2" >> "$FIXTURE/downloads"
[[ "$MODE" != download-failed && "$1 $3" == '-fsSL -o' ]] || exit 22
case "$2" in
  https://github.com/Extra-Chill/homeboy/releases/download/v1.2.3/homeboy-aarch64-unknown-linux-gnu.tar.xz)
    cp "$FIXTURE/archive.tar.xz" "$4" ;;
  https://github.com/Extra-Chill/homeboy/releases/download/v1.2.3/homeboy-aarch64-unknown-linux-gnu.tar.xz.sha256)
    cp "$FIXTURE/${MODE}.sha256" "$4" ;;
  *) exit 99 ;;
esac
STUB
cat > "$tmp/bin/cargo" <<'STUB'
#!/usr/bin/env bash
set -eu
[[ "$*" == 'build --locked --bin homeboy' ]]
echo source >> "$FIXTURE/builds"
[[ "$MODE" != build-failed ]]
mkdir -p "$CARGO_TARGET_DIR/debug"
printf '#!/bin/sh\necho "homeboy source"\n' > "$CARGO_TARGET_DIR/debug/homeboy"
chmod +x "$CARGO_TARGET_DIR/debug/homeboy"
STUB
chmod +x "$tmp/bin/"*

run_case() {
  export MODE="$1" FORCE_SOURCE="${2:-false}"
  : > "$tmp/lookups"; : > "$tmp/downloads"; : > "$tmp/executed"; : > "$tmp/builds"
  : > "$GITHUB_OUTPUT"
  bash "$root/.github/select-release-driver.sh" resolve > "$tmp/log" 2>&1
  HOMEBOY_VERSION=$(grep '^resolved-version=' "$GITHUB_OUTPUT" | cut -d= -f2 || true) \
    bash "$root/.github/select-release-driver.sh" select >> "$tmp/log" 2>&1
}

published="$RUNNER_TEMP/release-driver/homeboy"
source_binary="$RUNNER_TEMP/release-driver/target/debug/homeboy"
run_case good
[ "$(wc -l < "$tmp/lookups")" -eq 1 ]
[ "$(wc -l < "$tmp/downloads")" -eq 2 ]
grep -Fxq 'resolved-version=1.2.3' "$GITHUB_OUTPUT"
grep -Fxq "binary-path=$published" "$GITHUB_OUTPUT"
grep -Fxq published "$tmp/executed"
[ ! -s "$tmp/builds" ]

assert_source() {
  grep -Fxq "binary-path=$source_binary" "$GITHUB_OUTPUT"
  grep -Fxq source "$tmp/builds"
  grep -Fq 'Using a source Homeboy build' "$tmp/log"
  [ ! -s "$tmp/executed" ]
  [ ! -e "$published" ]
}

run_case no-release
assert_source
grep -Fq 'No usable published Homeboy version resolved' "$tmp/log"
[ ! -s "$tmp/downloads" ]

run_case download-failed
assert_source
[ -s "$tmp/downloads" ]

run_case bad
assert_source
grep -Fq 'Checksum verification failed' "$tmp/log"

run_case good true
assert_source
grep -Fq 'manual dispatch requested source' "$tmp/log"
[ ! -s "$tmp/lookups" ] && [ ! -s "$tmp/downloads" ]

# Either manifest can introduce a field the published CLI would ignore.
for config in homeboy.json extensions/rust/rust.json; do
  printf '\n' >> "$config"
  git -c user.name=Fixture -c user.email=fixture@example.com commit -qam 'config change'
  run_case good
  assert_source
  grep -Fq 'config differs from this checkout' "$tmp/log"
  [ ! -s "$tmp/downloads" ]
  git reset --hard -q v1.2.3
done

if run_case build-failed true; then
  echo 'Source failure must not fall back to a published or stale binary' >&2
  exit 1
fi
if grep -q '^binary-path=' "$GITHUB_OUTPUT"; then
  echo 'Failed source build unexpectedly selected a binary' >&2
  exit 1
fi
[ ! -s "$tmp/downloads" ]
printf 'PASS: published release driver, checksum, compatibility and source fallback\n'
