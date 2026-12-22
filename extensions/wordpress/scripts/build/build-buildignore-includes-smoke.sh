#!/usr/bin/env bash
# Ordered .buildignore rules, including '+ ' includes, select from the
# Git-derived package files and never add to them.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
ROOT_DIR="$(cd "${EXTENSION_DIR}/.." && pwd)"
# shellcheck source=../../../scripts/lib/runtime-helper-resolver.sh
source "${ROOT_DIR}/scripts/lib/runtime-helper-resolver.sh"
RESOLVE_CONTEXT_CORE_HELPER="$(homeboy_runtime_helper "$ROOT_DIR" HOMEBOY_RUNTIME_RESOLVE_CONTEXT resolve-context.sh)"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-wordpress-buildignore-includes.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

component_dir="${TMP_DIR}/includes-plugin"

# Build with the given settings and list the package files in $entries.
build_package() {
    (
        cd "$component_dir"
        HOMEBOY_EXTENSION_PATH="$EXTENSION_DIR" \
        HOMEBOY_COMPONENT_ID="includes-plugin" \
        HOMEBOY_RUNTIME_RESOLVE_CONTEXT="$RESOLVE_CONTEXT_CORE_HELPER" \
        HOMEBOY_SKIP_TESTS=1 \
        HOMEBOY_SETTINGS_JSON="$1" \
            bash "${EXTENSION_DIR}/scripts/build/build.sh"
    ) > "${TMP_DIR}/build.out" 2>&1 || {
        sed 's/^/  /' "${TMP_DIR}/build.out" >&2
        echo "Expected the build to succeed" >&2
        exit 1
    }
    entries="$(unzip -Z1 "${component_dir}/build/includes-plugin.zip")"
}

assert_ships() {
    local path
    for path in "$@"; do
        if ! grep -Fxq -- "includes-plugin/$path" <<<"$entries"; then
            printf 'Expected the package to contain %s\n%s\n' "$path" "$entries" >&2
            exit 1
        fi
    done
}

assert_omits() {
    local path
    for path in "$@"; do
        if grep -Fxq -- "includes-plugin/$path" <<<"$entries"; then
            printf 'Expected the package not to contain %s\n%s\n' "$path" "$entries" >&2
            exit 1
        fi
    done
}

mkdir -p "${component_dir}/docs/user" "${component_dir}/includes" "${component_dir}/dev" \
    "${component_dir}/moved" "${TMP_DIR}/outside"
git -C "$component_dir" init -q
cat > "${component_dir}/includes-plugin.php" <<'PHP'
<?php
/**
 * Plugin Name: Includes Plugin
 * Version: 1.0.0
 */
PHP
printf '%s\n' '<?php' > "${component_dir}/includes/bootstrap.php"
printf '%s\n' 'user doc' > "${component_dir}/docs/user/a.md"
printf '%s\n' 'internal doc' > "${component_dir}/docs/internal.md"
printf '%s\n' 'readme' > "${component_dir}/README.md"
printf '%s\n' 'dev doc' > "${component_dir}/dev/notes.md"
printf '%s\n' 'glob name' > "${component_dir}/includes/[ab]*.txt"
printf '%s\n' 'comment name' > "${component_dir}/#hash.txt"
printf '%s\n' 'deleted' > "${component_dir}/includes/deleted.txt"
printf '%s\n' 'moved' > "${component_dir}/moved/file.txt"
ln -s bootstrap.php "${component_dir}/includes/link.php"
cat > "${component_dir}/.buildignore" <<'RULES'
# Ship user docs only.
+ /docs
+ /docs/user
+ /docs/user/*.md
docs/
*.md
RULES
git -C "$component_dir" add -A

# Untracked files, one of which a '+ ' rule and one a tracked glob name matches.
printf '%s\n' 'untracked doc' > "${component_dir}/docs/user/b.md"
printf '%s\n' 'untracked' > "${component_dir}/includes/ax.txt"
# A tracked file that is gone, and one now reached through a symlinked parent.
rm "${component_dir}/includes/deleted.txt"
mv "${component_dir}/moved/file.txt" "${TMP_DIR}/outside/file.txt"
rmdir "${component_dir}/moved"
ln -s "${TMP_DIR}/outside" "${component_dir}/moved"

build_package '{}'
assert_ships includes-plugin.php includes/bootstrap.php docs/user/a.md \
    'includes/[ab]*.txt' '#hash.txt' includes/link.php
assert_omits docs/internal.md README.md docs/user/b.md includes/ax.txt \
    includes/deleted.txt moved moved/file.txt dev/

# package_excludes win over '+ ' rules, and a '!' line does not clear them.
printf '%s\n' '*.php' '!' '+ /docs/user/*.md' '/docs/*.md' > "${component_dir}/.buildignore"
build_package '{"package_excludes":["/docs/user/"]}'
assert_ships includes-plugin.php README.md
assert_omits docs/user/a.md docs/internal.md

# '+ */' admits directories, not every file.
printf '%s\n' '+ */' '+ *.php' '+ /docs/user/*.md' '*' > "${component_dir}/.buildignore"
build_package '{}'
assert_ships includes-plugin.php includes/bootstrap.php docs/user/a.md
assert_omits README.md docs/internal.md docs/user/b.md dev/

echo "WordPress .buildignore includes build smoke passed."
