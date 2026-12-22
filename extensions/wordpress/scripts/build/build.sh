#!/usr/bin/env bash

# Universal Build Script for WordPress Plugins and Themes
#
# Automatically detects project type from headers (Plugin Name or Theme Name)
# and creates standardized production builds with dependency management.
#
# Output Structure:
#   /build/[project-name].zip    - Production ZIP file
#
# Staging lives outside the component tree to avoid leaking into deploys and
# to keep builds from mutating component state.
#
# Features:
# - Auto-detects plugin/theme from file headers
# - Extracts version for validation and logging
# - Builds Gutenberg blocks (@wordpress/scripts support)
# - Installs production dependencies (composer --no-dev)
# - Stages tracked source and build outputs with .buildignore exclusions,
#   or exact files from a declared package profile
# - Validates build structure before packaging
# - Restores dev dependencies after build, unless the source is disposable
#   (HOMEBOY_BUILD_SOURCE_DISPOSABLE=1, e.g. an exact-ref deploy checkout)
#
# Usage: Run from plugin or theme directory: ./build.sh

set -e

# Staging is a per-run directory outside the component tree. Deployment rsyncs
# the component directory verbatim, so anything staged inside it would ship;
# a private temp directory keeps the component byte-identical across builds.
STAGING_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-wordpress-build.XXXXXX")"

remove_staging_tree() {
    [ -n "${STAGING_ROOT:-}" ] || return 0
    # The copy keeps source modes, so read-only directories need write
    # permission back before they can be emptied.
    chmod -R u+w "${STAGING_ROOT:?}" 2>/dev/null || true
    rm -rf "${STAGING_ROOT:?}" 2>/dev/null || true
}

# Whether vendor/ currently holds the production (--no-dev) install that the
# developer's checkout still needs swapped back to dev dependencies.
DEV_DEPS_PENDING_RESTORE=0

# Cleanup on exit. Set-aside frontend outputs go back into the checkout before
# staging is removed unconditionally; dev dependencies are restored only when a
# build failed after replacing them.
cleanup() {
    local exit_code=$?
    if [ "${FRONTEND_OUTPUTS_SET_ASIDE:-0}" = "1" ]; then
        restore_frontend_outputs || true
    fi
    remove_staging_tree
    if [ "$DEV_DEPS_PENDING_RESTORE" = "1" ]; then
        restore_dev_deps || true
    fi
    exit $exit_code
}
trap cleanup EXIT

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
BLUE='\033[0;34m'
YELLOW='\033[1;33m'
NC='\033[0m'

# Resolve execution context.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED_LIB_DIR="${HOMEBOY_SHARED_LIB_DIR:-}"
if [ -z "$SHARED_LIB_DIR" ] && [ -n "${HOMEBOY_EXTENSION_PATH:-}" ] && [ -d "${HOMEBOY_EXTENSION_PATH}/../scripts/lib" ]; then
    SHARED_LIB_DIR="$(cd "${HOMEBOY_EXTENSION_PATH}/../scripts/lib" && pwd)"
fi
SHARED_LIB_DIR="${SHARED_LIB_DIR:-$(cd "${SCRIPT_DIR}/../../../scripts/lib" && pwd)}"
# shellcheck source=/dev/null
source "${SHARED_LIB_DIR}/runner-harness.sh"
homeboy_runner_harness_init --component-alias PLUGIN_PATH

# Generic local-workspace-dependency override helper. The mechanism (build a
# local sibling package, pack it, install the built tarball so peer deps dedupe)
# is generic Node.js behavior shared with the nodejs extension. It lives in the
# collection's scripts/lib, which ships with every extension; nodejs/ may not be
# installed. Resolve via an explicit runtime override first.
LOCAL_WORKSPACE_DEPS_HELPER="${HOMEBOY_RUNTIME_LOCAL_WORKSPACE_DEPS:-${SHARED_LIB_DIR}/local-workspace-deps.sh}"

# Resolves `wp-scripts` to the extension's own pinned @wordpress/scripts
# whenever a component invokes it without vendoring a local copy (#2870).
WP_SCRIPTS_TOOLCHAIN_HELPER="${HOMEBOY_RUNTIME_WP_SCRIPTS_TOOLCHAIN:-${SCRIPT_DIR}/../lib/wp-scripts-toolchain.sh}"
# shellcheck source=../lib/wp-scripts-toolchain.sh
source "$WP_SCRIPTS_TOOLCHAIN_HELPER"
# shellcheck source=../lib/package-entrypoint.sh
source "${SCRIPT_DIR}/../lib/package-entrypoint.sh"

# Output functions
print_status() {
    echo -e "${BLUE}[BUILD]${NC} $1"
}

print_success() {
    echo -e "${GREEN}[SUCCESS]${NC} $1"
}

print_error() {
    echo -e "${RED}[ERROR]${NC} $1"
}

print_warning() {
    echo -e "${YELLOW}[WARNING]${NC} $1"
}

# PHP interpreter Homeboy's own build tooling uses for the JSON/glob helper
# scripts below (create_rsync_excludes, resolve_package_artifacts,
# wordpress_setting, stage_package_profile). Populated once by
# resolve_tooling_php_bin() and reused everywhere so it is resolved at most
# once per build.
WORDPRESS_TOOLING_PHP_BIN=""

# Resolve the PHP interpreter for Homeboy's own build-tooling scripts.
#
# A component's declared `Requires PHP` header describes where the PLUGIN or
# THEME must run, not where Homeboy's own packaging logic runs. The JSON/glob
# helpers below use PHP 8.0+ syntax (str_starts_with, str_contains) no matter
# what floor a component declares, so they cannot be pinned to that floor.
# When this environment's ambient `php` has been resolved down to match a
# component's lower declared floor, fall through to a versioned php8.x binary
# still installed alongside it. Fails fast with an actionable message instead
# of the bare "Standard input code" fatal this produced before. Issue #2858.
#
# Deliberately does NOT apply to `php -l` in validate_php_syntax(): that check
# lints the COMPONENT's own staged files and must keep running under the
# ambient interpreter so a syntax check reflects the floor the component
# actually declared, not a newer floor Homeboy's tooling happens to prefer.
resolve_tooling_php_bin() {
    [ -n "$WORDPRESS_TOOLING_PHP_BIN" ] && return 0

    local candidate major
    for candidate in php php8.4 php8.3 php8.2 php8.1 php8.0; do
        command -v "$candidate" >/dev/null 2>&1 || continue
        major="$("$candidate" -r 'echo PHP_MAJOR_VERSION;' 2>/dev/null || true)"
        case "$major" in
            ''|*[!0-9]*) continue ;;
        esac
        if [ "$major" -ge 8 ]; then
            WORDPRESS_TOOLING_PHP_BIN="$candidate"
            return 0
        fi
    done

    print_error "WordPress packaging build tooling requires PHP 8.0 or newer."
    print_error "No PHP 8.0+ interpreter was found on PATH"
    print_error "(checked: php, php8.4, php8.3, php8.2, php8.1, php8.0)."
    print_error "This is Homeboy's own build tooling floor, independent of"
    print_error "this component's declared 'Requires PHP' header."
    print_error "Install a PHP 8.0+ interpreter alongside the component's"
    print_error "declared floor to build this component."
    exit 1
}

npm_install_uses_legacy_peer_deps() {
    case "${HOMEBOY_NPM_LEGACY_PEER_DEPS:-auto}" in
        1|true|TRUE|yes|YES)
            return 0
            ;;
        0|false|FALSE|no|NO)
            return 1
            ;;
    esac

    [ -f "package.json" ] || return 1
    command -v node >/dev/null 2>&1 || return 1

    node <<'NODE'
const fs = require('fs');

let pkg;
try {
  pkg = JSON.parse(fs.readFileSync('package.json', 'utf8'));
} catch {
  process.exit(1);
}

const deps = {
  ...(pkg.dependencies || {}),
  ...(pkg.devDependencies || {}),
  ...(pkg.peerDependencies || {}),
};

function major(name) {
  const value = deps[name];
  if (!value) return null;
  const match = String(value).match(/\d+/);
  return match ? Number(match[0]) : null;
}

const needsLegacyPeerDeps =
  major('react') >= 19 ||
  major('@wordpress/scripts') >= 32 ||
  major('@wordpress/components') >= 34;

process.exit(needsLegacyPeerDeps ? 0 : 1);
NODE
}

npm_install_flags() {
    local flags=("--no-audit" "--no-fund")
    if npm_install_uses_legacy_peer_deps; then
        flags+=("--legacy-peer-deps")
    fi
    printf '%s\n' "${flags[@]}"
}

