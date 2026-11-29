#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$SCRIPT_DIR/../../../crates/homeboy-core/src/extension/runtime/settings.sh"
source "$SCRIPT_DIR/../scripts/lib/validation-dependencies.sh"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
work=$(cd "$work" && pwd -P)
repo="$work/monorepo"
candidate="$work/candidate"
external="$work/external"

git init -q -b main "$repo"
mkdir -p "$repo/plugins/component" "$repo/plugins/sibling"
printf '<?php\n// Plugin Name: Component\n' > "$repo/plugins/component/component.php"
printf '<?php\n// Plugin Name: Sibling\n' > "$repo/plugins/sibling/sibling.php"
git -C "$repo" add plugins
git -C "$repo" -c user.name=Fixture -c user.email=fixture@example.com -c commit.gpgsign=false commit -qm base
git -C "$repo" worktree add -qb candidate "$candidate" main
git -C "$repo" worktree add -qb external "$external" main
git -C "$repo" -c user.name=Fixture -c user.email=fixture@example.com -c commit.gpgsign=false commit -qm advance --allow-empty
for checkout in "$candidate" "$external"; do
    git -C "$checkout" branch --set-upstream-to=main >/dev/null
    test "$(git -C "$checkout" rev-list --count 'HEAD..@{upstream}')" = 1
done

component="$candidate/plugins/component"
unset HOMEBOY_WORDPRESS_DEPENDENCY_PATHS HOMEBOY_LAB_OFFLOAD_JSON HOMEBOY_SUPPRESS_DEPENDENCY_RESOLUTION_LOG

resolve() {
    case "$1" in
        direct) homeboy_resolve_validation_dependency_paths "$component" ;;
        export) homeboy_export_validation_dependency_paths "$component"; printf '%s\n' "$HOMEBOY_WORDPRESS_DEPENDENCY_PATHS" ;;
    esac
}

for mode in direct export; do
    resolved=$(HOMEBOY_SETTINGS_JSON='{"validation_dependencies":["../sibling"]}' resolve "$mode" 2>"$work/diagnostics")
    test "$resolved" = "$candidate/plugins/sibling"
    grep -Fq '(same worktree as component)' "$work/diagnostics"
    if grep -Eq 'behind [0-9]|Warning: Resolved validation dependency' "$work/diagnostics"; then
        echo "FAIL: $mode reported upstream divergence for an in-worktree dependency" >&2
        exit 1
    fi

    settings=$(jq -nc --arg path "$external/plugins/sibling" '{validation_dependencies: [$path]}')
    resolved=$(HOMEBOY_SETTINGS_JSON="$settings" resolve "$mode" 2>"$work/diagnostics")
    test "$resolved" = "$external/plugins/sibling"
    grep -Fq "to local checkout '$resolved', but it is behind main by 1 commit(s)." "$work/diagnostics"
done

# Exercise Homeboy's real strict runner when the CLI is available. Keep the
# resolver assertions above runnable without a Homeboy installation.
if command -v homeboy >/dev/null 2>&1; then
    export HOME="$work/home" HOMEBOY_CONFIG_ROOT="$work/config"
    export HOMEBOY_DATA_DIR="$work/data" HOMEBOY_ARTIFACT_ROOT="$work/artifacts"
    fixture="$HOMEBOY_CONFIG_ROOT/extensions/fixture"
    mkdir -p "$HOME" "$fixture"
    printf '%s\n' '{"name":"fixture","version":"1.0.0","lint":{"extension_script":"lint.sh"},"settings":[{"id":"validation_dependencies","label":"Validation Dependencies","type":"array","default":[]}]}' > "$fixture/fixture.json"
    printf '%s\n' '#!/usr/bin/env bash' 'set -euo pipefail' \
        'test "${HOMEBOY_STRICT_VALIDATION_DEPENDENCIES:-}" = 1' \
        'source "$WORKTREE_SMOKE_SETTINGS_HELPER"' \
        'source "$WORKTREE_SMOKE_DEPENDENCY_HELPER"' \
        'homeboy_export_validation_dependency_paths "$HOMEBOY_COMPONENT_PATH"' > "$fixture/lint.sh"
    chmod +x "$fixture/lint.sh"
    export WORKTREE_SMOKE_SETTINGS_HELPER="$SCRIPT_DIR/../../../crates/homeboy-core/src/extension/runtime/settings.sh"
    export WORKTREE_SMOKE_DEPENDENCY_HELPER="$SCRIPT_DIR/../scripts/lib/validation-dependencies.sh"
    printf '%s\n' '{"id":"fixture-plugin","extensions":{"fixture":{}}}' > "$component/homeboy.json"
    printf '\n' >> "$component/component.php"

    strict_lint() (
        cd "$component"
        # --changed-since enables strict validation dependencies in the lint runner.
        homeboy review lint --placement local --changed-since HEAD --setting-json "validation_dependencies=$1"
    )

    if ! strict_lint '["../sibling"]' >"$work/strict.log" 2>&1; then
        echo "FAIL: strict lint rejected a same-worktree dependency" >&2
        cat "$work/strict.log" >&2
        exit 1
    fi
    grep -Fq '(same worktree as component)' "$work/strict.log"

    if strict_lint "$(jq -nc --arg path "$external/plugins/sibling" '[$path]')" >"$work/strict.log" 2>&1; then
        echo "FAIL: strict lint accepted a stale dependency from a separate worktree" >&2
        exit 1
    fi
    grep -Fq 'stale validation dependency blocks CI parity' "$work/strict.log"
    grep -Fq "to local checkout '$external/plugins/sibling', but it is behind main by 1 commit(s)." "$work/strict.log"
else
    echo 'Skipping strict lint assertions: homeboy CLI not found'
fi

echo 'Validation dependency worktree smoke passed'
