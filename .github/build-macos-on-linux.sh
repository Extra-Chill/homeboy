#!/usr/bin/env bash
# Run from the source checkout (which can be a historical release tag).
set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "Usage: $0 OUT_DIR" >&2
  exit 2
fi

out_dir="$1"
support_dir="$(cd -- "$(dirname -- "$0")" && pwd)/macos-cross"
target=aarch64-apple-darwin
rust=1.95.0

tools="$(mktemp -d)"
trap 'rm -rf "$tools"' EXIT
python3 -m venv "$tools/venv"
"$tools/venv/bin/python" -m pip install --disable-pip-version-check --only-binary=:all: \
  cargo-zigbuild==0.25.1 ziglang==0.15.2
# The ziglang wheel ships Zig but need not expose a `zig` console script.
zig_dir="$("$tools/venv/bin/python" -c 'import pathlib, ziglang; print(pathlib.Path(ziglang.__file__).parent)')"
export PATH="$tools/venv/bin:$zig_dir:$PATH"
rustup toolchain install "$rust" --profile minimal --target "$target" --no-self-update
export RUSTUP_TOOLCHAIN="$rust"
export SDKROOT="$support_dir/sdk"
export MACOSX_DEPLOYMENT_TARGET=11.0

# Use Cargo's resolved target dir, including when a caller sets CARGO_TARGET_DIR.
target_dir="$(cargo metadata --no-deps --locked --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
cargo zigbuild --locked --profile dist --target "$target" -p homeboy --bin homeboy
python3 "$support_dir/package.py" "$target_dir/$target/dist/homeboy" "$out_dir" "$(cargo --version)"