# Decide whether package-lock.json is an authoritative, committed artifact.
#
# `npm ci` strictly enforces that package.json and package-lock.json are in
# sync and aborts otherwise. That guarantee is only meaningful when the
# lockfile is committed to git — then it is the reproducible source of truth.
#
# When the lockfile is gitignored (or otherwise untracked), it is just a local
# build artifact that nothing keeps in sync with package.json. A stale leftover
# lockfile from a prior install then makes `npm ci` fail for a desync that no
# committed change could ever fix (e.g. a dependency was bumped in package.json
# but the ignored lockfile was never regenerated). In that case `npm install`
# is correct: it refreshes the local lockfile to match package.json.
#
# Returns 0 (true) when package-lock.json is tracked by git → use `npm ci`.
# Returns 1 (false) when missing, untracked, or gitignored → use `npm install`.
npm_lockfile_is_committed() {
    [ -f "package-lock.json" ] || return 1
    command -v git >/dev/null 2>&1 || return 1
    git rev-parse --is-inside-work-tree >/dev/null 2>&1 || return 1
    # A tracked file is listed by ls-files; gitignored/untracked files are not.
    [ -n "$(git ls-files --error-unmatch package-lock.json 2>/dev/null)" ]
}

run_npm_install() {
    local command_name="$1"
    shift

    local flags=()
    while IFS= read -r flag; do
        flags+=("$flag")
    done < <(npm_install_flags)

    npm "$command_name" "$@" "${flags[@]}"
}

is_core_dev_project() {
    [ "${HOMEBOY_COMPONENT_SHAPE:-}" = "core-dev" ] && return 0
    [ -f "wp-config-sample.php" ] && [ -f "src/wp-includes/version.php" ] && [ -d "tests/phpunit" ]
}

build_core_dev_project() {
    print_status "WordPress core-dev build"

    if [ "${HOMEBOY_CORE_DEV_DRY_RUN:-}" = "1" ]; then
        print_status "core-dev build runner selected: $(pwd)"
        return 0
    fi

    if [ ! -d node_modules ]; then
        command -v npm >/dev/null 2>&1 || { print_error "npm is required to build wordpress-develop"; exit 1; }
        print_status "Installing npm dependencies..."
        run_npm_install install
    fi

    print_status "Running WordPress core build..."
    npm run build
    print_success "WordPress core build completed"
}

# Check for required tools
check_dependencies() {
    print_status "Checking build dependencies..."

    local missing_tools=()

    if ! command -v rsync &> /dev/null; then
        missing_tools+=("rsync")
    fi

    if ! command -v zip &> /dev/null; then
        missing_tools+=("zip")
    fi

    if ! command -v git &> /dev/null; then
        missing_tools+=("git")
    fi

    if [ ${#missing_tools[@]} -ne 0 ]; then
        print_error "Missing required tools: ${missing_tools[*]}"
        print_error "Please install the missing tools and try again."
        exit 1
    fi

    # Fail fast, with an actionable message, if nothing 8.0+ can be found —
    # rather than fataling deep inside a JSON/glob heredoc later. Issue #2858.
    resolve_tooling_php_bin

    print_success "All build dependencies found"
}

# Detect project type and main file
detect_project() {
    print_status "Detecting project type..."

    if ! PROJECT_MAIN_FILE="$(wordpress_package_entrypoint "${HOMEBOY_COMPONENT_ID:-}")"; then
        print_error "Could not select a WordPress plugin or theme entrypoint"
        exit 1
    fi

    if [ "$PROJECT_MAIN_FILE" = "style.css" ]; then
        PROJECT_TYPE="theme"
        print_success "Detected WordPress theme"
    else
        PROJECT_TYPE="plugin"
        print_success "Detected WordPress plugin: $PROJECT_MAIN_FILE"
    fi
}

# Extract project metadata
extract_metadata() {
    print_status "Extracting project metadata..."

    if [ "$PROJECT_TYPE" = "plugin" ]; then
        # Extract plugin name from filename (remove .php extension)
        PROJECT_NAME="${PROJECT_MAIN_FILE%.php}"
    else
        # Extract theme name from directory name
        PROJECT_NAME=$(basename "$PWD")
    fi
    PROJECT_VERSION="$(wordpress_package_source_header "$PROJECT_MAIN_FILE" Version)"

    # When invoked by homeboy, use the component ID for artifact naming so the
    # zip matches the deploy system's artifact_pattern (build/{component_id}.zip).
    # Falls back to the auto-detected PROJECT_NAME for standalone usage.
    if [ -n "${HOMEBOY_COMPONENT_ID:-}" ]; then
        PROJECT_NAME="$HOMEBOY_COMPONENT_ID"
    fi

    if [ -z "$PROJECT_NAME" ]; then
        print_error "Could not extract project name"
        exit 1
    fi

    if [ -z "$PROJECT_VERSION" ]; then
        print_error "Could not extract version from $PROJECT_MAIN_FILE"
        exit 1
    fi

    print_success "Project: $PROJECT_NAME v$PROJECT_VERSION"
}

# Clean previous builds
#
# Cleans the staging directory and any previous ZIP artifact.
# Does NOT clean build/ — that's where @wordpress/scripts outputs compiled
# JS/CSS, and npm run build needs it to survive between steps.
#
# Handles stale build directories that may be owned by a different user
# (e.g., from a previous deployment or migration). Tries progressively
# stronger cleanup strategies before failing with an actionable message.
clean_previous_builds() {
    print_status "Cleaning previous build artifacts..."

    # Remove previous ZIP artifact (lives in build/ alongside npm output)
    if [ -n "$PROJECT_NAME" ] && [ -f "build/$PROJECT_NAME.zip" ]; then
        rm -f "build/$PROJECT_NAME.zip"
    fi

    # Also clean old dist directories if they exist
    if [ -d "dist" ]; then
        print_warning "Removing legacy dist directory"
        remove_stale_dir "dist"
    fi

    print_success "Previous builds cleaned"
}

# Remove a directory that may be owned by a different user.
# Strategy: rm -rf → chmod + rm -rf → actionable error.
remove_stale_dir() {
    local dir="$1"
    [ -d "$dir" ] || return 0

    # Fast path: normal removal
    if rm -rf "$dir" 2>/dev/null; then
        return 0
    fi

    # Stale ownership detected. Try fixing permissions first.
    print_warning "Cannot remove $dir/ (permission denied). Attempting permission fix..."
    chmod -R u+rwX "$dir" 2>/dev/null || true
    if rm -rf "$dir" 2>/dev/null; then
        print_success "Removed $dir/ after permission fix"
        return 0
    fi

    # Last resort: if running as root or sudo is available, use it
    if [ "$(id -u)" = "0" ]; then
        # Already root but rm failed — shouldn't happen, but try force
        rm -rf "$dir"
        return $?
    fi

    print_error "Cannot remove stale $dir/ directory (owned by a different user)."
    print_error "Fix manually: sudo rm -rf $(pwd)/$dir"
    exit 1
}

# Install production dependencies
#
# Always installs from a clean slate. A dev checkout (or a copy of one carried
# into a temp build dir) can hold a vendor/ tree whose packages were installed
# from source/git — this happens for `minimum-stability: dev` components, where
# composer installs some dependencies (e.g. symfony/deprecation-contracts) from
# git rather than dist. When that tree is carried into the build with its
# per-package .git directories stripped (the build copy intentionally drops
# .git), composer's GitDownloader aborts trying to reconcile the now-.git-less
# source package:
#
#   In GitDownloader.php line 155:
#     The .git directory is missing from .../vendor/symfony/deprecation-contracts
#
# and no artifact is produced → the release fails. --prefer-dist alone does not
# fix this: the problem is the pre-existing source vendor/, not the install
# flags. Removing vendor/ before installing forces a fresh, dist-based install
# that is independent of the dev checkout's install state. Components without
# composer deps are unaffected (the whole block is skipped when no composer.json
# exists, and a missing vendor/ is a harmless no-op to remove).
install_production_deps() {
    print_status "Installing production dependencies..."

    if [ -f "composer.json" ] && package_source_path composer.json; then
        # Drop any carried-in vendor/ so the install can never trip over a
        # source/git package whose .git was stripped during the build copy.
        rm -rf vendor
        source_is_disposable || DEV_DEPS_PENDING_RESTORE=1
        # Without a root version, composer guesses one from git and records the
        # commit SHA in vendor/composer/installed.php, so every commit changes
        # the package even when nothing it ships did. The release version keeps
        # the package a function of its content.
        COMPOSER_ROOT_VERSION="${COMPOSER_ROOT_VERSION:-$PROJECT_VERSION}" \
            composer install --no-dev --optimize-autoloader --prefer-dist --no-interaction --quiet 2>&1
        PRODUCTION_DEPS_INSTALLED=1
        print_success "Production dependencies installed"
    else
        print_warning "No composer.json found, skipping Composer dependencies"
    fi
}

# A disposable source (Homeboy's exact-ref deploy checkout) is discarded after
# the build, so its dev dependencies never need restoring.
source_is_disposable() {
    case "${HOMEBOY_BUILD_SOURCE_DISPOSABLE:-}" in
        1|true|TRUE|yes|YES) return 0 ;;
    esac
    return 1
}

# Restore development dependencies in a persistent checkout, at most once.
restore_dev_deps() {
    [ "$DEV_DEPS_PENDING_RESTORE" = "1" ] || return 0
    DEV_DEPS_PENDING_RESTORE=0
    print_status "Restoring development dependencies..."
    composer install --no-interaction --quiet 2>&1
    print_success "Development dependencies restored"
}

# Install npm dependencies if missing/stale for detected build tool.
install_frontend_dependencies() {
    local build_tool="$1"
    local scope_label="$2"
    local expected_bin=""
    local need_install=0

    case "$build_tool" in
        wordpress-scripts)
            # Only require a LOCAL wp-scripts binary when the component
            # actually vendors @wordpress/scripts. A component that invokes
            # `wp-scripts` from an npm script without declaring the
            # dependency is relying on the wordpress extension's own pinned
            # copy (applied later via
            # homeboy_wordpress_apply_extension_wp_scripts_toolchain) and
            # must not be forced into an install loop chasing a binary that
            # was never going to land in its own node_modules (#2870).
            if homeboy_wordpress_package_declares_wp_scripts "package.json"; then
                expected_bin="wp-scripts"
            fi
            ;;
        vite)
            expected_bin="vite"
            ;;
    esac

    if [ ! -d "node_modules" ]; then
        print_status "${scope_label}Installing npm dependencies..."
        need_install=1
    elif [ -f "package-lock.json" ] && [ ! -f "node_modules/.package-lock.json" ]; then
        print_warning "${scope_label}node_modules exists but npm install state cannot be verified. Reinstalling dependencies..."
        need_install=1
    elif [ -f "package-lock.json" ] && [ "package-lock.json" -nt "node_modules/.package-lock.json" ]; then
        print_warning "${scope_label}package-lock.json is newer than node_modules. Reinstalling dependencies..."
        need_install=1
    elif [ -f "package-lock.json" ] && ! npm ls --depth=0 $(npm_install_flags) >/dev/null 2>&1; then
        print_warning "${scope_label}node_modules contains missing or invalid packages. Reinstalling dependencies..."
        need_install=1
    elif [ -n "$expected_bin" ] && [ ! -x "node_modules/.bin/$expected_bin" ]; then
        print_warning "${scope_label}node_modules exists but '$expected_bin' is missing. Reinstalling dependencies..."
        need_install=1
    fi

    if [ "$need_install" -eq 1 ]; then
        # A declared local workspace override must be installed before the
        # consumer's lifecycle scripts run: `npm ci` would otherwise run the
        # consumer's `prepare` (often a build) against unbuilt `file:` links
        # (homeboy#18302). Defer them until after the override is applied.
        local install_args=()
        if [ -z "$scope_label" ] && local_workspace_overrides_declared; then
            install_args+=("--ignore-scripts")
            LOCAL_WORKSPACE_LIFECYCLE_DEFERRED=1
        fi
        # Only use `npm ci` when the lockfile is a committed, authoritative
        # artifact. A gitignored/untracked lockfile is a local leftover that
        # nothing keeps in sync with package.json — `npm ci` would fail on a
        # desync no committed change could fix. Fall back to `npm install`,
        # which refreshes the local lockfile to match package.json.
        if npm_lockfile_is_committed; then
            run_npm_install ci ${install_args[@]+"${install_args[@]}"} 2>&1
        else
            if [ -f "package-lock.json" ]; then
                print_warning "${scope_label}package-lock.json is not committed (gitignored or untracked); using 'npm install' to refresh it instead of 'npm ci'."
            fi
            run_npm_install install ${install_args[@]+"${install_args[@]}"} 2>&1
        fi
        print_success "${scope_label}npm dependencies ready"
    fi
}

