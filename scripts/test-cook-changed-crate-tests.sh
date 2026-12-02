#!/bin/sh
# Regression tests for scripts/cook-changed-crate-tests.sh (#19700). A stub
# `cargo` records the invocation, so no crate is built.
set -eu

root="$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)"
gate="$root/scripts/cook-changed-crate-tests.sh"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-cook-crate-gate-test.XXXXXX")"
trap 'rm -rf "$scratch"' EXIT HUP INT TERM

mkdir -p "$scratch/bin"
cat > "$scratch/bin/cargo" <<'EOF'
#!/bin/sh
if [ "$*" = "nextest --version" ]; then
    [ -z "${NO_NEXTEST:-}" ] || exit 101
    exit 0
fi
echo "cargo $*" >> "$CARGO_LOG"
EOF
chmod +x "$scratch/bin/cargo"
export PATH="$scratch/bin:$PATH"
export CARGO_LOG="$scratch/cargo.log"

repo="$scratch/repo"
mkdir -p "$repo/src" "$repo/crates/homeboy-core/src" \
    "$repo/crates/contracts/homeboy-lab-contract/src" "$repo/docs"
printf '[workspace]\nmembers = []\n\n[package]\nname = "homeboy"\n' > "$repo/Cargo.toml"
printf '[package]\nname = "homeboy-core"\nversion = "0.1.0"\n' > "$repo/crates/homeboy-core/Cargo.toml"
printf "[package]\nname = 'homeboy-lab-contract'\n" > "$repo/crates/contracts/homeboy-lab-contract/Cargo.toml"
for file in src/lib.rs crates/homeboy-core/src/lib.rs \
    crates/contracts/homeboy-lab-contract/src/lib.rs docs/a.md; do
    echo "// base" > "$repo/$file"
done
git -C "$repo" init -q
git -C "$repo" -c user.email=t@t -c user.name=t add -A
git -C "$repo" -c user.email=t@t -c user.name=t commit -qm base
base="$(git -C "$repo" rev-parse HEAD)"

fail() {
    echo "FAIL: $*" >&2
    [ -f "$CARGO_LOG" ] && sed 's/^/  cargo.log: /' "$CARGO_LOG" >&2
    exit 1
}

run_gate() {
    rm -f "$CARGO_LOG"
    (cd "$repo/crates/homeboy-core" && "$gate" "$@")
}

# Docs-only change selects no crate and runs no cargo.
echo "// docs" >> "$repo/docs/a.md"
run_gate "$base" 2>/dev/null || fail "docs-only change failed"
[ ! -f "$CARGO_LOG" ] || fail "docs-only change ran cargo"

# A crate change (committed) plus a contract change (uncommitted) and a new
# untracked root test select exactly those owning packages.
echo "// edit" >> "$repo/crates/homeboy-core/src/lib.rs"
git -C "$repo" -c user.email=t@t -c user.name=t commit -qam core
echo "// edit" >> "$repo/crates/contracts/homeboy-lab-contract/src/lib.rs"
mkdir -p "$repo/tests"
echo "// new" > "$repo/tests/new_test.rs"
run_gate "$base" 2>/dev/null || fail "crate change failed"
[ "$(cat "$CARGO_LOG")" = "cargo nextest run --locked --no-fail-fast -p homeboy-lab-contract -p homeboy-core -p homeboy" ] ||
    fail "unexpected crate selection"

# Without cargo-nextest the gate fails as infrastructure rather than falling
# back to one shared `cargo test` process.
if (NO_NEXTEST=1 && export NO_NEXTEST && run_gate "$base") 2>/dev/null; then
    fail "missing cargo-nextest passed"
fi
[ ! -f "$CARGO_LOG" ] || fail "missing cargo-nextest ran tests"

# A workspace manifest change compiles every test target before crate tests.
echo "# edit" >> "$repo/Cargo.toml"
run_gate "$base" 2>/dev/null || fail "manifest change failed"
[ "$(head -n 1 "$CARGO_LOG")" = "cargo test --locked --workspace --tests --no-run" ] ||
    fail "manifest change did not compile the workspace"

# An unknown base is infrastructure failure, never "no changes".
if run_gate no-such-base 2>/dev/null; then
    fail "unknown base passed"
fi
[ ! -f "$CARGO_LOG" ] || fail "unknown base ran cargo"

echo "cook-changed-crate-tests: ok"
