#!/usr/bin/env bash
# Acquire the CLI for read-only planning and the quality gates, not publication.
set -euo pipefail

setup=action/scripts/setup
bounded=action/scripts/core/run-setup-with-timeout.sh

# Keep provisioning diagnostics separate from the Action's gate evidence. A
# failed download followed by a successful source build is not a failed gate.
bounded_setup() {
  env -u GITHUB_ENV HOMEBOY_CI_RESULTS_DIR="$RUNNER_TEMP/release-driver-setup" bash "$bounded" "$@"
}

# The older parser can silently ignore new fields. Require identical config
# for this component and every extension it uses, including the root manifest.
config_matches_release() {
  local ids id
  local paths=(homeboy.json extensions/homeboy-extension-root.json)
  ids=$(jq -r '(.extensions // {}) | keys[]' homeboy.json) || return 1
  while IFS= read -r id; do
    [[ -z "$id" ]] && continue
    [[ "$id" =~ ^[a-z0-9-]+$ ]] || return 1
    paths+=(":(glob)extensions/${id}/**/*.json")
  done <<< "$ids"
  git diff --quiet "refs/tags/v${version}" HEAD -- "${paths[@]}"
}

case "$1" in
  resolve)
    if [[ "${FORCE_SOURCE:-}" == true ]]; then
      echo '::notice::Dispatch requested the source Homeboy build; skipping published version lookup.'
    elif ! HOMEBOY_VERSION=latest bounded_setup 'resolve Homeboy release version' -- bash "$setup/resolve-homeboy-version.sh"; then
      echo '::warning::No usable published Homeboy version resolved; driver jobs will build from source.'
    fi
    ;;
  select)
    version=${HOMEBOY_VERSION:-}
    binary="$RUNNER_TEMP/release-driver/homeboy"
    mkdir -p "$(dirname "$binary")"
    rm -f "$binary"
    if [[ "${FORCE_SOURCE:-}" == true ]]; then
      reason='manual dispatch requested source'
    elif [[ -z "$version" ]]; then
      reason='no published version was resolved'
    elif ! config_matches_release; then
      reason="v${version} config differs from this checkout or its tag is unavailable"
    elif ! HOMEBOY_ACTION_INSTALL_PATH="$binary" bounded_setup 'install Homeboy release' -- bash "$setup/install-homeboy-release.sh"; then
      reason="v${version} could not be downloaded, checksum-verified, or executed"
    else
      echo "::notice::Using published Homeboy v${version} as the release driver."
      printf 'binary-path=%s\n' "$binary" >> "$GITHUB_OUTPUT"
      exit 0
    fi

    echo "::notice::Using a source Homeboy build: ${reason}."
    # A source build must fail closed; the action's source input would fall
    # back in the opposite direction on a failed build.
    export CARGO_TARGET_DIR="$RUNNER_TEMP/release-driver/target"
    bounded_setup 'build Homeboy from source' -- cargo build --locked --bin homeboy
    test -x "$CARGO_TARGET_DIR/debug/homeboy"
    printf 'binary-path=%s\n' "$CARGO_TARGET_DIR/debug/homeboy" >> "$GITHUB_OUTPUT"
    ;;
  *) echo 'Usage: select-release-driver.sh resolve|select' >&2; exit 2 ;;
esac