# Apply declared local-workspace-dependency overrides for the current directory.
#
# No-op unless `local_workspace_dependencies` is declared in HOMEBOY_SETTINGS_JSON.
# When declared, the generic nodejs helper builds each local dependency from
# source, packs it, and installs the built tarball into this consumer so peer
# deps (React) dedupe to the consumer's single copy — the fix for the
# "Invalid hook call" blank-app failure caused by `file:` symlink dupes.
# Settings include schema defaults; an empty default needs no sibling helper.
# Nonempty or malformed declarations still go through helper validation.
local_workspace_overrides_declared() {
    case "${HOMEBOY_SETTINGS_JSON:-}" in
        ""|"{}") return 1 ;;
    esac
    if node -e '
        try {
            const entries = JSON.parse(process.argv[1]).local_workspace_dependencies;
            process.exit(entries === undefined || (Array.isArray(entries) && entries.length === 0) ? 0 : 1);
        } catch { process.exit(1); }
    ' "$HOMEBOY_SETTINGS_JSON"; then
        return 1
    fi
    return 0
}

apply_local_workspace_overrides() {
    local_workspace_overrides_declared || return 0

    if [ ! -f "$LOCAL_WORKSPACE_DEPS_HELPER" ]; then
        print_error "local_workspace_dependencies declared but helper not found: $LOCAL_WORKSPACE_DEPS_HELPER"
        return 1
    fi

    # Match the consumer install's peer-dep handling for the tarball install.
    local npm_flags=()
    while IFS= read -r flag; do
        npm_flags+=("$flag")
    done < <(npm_install_flags)

    print_status "Applying local workspace dependency overrides..."
    # shellcheck source=/dev/null
    HOMEBOY_LOCAL_WORKSPACE_DEP_NPM_FLAGS="${npm_flags[*]}" \
        bash -c 'source "$1"; homeboy_apply_local_workspace_dependencies "$2"' \
        _ "$LOCAL_WORKSPACE_DEPS_HELPER" "$(pwd)"
}

# Whether untracked build/ and dist/ outputs are set aside in staging and must
# be put back into the checkout.
FRONTEND_OUTPUTS_SET_ASIDE=0

