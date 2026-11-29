#!/usr/bin/env bash

# PHPStan uses fnmatch without FNM_PATHNAME; like shell case patterns, '*'
# can match across slashes. These patterns cover test helpers as well as tests.
WORDPRESS_TEST_DIR_PATTERNS=('tests/*' '*/tests/*')
WORDPRESS_SMOKE_PATH_PATTERNS=('smoke-*.php' '*/smoke-*.php' '*-smoke.php')

wordpress_lint_role_for_path() {
    local rel_path="$1" pattern

    case "$rel_path" in
        scoper.inc.php|scoper.php|*.scoper.inc.php) echo scoper_config; return ;;
        tests/*Test.php|tests/*TestCase.php|*/tests/*Test.php|*/tests/*TestCase.php) echo phpunit_test; return ;;
    esac

    for pattern in "${WORDPRESS_SMOKE_PATH_PATTERNS[@]}"; do
        # shellcheck disable=SC2053 # Match the pattern, not its literal text.
        if [[ "$rel_path" == $pattern ]]; then
            echo smoke_harness
            return
        fi
    done

    if [[ "$rel_path" == *.php ]]; then
        for pattern in "${WORDPRESS_TEST_DIR_PATTERNS[@]}"; do
            # shellcheck disable=SC2053 # Match the pattern, not its literal text.
            if [[ "$rel_path" == $pattern ]]; then
                echo test_support
                return
            fi
        done
    fi

    case "$rel_path" in
        tools/*|bin/*) echo tooling ;;
        *) echo production ;;
    esac
}

# Use component-relative paths for classification even when the lint glob
# contains absolute paths.
wordpress_lint_relpath() {
    local path="${1#"$PLUGIN_PATH"/}"
    printf '%s\n' "${path#./}"
}

wordpress_lint_syntax_only_role() {
    case "$1" in
        scoper_config|test_support|phpunit_test|smoke_harness) return 0 ;;
        *) return 1 ;;
    esac
}
