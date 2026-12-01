#!/bin/sh
# Scope-proportional Cook test gate for the homeboy component (#19700).
#
# `homeboy review test homeboy --changed-since <base>` selects the changed
# crate plus every workspace crate that depends on it (#18784). For almost any
# change that is close to the whole suite, which CI runs as four shards and a
# single 30-minute Cook gate cannot finish under Lab load. The Cook gate
# instead tests the crates the candidate changed; the pull request CI still
# runs the dependents.
#
# Usage: scripts/cook-changed-crate-tests.sh <base-ref>
#
# Changed paths map to their owning workspace package:
#   crates/<dir>/**, crates/contracts/<dir>/**  -> that crate's package
#   src/**, tests/**                             -> the root `homeboy` package
#   Cargo.toml, Cargo.lock, rust-toolchain.toml  -> every test target compiles
# Other paths (docs, extensions, desktop, action, scripts) select nothing.
#
# A failed diff (for example an unknown base) is infrastructure, never "no
# changes": it exits with git's status.
set -eu

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
    echo "usage: $0 <base-ref>" >&2
    exit 2
fi
base="$1"

root="$(git rev-parse --show-toplevel)"
cd "$root"

changed="$(git diff --name-only --no-renames "$base" --)"
untracked="$(git ls-files --others --exclude-standard)"

package_name() {
    awk '
        /^\[/ { in_package = ($0 == "[package]"); next }
        in_package && /^[[:space:]]*name[[:space:]]*=/ {
            sub(/^[^=]*=[[:space:]]*/, "")
            gsub(/["'\''[:space:]]/, "")
            print
            exit
        }
    ' "$1"
}

packages=""
workspace_manifest=0
add_package() {
    case " $packages " in
        *" $1 "*) ;;
        *) packages="${packages:+$packages }$1" ;;
    esac
}

for path in $(printf '%s\n%s\n' "$changed" "$untracked" | sort -u); do
    case "$path" in
        Cargo.toml | Cargo.lock | rust-toolchain.toml)
            workspace_manifest=1
            ;;
        src/* | tests/*)
            add_package "$(package_name Cargo.toml)"
            ;;
        crates/contracts/*/*)
            dir="$(printf '%s' "$path" | cut -d/ -f1-3)"
            [ -f "$dir/Cargo.toml" ] && add_package "$(package_name "$dir/Cargo.toml")"
            ;;
        crates/*/*)
            dir="$(printf '%s' "$path" | cut -d/ -f1-2)"
            [ -f "$dir/Cargo.toml" ] && add_package "$(package_name "$dir/Cargo.toml")"
            ;;
    esac
done

if [ "$workspace_manifest" -eq 1 ]; then
    echo "cook gate: workspace manifest changed since $base; compiling every test target" >&2
    cargo test --locked --workspace --tests --no-run
fi

if [ -z "$packages" ]; then
    echo "cook gate: no Rust crate changed since $base; no crate tests selected" >&2
    exit 0
fi

echo "cook gate: testing changed crates since $base: $packages" >&2
set --
for package in $packages; do
    set -- "$@" -p "$package"
done
exec cargo test --locked "$@" --tests