# Start the frontend lifecycle (dependency install, its `prepare`, and every
# build) for a Git checkout. Untracked files under build/ or dist/ directories
# are moved to staging first, so the lifecycle writes each output afresh:
# bundlers skip rewriting unchanged files (webpack's compareBeforeEmit), and an
# output left untouched would look like a stale local file. The marker is taken
# before dependency install so outputs that `prepare` writes count too.
begin_frontend_lifecycle() {
    [ "$PACKAGE_FROM_GIT" = "1" ] || return 0
    FRONTEND_COMPONENT_ROOT="$(pwd)"
    local aside="${STAGING_ROOT}/frontend-outputs-aside" path
    mkdir -p "$aside" || exit 1
    while IFS= read -r -d '' path; do
        case "/${path%/}/" in
            */node_modules/* | */vendor/* | */.git/*) continue ;;
            */build/* | */dist/*) ;;
            *) continue ;;
        esac
        path="${path%/}"
        mkdir -p "${aside}/$(dirname "$path")" || exit 1
        FRONTEND_OUTPUTS_SET_ASIDE=1
        mv "$path" "${aside}/${path}" || exit 1
    done < <(git ls-files -z --others --directory --no-empty-directory -- .)
    touch "${STAGING_ROOT}/frontend-start" || exit 1
}

# Put back set-aside files the lifecycle did not write again. They are not
# build outputs of this run, so they stay out of the package.
restore_frontend_outputs() {
    [ "${FRONTEND_OUTPUTS_SET_ASIDE:-0}" = "1" ] || return 0
    FRONTEND_OUTPUTS_SET_ASIDE=0
    rsync -a --ignore-existing "${STAGING_ROOT}/frontend-outputs-aside/" "${FRONTEND_COMPONENT_ROOT}/"
}

# Run a frontend build and record every file the frontend lifecycle created or
# updated so far, wherever it landed in the package (per-block outputs such as
# inc/Blocks/Foo/build/ included). Dependency and VCS trees are pruned; build
# exclusions apply later at staging. Use change time so that copies preserving
# mtime are still seen. The manifest is relative to the component even for
# nested package builds.
run_frontend_build() {
    local prefix="$1"
    shift
    local marker="${STAGING_ROOT}/frontend-start"
    npm run build "$@" 2>&1 || return 1

    if [ "$PACKAGE_FROM_GIT" = "1" ]; then
        local path
        find . \( -type d \( -name node_modules -o -name vendor -o -name .git \) \) -prune \
            -o -newercm "$marker" \( -type f -o -type l \) -print0 > "${STAGING_ROOT}/frontend-paths" || exit 1
        while IFS= read -r -d '' path; do
            printf '%s\0' "${prefix}${path#./}"
        done < "${STAGING_ROOT}/frontend-paths" >> "$PACKAGE_FILES" || exit 1
    fi
    return 0
}

# Build frontend assets (Gutenberg blocks via @wordpress/scripts, Vite, or generic npm build)
#
# Frontend builds are non-fatal for PHP-primary plugins. If node/npm is
# unavailable or the build fails, the script warns but continues — the PHP
# plugin still works without built JS assets. Set HOMEBOY_REQUIRE_FRONTEND=1
# to make frontend builds fatal (for JS-heavy projects where the build IS
# the deliverable).
build_frontend_assets() {
    print_status "Checking for frontend build requirements..."

    REQUIRE_FRONTEND="${HOMEBOY_REQUIRE_FRONTEND:-0}"

    # Check if package.json exists
    if [ ! -f "package.json" ] || ! package_source_path package.json; then
        print_status "No source package.json found, skipping frontend build"
        return 0
    fi

    # Check if node/npm are available
    if ! command -v node &> /dev/null || ! command -v npm &> /dev/null; then
        if [ "$REQUIRE_FRONTEND" = "1" ]; then
            print_error "node/npm not available but HOMEBOY_REQUIRE_FRONTEND=1"
            exit 1
        fi
        print_warning "node/npm not available, skipping frontend build (PHP-only artifact)"
        return 0
    fi

    # Determine build tool
    local build_tool=""
    if grep -q "@wordpress/scripts" "package.json" || homeboy_wordpress_package_scripts_invoke_wp_scripts "package.json"; then
        build_tool="wordpress-scripts"
        if homeboy_wordpress_package_declares_wp_scripts "package.json"; then
            print_status "Detected @wordpress/scripts build tool"
        else
            print_status "Detected wp-scripts build tool with no local @wordpress/scripts dependency; will use the wordpress extension's pinned copy"
        fi
    elif grep -q '"vite"' "package.json"; then
        build_tool="vite"
        print_status "Detected Vite build tool"
    elif node -e "const p=require('./package.json'); process.exit(p.scripts && p.scripts.build ? 0 : 1)" 2>/dev/null; then
        build_tool="npm"
        print_status "Detected npm build script"
    else
        print_status "No build script found, skipping frontend build"
        return 0
    fi

    # Ensure dependencies exist and expected local build binary is present.
    install_frontend_dependencies "$build_tool" ""

    # Apply any declared local-workspace-dependency overrides after the
    # consumer's own deps are installed (so peer deps exist to dedupe against)
    # and before the consumer build runs (so the built artifact is resolvable).
    #
    # A declared override is explicit intent that the dependency matters, so a
    # failure here is fatal rather than silently shipping a bundle missing the
    # dependency — even for otherwise PHP-primary plugins.
    if ! apply_local_workspace_overrides; then
        print_error "Local workspace dependency override failed"
        exit 1
    fi
    # Run the lifecycle scripts the install deferred, now that the override
    # is resolvable: dependency + root install scripts, then root `prepare`.
    if [ "${LOCAL_WORKSPACE_LIFECYCLE_DEFERRED:-0}" = "1" ]; then
        LOCAL_WORKSPACE_LIFECYCLE_DEFERRED=0
        print_status "Running deferred npm lifecycle scripts..."
        if ! npm rebuild 2>&1 || ! npm run prepare --if-present 2>&1; then
            print_error "Deferred npm lifecycle scripts failed after local workspace overrides"
            exit 1
        fi
    fi

    # Hand `wp-scripts` off to the extension's pinned copy when this
    # component has none of its own. No-op when a local
    # node_modules/.bin/wp-scripts already exists (#2870).
    if [ "$build_tool" = "wordpress-scripts" ]; then
        homeboy_wordpress_apply_extension_wp_scripts_toolchain "$(pwd)" "$EXTENSION_PATH"
    fi

    # Run the build command
    print_status "Building frontend assets..."
    if run_frontend_build '' --quiet; then
        print_success "Frontend assets built successfully ($build_tool)"
    else
        if [ "$REQUIRE_FRONTEND" = "1" ]; then
            print_error "Frontend build failed (fatal: HOMEBOY_REQUIRE_FRONTEND=1)"
            exit 1
        fi
        print_warning "Frontend build failed — continuing with PHP-only artifact"
        print_warning "The plugin will work without JS assets. Fix the frontend build to include them."
        FRONTEND_BUILD_FAILED=1
    fi
}

# Build nested frontend assets for projects with multiple package.json files.
build_nested_packages() {
    print_status "Checking for nested package.json files..."

    local nested_packages=()

    # Find source-owned package.json files. Composer/vendor trees can contain
    # dependency fixtures with package.json files; those are not component
    # frontend packages and must not be built as part of the plugin artifact.
    # Dependency, VCS, and build-output trees are pruned, never walked.
    local pkg_json
    while IFS= read -r -d '' pkg_json; do
        [ "$pkg_json" = "./package.json" ] && continue
        pkg_json="${pkg_json#./}"
        package_source_path "$pkg_json" || continue
        nested_packages+=("${pkg_json%/package.json}")
    done < <(find . \( -type d \( -name node_modules -o -name vendor \
            -o -name vendor_prefixed -o -name vendor-prefixed \
            -o -name vendor_scoped -o -name vendor-scoped \
            -o -name .git -o -path ./build \) \) -prune \
        -o -type f -name package.json -print0 | LC_ALL=C sort -z)

    if [ ${#nested_packages[@]} -eq 0 ]; then
        print_status "No nested package.json files found"
        return 0
    fi

    print_status "Found ${#nested_packages[@]} nested package(s) to build"

    for pkg_dir in "${nested_packages[@]}"; do
        print_status "Building nested package: $pkg_dir"

        cd "$pkg_dir"

        # Check if it has a build script
        if grep -q '"build"' "package.json"; then
            # Detect common build tools for better stale node_modules handling.
            local nested_build_tool=""
            if grep -q "@wordpress/scripts" "package.json" || homeboy_wordpress_package_scripts_invoke_wp_scripts "package.json"; then
                nested_build_tool="wordpress-scripts"
            elif grep -q '"vite"' "package.json"; then
                nested_build_tool="vite"
            fi

            install_frontend_dependencies "$nested_build_tool" "  "

            # Hand `wp-scripts` off to the extension's pinned copy when this
            # nested package has none of its own (#2870).
            if [ "$nested_build_tool" = "wordpress-scripts" ]; then
                homeboy_wordpress_apply_extension_wp_scripts_toolchain "$(pwd)" "$EXTENSION_PATH"
            fi

            # Run build
            print_status "  Running build for $pkg_dir..."
            if run_frontend_build "$pkg_dir/" --silent; then
                print_success "  Built $pkg_dir successfully"
            else
                if [ "$REQUIRE_FRONTEND" = "1" ]; then
                    print_error "  Build failed for $pkg_dir (fatal: HOMEBOY_REQUIRE_FRONTEND=1)"
                    cd - > /dev/null
                    exit 1
                fi
                print_warning "  Build failed for $pkg_dir — continuing without it"
                FRONTEND_BUILD_FAILED=1
            fi
        else
            print_status "  No build script found in $pkg_dir, skipping"
        fi

        cd - > /dev/null
    done

    print_success "All nested packages built successfully"
}

# Create rsync exclude patterns
create_rsync_excludes() {
    local exclude_file="$1"

    if [ -f ".buildignore" ]; then
        # Convert .buildignore to rsync exclude format (preserve leading slash for root-only patterns).
        # Exclusions lose their trailing slash so they also cover symlinks. Includes keep
        # it: '+ */' admits directories only, while '+ *' would admit every file.
        sed '/^+ /!s|/$||; /^#/d; /^$/d' .buildignore > "$exclude_file"
    else
        # Default excludes if no .buildignore file
        # Note: /build/ is intentionally NOT excluded — @wordpress/scripts outputs
        # compiled JS/CSS there, and it must be included in the production ZIP.
        cat > "$exclude_file" << 'EOF'
.git
.gitignore
.gitattributes
README.md
CLAUDE.md
AGENTS.md
.claude
.vscode
.idea
*.swp
*.swo
*~
/dist/
*.zip
*.tar.gz
.DS_Store
._*
node_modules
*.log
*.tmp
*.temp
.env*
build.sh
.buildignore
/tests
phpunit.xml*
.github
composer.lock
package-lock.json
webpack.config.js
EOF
    fi

    resolve_tooling_php_bin
    HOMEBOY_WORDPRESS_PACKAGE_EXCLUDES_FILE="$exclude_file" \
    "$WORDPRESS_TOOLING_PHP_BIN" <<'PHP'
<?php
$settings = json_decode( getenv( 'HOMEBOY_SETTINGS_JSON' ) ?: '{}', true );
if ( ! is_array( $settings ) ) {
	fwrite( STDERR, "Invalid HOMEBOY_SETTINGS_JSON; expected a JSON object.\n" );
	exit( 1 );
}

$patterns = $settings['package_excludes'] ?? [];
if ( ! is_array( $patterns ) ) {
	fwrite( STDERR, "extensions.wordpress.package_excludes must be an array of rsync exclude patterns.\n" );
	exit( 1 );
}

$exclusions = [];
foreach ( $patterns as $pattern ) {
	if ( ! is_string( $pattern ) || '' === trim( $pattern ) ) {
		fwrite( STDERR, "extensions.wordpress.package_excludes entries must be non-empty strings.\n" );
		exit( 1 );
	}

	$normalized = str_replace( '\\', '/', $pattern );
	if ( preg_match( '#(^|/)\.\.(/|$)#', $normalized ) || str_starts_with( $normalized, '//' ) || preg_match( '#^[A-Za-z]:/#', $normalized ) ) {
		fwrite( STDERR, "Package excludes cannot contain traversal or filesystem-absolute paths: {$pattern}\n" );
		exit( 1 );
	}

	// A single leading slash is an rsync root anchor, relative to the component.
	// The explicit prefix keeps every entry an exclusion, whatever it starts with.
	$exclusions[] = '- ' . $normalized;
}

// The first matching rule wins, so package_excludes go ahead of the other rules:
// a '+ ' include cannot bring back what they exclude. A '!' line clears all rules
// before it, so they go after the last one.
$exclude_file = getenv( 'HOMEBOY_WORDPRESS_PACKAGE_EXCLUDES_FILE' );
$rules        = preg_split( '/[\r\n]+/', file_get_contents( $exclude_file ), -1, PREG_SPLIT_NO_EMPTY );
$resets       = array_keys( $rules, '!', true );
array_splice( $rules, $resets ? end( $resets ) + 1 : 0, 0, $exclusions );
file_put_contents( $exclude_file, implode( "\n", $rules ) . "\n" );
PHP

}

resolve_package_artifacts() {
    local manifest_file="$1"
    local list_file="$2"

    : > "$list_file"
    printf '%s\n' '{"type":"wordpress.package_artifacts","artifacts":[]}' > "$manifest_file"

    [ -n "${HOMEBOY_SETTINGS_JSON:-}" ] || return 0
    [ "${HOMEBOY_SETTINGS_JSON}" != "{}" ] || return 0

    resolve_tooling_php_bin
    HOMEBOY_WORDPRESS_PACKAGE_ARTIFACTS_MANIFEST="$manifest_file" \
    HOMEBOY_WORDPRESS_PACKAGE_ARTIFACTS_LIST="$list_file" \
    "$WORDPRESS_TOOLING_PHP_BIN" <<'PHP'
<?php
$settings = json_decode( getenv( 'HOMEBOY_SETTINGS_JSON' ) ?: '{}', true );
if ( ! is_array( $settings ) ) {
	fwrite( STDERR, "Invalid HOMEBOY_SETTINGS_JSON; expected a JSON object.\n" );
	exit( 1 );
}

$patterns = $settings['package_artifacts'] ?? [];
if ( ! is_array( $patterns ) ) {
	fwrite( STDERR, "extensions.wordpress.package_artifacts must be an array of component-relative glob patterns.\n" );
	exit( 1 );
}

$matches_by_path = [];

function package_artifact_matches( $pattern ) {
	if ( ! str_contains( $pattern, '**' ) ) {
		return glob( $pattern, GLOB_BRACE ) ?: [];
	}

	$regex = '';
	$length = strlen( $pattern );
	for ( $index = 0; $index < $length; $index++ ) {
		$character = $pattern[ $index ];
		if ( '*' === $character && '*' === ( $pattern[ $index + 1 ] ?? '' ) ) {
			$index++;
			if ( '/' === ( $pattern[ $index + 1 ] ?? '' ) ) {
				$index++;
				$regex .= '(?:.*/)?';
			} else {
				$regex .= '.*';
			}
			continue;
		}
		if ( '*' === $character ) {
			$regex .= '[^/]*';
			continue;
		}
		if ( '?' === $character ) {
			$regex .= '[^/]';
			continue;
		}
		$regex .= preg_quote( $character, '#' );
	}

	$matches  = [];
	$iterator = new RecursiveIteratorIterator(
		new RecursiveDirectoryIterator( '.', FilesystemIterator::SKIP_DOTS )
	);
	foreach ( $iterator as $file ) {
		$relative = str_replace( '\\', '/', $file->getPathname() );
		$relative = preg_replace( '#^\./#', '', $relative );
		if ( preg_match( '#^' . $regex . '$#', $relative ) ) {
			$matches[] = $relative;
		}
	}

	return $matches;
}

foreach ( $patterns as $pattern ) {
	if ( ! is_string( $pattern ) || '' === $pattern ) {
		fwrite( STDERR, "extensions.wordpress.package_artifacts entries must be non-empty strings.\n" );
		exit( 1 );
	}

	$normalized = str_replace( '\\', '/', $pattern );
	if ( str_starts_with( $normalized, '/' ) || preg_match( '#^[A-Za-z]:/#', $normalized ) || preg_match( '#(^|/)\.\.(/|$)#', $normalized ) ) {
		fwrite( STDERR, "Package artifact patterns must be component-relative and cannot contain '..': {$pattern}\n" );
		exit( 1 );
	}

	$matches = package_artifact_matches( $normalized );
	$files   = [];
	foreach ( $matches as $match ) {
		if ( is_file( $match ) && ! is_link( $match ) ) {
			$relative = str_replace( '\\', '/', $match );
			if ( str_starts_with( $relative, './' ) ) {
				$relative = substr( $relative, 2 );
			}
			$files[]  = $relative;
		}
	}

	if ( [] === $files ) {
		fwrite( STDERR, "Declared WordPress package artifact pattern matched no files: {$pattern}\n" );
		exit( 1 );
	}

	foreach ( $files as $relative ) {
		$matches_by_path[ $relative ] ??= $pattern;
	}
}

ksort( $matches_by_path, SORT_STRING );
$artifacts = [];
$list      = '';
foreach ( $matches_by_path as $relative => $pattern ) {
	$sha256      = hash_file( 'sha256', $relative ) ?: '';
	$artifacts[] = [
		'path'    => $relative,
		'sha256'  => $sha256,
		'pattern' => $pattern,
	];
	$list .= $relative . "\t" . $sha256 . "\n";
}

$manifest = [
	'type'      => 'wordpress.package_artifacts',
	'artifacts' => $artifacts,
];

file_put_contents( getenv( 'HOMEBOY_WORDPRESS_PACKAGE_ARTIFACTS_MANIFEST' ), json_encode( $manifest, JSON_UNESCAPED_SLASHES ) . "\n" );
    file_put_contents( getenv( 'HOMEBOY_WORDPRESS_PACKAGE_ARTIFACTS_LIST' ), $list );
PHP
}

wordpress_setting() {
    local key="$1"
    local default_value="$2"

    resolve_tooling_php_bin
    HOMEBOY_WORDPRESS_SETTING_KEY="$key" \
    HOMEBOY_WORDPRESS_SETTING_DEFAULT="$default_value" \
    "$WORDPRESS_TOOLING_PHP_BIN" <<'PHP'
<?php
$settings = json_decode( getenv( 'HOMEBOY_SETTINGS_JSON' ) ?: '{}', true );
if ( ! is_array( $settings ) ) {
	$settings = [];
}

$key     = (string) getenv( 'HOMEBOY_WORDPRESS_SETTING_KEY' );
$default = (string) getenv( 'HOMEBOY_WORDPRESS_SETTING_DEFAULT' );
$value   = array_key_exists( $key, $settings ) ? $settings[ $key ] : $default;

if ( is_bool( $value ) ) {
	echo $value ? '1' : '0';
	return;
}

if ( null === $value ) {
	echo '';
	return;
}

echo (string) $value;
PHP
}

should_build_nested_packages() {
    local value="${HOMEBOY_BUILD_NESTED_PACKAGES:-}"
    if [ -z "$value" ]; then
        value="$(wordpress_setting build_nested_packages 1)"
    fi

    case "$(printf '%s' "$value" | tr '[:upper:]' '[:lower:]')" in
        0|false|no|off|skip|disabled)
            return 1
            ;;
    esac

    return 0
}

include_package_artifacts() {
    local staging_dir="$1"
    local manifest_file="/tmp/.wordpress-package-artifacts-$$.json"
    local list_file="/tmp/.wordpress-package-artifacts-$$.tsv"

    resolve_package_artifacts "$manifest_file" "$list_file"

    if [ -s "$list_file" ]; then
        while IFS=$'\t' read -r relative_path sha256; do
            [ -n "$relative_path" ] || continue
            mkdir -p "$staging_dir/$(dirname "$relative_path")"
            cp "$relative_path" "$staging_dir/$relative_path"
            print_status "Included package artifact: $relative_path (sha256: $sha256)"
        done < "$list_file"

        cat "$manifest_file"
    fi

    rm -f "$manifest_file" "$list_file"
}

# Stage exactly the regular files selected by a declared package profile.
# Exit 0 when staged, 2 when the setting is unset so the caller keeps rsync.
stage_package_profile() {
    local staging_dir="$1"

    resolve_tooling_php_bin
    HOMEBOY_WORDPRESS_PACKAGE_STAGING_DIR="$staging_dir" \
    "$WORDPRESS_TOOLING_PHP_BIN" <<'PHP'
<?php
$settings = json_decode( getenv( 'HOMEBOY_SETTINGS_JSON' ) ?: '{}', true );
if ( ! is_array( $settings ) ) {
	fwrite( STDERR, "Invalid HOMEBOY_SETTINGS_JSON; expected a JSON object.\n" );
	exit( 1 );
}

$package_profile = $settings['package_profile'] ?? null;
if ( null === $package_profile || [] === $package_profile ) {
	exit( 2 );
}
if ( ! is_array( $package_profile ) ) {
	fwrite( STDERR, "extensions.wordpress.package_profile must be an object with manifest and profile.\n" );
	exit( 1 );
}

$manifest_setting = $package_profile['manifest'] ?? null;
$profile_setting  = $package_profile['profile'] ?? null;
if ( ( null === $manifest_setting || '' === $manifest_setting ) && ( null === $profile_setting || '' === $profile_setting ) ) {
	exit( 2 );
}

function homeboy_wordpress_package_relative_path( $path, $label ) {
	if ( ! is_string( $path ) || '' === trim( $path ) ) {
		fwrite( STDERR, "{$label} must be a non-empty component-relative path.\n" );
		exit( 1 );
	}

	$normalized = str_replace( '\\', '/', $path );
	$normalized = preg_replace( '#^\./+#', '', $normalized );
	if (
		'' === $normalized
		|| '.' === $normalized
		|| str_starts_with( $normalized, '/' )
		|| str_starts_with( $normalized, '//' )
		|| preg_match( '#^[A-Za-z]:/#', $normalized )
		|| preg_match( '#(^|/)\.\.(/|$)#', $normalized )
		|| str_contains( $normalized, "\0" )
	) {
		fwrite( STDERR, "{$label} must be component-relative and cannot contain traversal or filesystem-absolute paths: {$path}\n" );
		exit( 1 );
	}

	return $normalized;
}

function homeboy_wordpress_package_contained_relative( $path, $label ) {
	$relative = homeboy_wordpress_package_relative_path( $path, $label );
	$root     = realpath( '.' );
	if ( false === $root ) {
		fwrite( STDERR, "Could not resolve the component root for package profile staging.\n" );
		exit( 1 );
	}

	$candidate = realpath( $relative );
	if ( false === $candidate ) {
		return $relative;
	}

	$root      = str_replace( '\\', '/', $root );
	$candidate = str_replace( '\\', '/', $candidate );
	if ( $candidate !== $root && ! str_starts_with( $candidate, $root . '/' ) ) {
		fwrite( STDERR, "{$label} must be component-relative and cannot contain traversal or filesystem-absolute paths: {$path}\n" );
		exit( 1 );
	}

	return $relative;
}

if ( ! is_string( $manifest_setting ) ) {
	fwrite( STDERR, "extensions.wordpress.package_profile.manifest must be a component-relative JSON path.\n" );
	exit( 1 );
}
if ( ! is_string( $profile_setting ) || 1 !== preg_match( '/^[A-Za-z0-9][A-Za-z0-9._-]*$/', $profile_setting ) ) {
	fwrite( STDERR, "extensions.wordpress.package_profile.profile must be a safe profile name.\n" );
	exit( 1 );
}

$manifest_relative = homeboy_wordpress_package_contained_relative( $manifest_setting, 'Package profile manifest' );
if ( ! is_file( $manifest_relative ) || is_link( $manifest_relative ) ) {
	fwrite( STDERR, "Package profile manifest must be an existing component-relative JSON file: {$manifest_setting}\n" );
	exit( 1 );
}

$manifest_json = file_get_contents( $manifest_relative );
$manifest      = json_decode( $manifest_json, true );
if ( ! is_array( $manifest ) ) {
	fwrite( STDERR, "Package profile manifest must be a JSON object: {$manifest_setting}\n" );
	exit( 1 );
}

$profiles = $manifest['profiles'] ?? null;
if ( ! is_array( $profiles ) ) {
	fwrite( STDERR, "Package profile manifest must declare a profiles object.\n" );
	exit( 1 );
}

$profile = $profiles[ $profile_setting ] ?? null;
if ( ! is_array( $profile ) ) {
	fwrite( STDERR, "Package profile not found: {$profile_setting}\n" );
	exit( 1 );
}

$selectors = $profile['selectors'] ?? null;
if ( ! is_array( $selectors ) || [] === $selectors ) {
	fwrite( STDERR, "Package profile selectors must be a non-empty array.\n" );
	exit( 1 );
}

$selected = [];

function homeboy_wordpress_package_prefix_files( $prefix ) {
	$prefix = rtrim( $prefix, '/' );
	if ( ! is_dir( $prefix ) || is_link( $prefix ) ) {
		return [];
	}

	$files    = [];
	$iterator = new RecursiveIteratorIterator(
		new RecursiveDirectoryIterator( $prefix, FilesystemIterator::SKIP_DOTS )
	);
	foreach ( $iterator as $file ) {
		if ( $file->isLink() || ! $file->isFile() ) {
			continue;
		}

		$relative = str_replace( '\\', '/', $file->getPathname() );
		$relative = preg_replace( '#^\./#', '', $relative );
		homeboy_wordpress_package_contained_relative( $relative, 'Package profile selected file' );
		$files[] = $relative;
	}

	return $files;
}

foreach ( $selectors as $selector ) {
	if ( ! is_array( $selector ) || ! isset( $selector['type'], $selector['path'] ) || ! is_string( $selector['type'] ) || ! is_string( $selector['path'] ) ) {
		fwrite( STDERR, "Package profile selectors must be objects with type and path.\n" );
		exit( 1 );
	}

	$type = $selector['type'];
	if ( 'file' !== $type && 'prefix' !== $type ) {
		fwrite( STDERR, "Package profile selector type must be file or prefix.\n" );
		exit( 1 );
	}

	$selector_path = homeboy_wordpress_package_contained_relative( $selector['path'], 'Package profile selector path' );
	if ( 'file' === $type ) {
		if ( is_link( $selector_path ) || ! is_file( $selector_path ) ) {
			fwrite( STDERR, "Package profile file selector did not match a regular file: {$selector['path']}\n" );
			exit( 1 );
		}

		$selected[ $selector_path ] = true;
		continue;
	}

	foreach ( homeboy_wordpress_package_prefix_files( $selector_path ) as $relative ) {
		$selected[ $relative ] = true;
	}
}

$required_files = $profile['required_files'] ?? [];
if ( ! is_array( $required_files ) ) {
	fwrite( STDERR, "Package profile required_files must be an array of component-relative paths.\n" );
	exit( 1 );
}

foreach ( $required_files as $required ) {
	if ( ! is_string( $required ) ) {
		fwrite( STDERR, "Package profile required_files must be an array of component-relative paths.\n" );
		exit( 1 );
	}

	$required_path = homeboy_wordpress_package_relative_path( $required, 'Package profile required file' );
	if ( ! isset( $selected[ $required_path ] ) ) {
		fwrite( STDERR, "Package profile required file is missing: {$required}\n" );
		exit( 1 );
	}
}

ksort( $selected, SORT_STRING );

$staging_dir = getenv( 'HOMEBOY_WORDPRESS_PACKAGE_STAGING_DIR' );
if ( ! is_string( $staging_dir ) || '' === $staging_dir ) {
	fwrite( STDERR, "Package profile staging directory is required.\n" );
	exit( 1 );
}

foreach ( array_keys( $selected ) as $relative ) {
	$destination = $staging_dir . '/' . $relative;
	$directory   = dirname( $destination );
	if ( ! is_dir( $directory ) && ! mkdir( $directory, 0777, true ) && ! is_dir( $directory ) ) {
		fwrite( STDERR, "Could not stage package profile file: {$relative}\n" );
		exit( 1 );
	}
	if ( ! copy( $relative, $destination ) ) {
		fwrite( STDERR, "Could not stage package profile file: {$relative}\n" );
		exit( 1 );
	}
}

$evidence = [
	'type'     => 'wordpress.package_profile',
	'manifest' => $manifest_relative,
	'profile'  => $profile_setting,
	'files'    => array_keys( $selected ),
];
echo json_encode( $evidence, JSON_UNESCAPED_SLASHES ) . "\n";
PHP
}

# A Git checkout packages the working copies of indexed paths. For standalone
# source exports (no Git work tree), keep the exclude-only copy.
initialize_package_files() {
    PACKAGE_FROM_GIT=0
    PACKAGE_FILES="${STAGING_ROOT}/package-files"
    local git_context
    if git_context="$(LC_ALL=C git rev-parse --is-inside-work-tree 2>&1)"; then
        if [ "$git_context" = "true" ]; then
            PACKAGE_FROM_GIT=1
            git ls-files -z --cached -- . > "$PACKAGE_FILES"
        fi
    elif [[ "$git_context" != 'fatal: not a git repository'* ]]; then
        print_error "Could not inspect the Git checkout: $git_context"
        exit 1
    fi
}

package_source_path() {
    [ "$PACKAGE_FROM_GIT" = "0" ] || git --literal-pathspecs ls-files --error-unmatch -- "$1" >/dev/null 2>&1
}

# List the candidates that exist as files or symlinks, NUL-delimited, for rsync
# --files-from. Paths below a symlinked directory are not part of the checkout.
# The ./ prefix keeps rsync from reading '#' and ';' names as comments.
list_existing_package_files() {
    # shellcheck disable=SC2016
    "$WORDPRESS_TOOLING_PHP_BIN" -r '
        foreach ( array_unique( explode( "\0", stream_get_contents( STDIN ) ) ) as $path ) {
            if ( ! is_file( $path ) && ! is_link( $path ) ) {
                continue;
            }
            for ( $parent = dirname( $path ); "." !== $parent; $parent = dirname( $parent ) ) {
                if ( is_link( $parent ) ) {
                    continue 2;
                }
            }
            echo "./", $path, "\0";
        }
    ' < "$PACKAGE_FILES"
}

# Copy files to staging directory
copy_project_files() {
    print_status "Copying project files to staging directory..."

    local staging_dir="${STAGING_ROOT}/$PROJECT_NAME"
    mkdir -p "$staging_dir"

    local profile_status=0
    stage_package_profile "$staging_dir" || profile_status=$?
    if [ "$profile_status" -eq 0 ]; then
        print_success "Project files copied successfully"
        return
    fi
    if [ "$profile_status" -ne 2 ]; then
        exit "$profile_status"
    fi

    local exclude_file="${STAGING_ROOT}/rsync-excludes"
    create_rsync_excludes "$exclude_file"

    if [ "$PACKAGE_FROM_GIT" = "1" ]; then
        # Composer replaced vendor/ from scratch during this build. A local
        # vendor/ without a production install is not an implicit input.
        if [ "$PRODUCTION_DEPS_INSTALLED" = "1" ] && [ -d vendor ] && [ ! -L vendor ]; then
            find vendor -name .git -prune -o \( -type f -o -type l \) -print0 >> "$PACKAGE_FILES"
        fi
        # Copy the Git-derived allowlist first and apply the ordered rules to
        # that copy, so a '+ ' rule cannot admit a file outside the allowlist.
        local candidates_dir="${STAGING_ROOT}/package-candidates"
        mkdir -p "$candidates_dir"
        list_existing_package_files > "${PACKAGE_FILES}.existing"
        rsync -a --quiet --from0 --files-from="${PACKAGE_FILES}.existing" ./ "$candidates_dir/"
        rsync -am --quiet --exclude-from="$exclude_file" "$candidates_dir/" "$staging_dir/"
    else
        rsync -a --quiet --exclude-from="$exclude_file" ./ "$staging_dir/"
    fi

    include_package_artifacts "$staging_dir"

    print_success "Project files copied successfully"
}

# Validate build structure
validate_build() {
    print_status "Validating build structure..."

    local staging_dir="${STAGING_ROOT}/$PROJECT_NAME"

    # Check main file exists
    if [ ! -f "$staging_dir/$PROJECT_MAIN_FILE" ]; then
        print_error "Main file not found in build: $PROJECT_MAIN_FILE"
        return 1
    fi

    if [ "$PROJECT_TYPE" = "plugin" ]; then
        # Plugin validation: Check for common directories
        local found_dirs=false
        for dir in "inc" "includes" "assets" "src"; do
            if [ -d "$staging_dir/$dir" ]; then
                found_dirs=true
                break
            fi
        done

        if [ "$found_dirs" = false ]; then
            print_warning "No standard plugin directories found (inc, includes, assets, src)"
        fi

    elif [ "$PROJECT_TYPE" = "theme" ]; then
        # Theme validation: every theme needs style.css plus a root fallback
        # template. Block themes provide templates/index.html; classic themes
        # provide index.php. Detect by the canonical block-theme signal
        # (presence of templates/index.html, which is what WP core's
        # wp_is_block_theme() checks) -- NOT by the presence of theme.json.
        # A theme.json does NOT make a theme a block theme: classic themes
        # legitimately ship theme.json for global styles, color palettes, and
        # font registration (wp_theme_json_data_theme) while still rendering
        # via index.php. Keying off theme.json misdetects those classic themes
        # as block themes and wrongly requires templates/index.html.
        local required_files=("style.css")
        if [ -f "$staging_dir/templates/index.html" ]; then
            required_files+=("templates/index.html")
        else
            required_files+=("index.php")
        fi

        local missing_files=()

        for file in "${required_files[@]}"; do
            if [ ! -f "$staging_dir/$file" ]; then
                missing_files+=("$file")
            fi
        done

        if [ ${#missing_files[@]} -ne 0 ]; then
            print_error "Essential theme files missing: ${missing_files[*]}"
            return 1
        fi
    fi

    validate_block_assets "$staging_dir"

    print_success "Build structure validation passed"
    return 0
}

# List block build output the staged package lacks: block.json script/style
# references (`file:` paths under a build/ or dist/ directory), and PHP block
# registrations whose path literal points into build/ or dist/ (for example
# register_block_type( __DIR__ . '/build/blocks/foo' )). A PHP path is found
# relative to the plugin root or to the registering file.
missing_block_assets() {
    # shellcheck disable=SC2016
    "$WORDPRESS_TOOLING_PHP_BIN" -r '
        $root = $argv[1];
        $keys = [ "editorScript", "script", "viewScript", "viewScriptModule", "scriptModule",
            "editorStyle", "style", "viewStyle" ];
        $dirs = new RecursiveIteratorIterator( new RecursiveCallbackFilterIterator(
            new RecursiveDirectoryIterator( $root, FilesystemIterator::SKIP_DOTS ),
            fn ( $file ) => ! ( $file->isDir() && in_array( $file->getFilename(), [ "node_modules", "vendor", ".git" ], true ) )
        ) );
        $missing = [];
        $output_dir = fn ( array $parts ) => in_array( "build", $parts, true ) || in_array( "dist", $parts, true );
        foreach ( $dirs as $file ) {
            if ( "php" === $file->getExtension() ) {
                $php_dir = substr( $file->getPath(), strlen( $root ) + 1 );
                $php_file = ( "" === $php_dir ? "" : $php_dir . "/" ) . $file->getFilename();
                preg_match_all(
                    "/\\b(?:register_block_type(?:_from_metadata)?|wp_register_block_metadata_collection|wp_register_block_types_from_metadata_collection)\\s*\\(([^;]*)/",
                    (string) file_get_contents( $file->getPathname() ),
                    $calls
                );
                foreach ( $calls[1] as $args ) {
                    preg_match_all( "/\x27([^\x27]*)\x27|\"([^\"]*)\"/", $args, $literals, PREG_SET_ORDER );
                    foreach ( $literals as $literal ) {
                        $parts = array_values( array_filter(
                            explode( "/", $literal[2] ?? $literal[1] ),
                            fn ( $part ) => "" !== $part && "." !== $part
                        ) );
                        if ( ! $output_dir( $parts ) || in_array( "..", $parts, true ) ) {
                            continue;
                        }
                        $path = implode( "/", $parts );
                        if ( ! file_exists( $root . "/" . $path )
                            && ! file_exists( $root . "/" . ( "" === $php_dir ? "" : $php_dir . "/" ) . $path ) ) {
                            $missing[ $path ] = "registered by " . $php_file;
                        }
                    }
                }
                continue;
            }
            if ( "block.json" !== $file->getFilename() ) {
                continue;
            }
            $block = json_decode( (string) file_get_contents( $file->getPathname() ), true );
            if ( ! is_array( $block ) ) {
                continue;
            }
            $block_dir = substr( $file->getPath(), strlen( $root ) + 1 );
            foreach ( $keys as $key ) {
                foreach ( (array) ( $block[ $key ] ?? [] ) as $ref ) {
                    if ( ! is_string( $ref ) || ! str_starts_with( $ref, "file:" ) ) {
                        continue;
                    }
                    $parts = [];
                    foreach ( explode( "/", ( "" === $block_dir ? "" : $block_dir . "/" ) . substr( $ref, 5 ) ) as $part ) {
                        if ( "" === $part || "." === $part ) {
                            continue;
                        }
                        if ( ".." === $part ) {
                            array_pop( $parts );
                        } else {
                            $parts[] = $part;
                        }
                    }
                    if ( ! $output_dir( array_slice( $parts, 0, -1 ) ) ) {
                        continue;
                    }
                    $path = implode( "/", $parts );
                    if ( ! file_exists( $root . "/" . $path ) ) {
                        $missing[ $path ] = "referenced by " . $block_dir . "/block.json";
                    }
                }
            }
        }
        ksort( $missing );
        foreach ( $missing as $path => $source ) {
            echo $path, " (", $source, ")\n";
        }
    ' "$1"
}

# A block whose block.json points at build output the package lacks ships
# without its JS/CSS. Report it like any other missing frontend build output.
validate_block_assets() {
    local missing
    missing="$(missing_block_assets "$1")" || exit 1
    [ -n "$missing" ] || return 0

    local report=print_warning line
    [ "${REQUIRE_FRONTEND:-0}" = "1" ] && report=print_error
    "$report" "Block assets missing from package:"
    while IFS= read -r line; do
        "$report" "  $line"
    done <<< "$missing"
    if [ "$report" = print_error ]; then
        print_error "Missing block assets are fatal (HOMEBOY_REQUIRE_FRONTEND=1)"
        exit 1
    fi
    FRONTEND_BUILD_FAILED=1
}

# Run tests (before production deps are installed)
run_tests() {
    if [ -f "composer.json" ] && package_source_path composer.json && grep -q '"test"' composer.json; then
        # Check for test override settings
        # Default: skip tests during builds. Use HOMEBOY_SKIP_TESTS=0 to force tests.
        # Tests should run via `homeboy review test`, not during builds/deploys.
        SKIP_TESTS="${HOMEBOY_SKIP_TESTS:-1}"
        USE_LOCAL_TESTS="${HOMEBOY_USE_LOCAL_TESTS:-}"

        if [ "$SKIP_TESTS" = "true" ] || [ "$SKIP_TESTS" = "1" ]; then
            print_status "Skipping tests (HOMEBOY_SKIP_TESTS=$SKIP_TESTS)"
        elif [ "$USE_LOCAL_TESTS" = "true" ] || [ "$USE_LOCAL_TESTS" = "1" ]; then
            print_status "Using local test infrastructure (HOMEBOY_USE_LOCAL_TESTS=$USE_LOCAL_TESTS)"
            if [ -f "vendor/bin/phpunit" ]; then
                vendor/bin/phpunit --testdox 2>&1
            elif [ -f "tests/vendor/bin/phpunit" ]; then
                tests/vendor/bin/phpunit --testdox 2>&1
            else
                print_error "No local PHPUnit found. Run 'composer install' or install module's test infrastructure."
                return 1
            fi
        else
            # Run tests with module infrastructure (default)
            print_status "Running tests with module infrastructure..."
            if ! bash "${EXTENSION_PATH}/scripts/test/test-runner.sh"; then
                print_error "Test pipeline failed. See error details above."
                return 1
            fi
            print_success "Tests passed"
        fi
    fi
    return 0
}

# PHP syntax validation. The only lint pass of the build: it covers exactly the
# shipped files, production vendor/ included, in parallel batches. `php -l`
# deliberately uses the ambient interpreter (see resolve_tooling_php_bin).
validate_php_syntax() {
    print_status "Running PHP syntax check on build..."

    local staging_dir="${STAGING_ROOT}/$PROJECT_NAME"
    local jobs

    if [ ! -d "$staging_dir" ]; then
        print_error "Staging directory not found for PHP syntax validation: $staging_dir"
        return 1
    fi

    jobs="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)"

    # Each batch lints its files one by one (older interpreters lint only the
    # first file given to `php -l`) and prints only failures.
    # shellcheck disable=SC2016
    if ! find "$staging_dir" -type f -name "*.php" -print0 \
        | xargs -0 -n 50 -P "$jobs" sh -c '
            status=0
            for file in "$@"; do
                output="$(php -l "$file" 2>&1)" || { printf "%s\n" "$output"; status=1; }
            done
            exit "$status"
        ' php-lint; then
        print_error "PHP syntax errors found. Build aborted."
        return 1
    fi

    print_success "PHP syntax check passed"
    return 0
}

# Create production ZIP
create_production_zip() {
    print_status "Creating production ZIP file..."

    # Ensure build/ output dir exists (may contain npm build output too)
    mkdir -p build

    local component_root="$(pwd)"
    local zip_file="${component_root}/build/$PROJECT_NAME.zip"
    local staging_dir="${STAGING_ROOT}/$PROJECT_NAME"

    # Remove existing ZIP if it exists
    if [ -f "$zip_file" ]; then
        rm -f "$zip_file"
    fi

    # Create ZIP from staging directory (must be in staging root for correct paths)
    # Store links as links: dereferencing one could bypass staging selection.
    (cd "$STAGING_ROOT" && zip -ry "$zip_file" "$PROJECT_NAME/" -q)

    local file_size
    file_size=$(ls -lh "$zip_file" | awk '{print $5}')

    print_success "Production ZIP created: $zip_file ($file_size)"

}

# Main build process
build_project() {
    print_status "Starting build process for $PROJECT_NAME v$PROJECT_VERSION"
    print_status "============================================="

    initialize_package_files

    # Run tests FIRST while dev dependencies are still available
    if ! run_tests; then
        print_error "Tests failed"
        exit 1
    fi

    clean_previous_builds
    begin_frontend_lifecycle
    build_frontend_assets
    if should_build_nested_packages; then
        build_nested_packages
    else
        print_status "Skipping nested package builds (build_nested_packages disabled)"
    fi
    restore_frontend_outputs || exit 1
    install_production_deps
    copy_project_files

    # Failures exit through the EXIT trap, which restores dev dependencies.
    if ! validate_php_syntax; then
        print_error "PHP syntax validation failed"
        exit 1
    fi

    if ! validate_build; then
        print_error "Build validation failed"
        exit 1
    fi

    # Validate PSR-4 autoload paths
    if [ -f "${EXTENSION_PATH}/scripts/build/validate-psr4.sh" ]; then
        if ! bash "${EXTENSION_PATH}/scripts/build/validate-psr4.sh" "${STAGING_ROOT}/$PROJECT_NAME"; then
            print_error "PSR-4 autoload validation failed"
            exit 1
        fi
    fi

    create_production_zip
    restore_dev_deps
    # The artifact is written; the staging copy has no further use.
    remove_staging_tree

    print_success "Build process completed successfully!"
    print_success "Production package: build/$PROJECT_NAME.zip"
    echo ""
    print_status "Need production files? Simply unzip the archive!"
}

# Main script execution
main() {
    echo ""
    print_status "Universal WordPress Build Script"
    print_status "================================="
    echo ""

    FRONTEND_BUILD_FAILED=0
    PRODUCTION_DEPS_INSTALLED=0

    if is_core_dev_project; then
        build_core_dev_project
        return 0
    fi

    check_dependencies
    detect_project
    extract_metadata
    build_project

    if [ "$FRONTEND_BUILD_FAILED" = "1" ]; then
        echo ""
        print_warning "=========================================="
        print_warning "Build completed with frontend warnings"
        print_warning "PHP artifact was created successfully."
        print_warning "Frontend assets were NOT included."
        print_warning "Fix the frontend build to include JS/CSS."
        print_warning "=========================================="
    else
        echo ""
        print_status "Build complete!"
    fi
    echo ""
}

# Run the main function
main "$@"
