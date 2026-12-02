#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXTENSION_PATH="$(cd "${SCRIPT_DIR}/../.." && pwd)"

cd "${EXTENSION_PATH}"

# Concurrent setups (an extension update racing a test run's hydration) must
# not replace vendor/ underneath each other.
exec 9>"${EXTENSION_PATH}/.composer-install.lock"
if command -v flock >/dev/null 2>&1; then
    flock 9
fi

verify_vendor() {
    local vendor_dir="$1"

    # Run every check from inside the tree being verified. PHPStan (and other
    # tools) also load ./vendor/autoload.php from the working directory; from
    # the extension root that is the live vendor/, whose autoloader class has
    # the same name as the staged one, so PHP fatals on redeclaration (#2932).
    (
        cd "${vendor_dir}" || exit 1

        # shellcheck disable=SC2016 # PHP variables, not shell variables.
        php -r '
$loader = require $argv[1];
if (! $loader instanceof Composer\Autoload\ClassLoader) {
    fwrite(STDERR, "Composer autoload did not return a ClassLoader.\n");
    exit(1);
}
' "${vendor_dir}/autoload.php" || exit 1

        for binary in phpcs phpstan; do
            if [[ ! -x "${vendor_dir}/bin/${binary}" ]]; then
                echo "Composer dependency integrity check failed: vendor/bin/${binary} is missing or not executable." >&2
                exit 1
            fi
            "${vendor_dir}/bin/${binary}" --version >/dev/null || exit 1
        done

        if [[ ! -f "${vendor_dir}/wp-phpunit/wp-phpunit/wp-tests-config.php" ]]; then
            echo "Composer dependency integrity check failed: the WP Codebox PHPUnit harness is incomplete." >&2
            exit 1
        fi
    )
}

stamp_name=".homeboy-composer-install"
fingerprint=""
if [[ -f composer.lock ]]; then
    # shellcheck disable=SC2016 # PHP variables, not shell variables.
    fingerprint="$(php -r '
$hash = hash_file("sha256", "composer.lock");
if ($hash === false) {
    exit(1);
}
printf("%s %d.%d", $hash, PHP_MAJOR_VERSION, PHP_MINOR_VERSION);
')" || fingerprint=""
fi

if [[ -n "${fingerprint}" && -d vendor && -f "vendor/${stamp_name}" ]] &&
    [[ "$(<"vendor/${stamp_name}")" == "${fingerprint}" ]] &&
    verify_vendor "${EXTENSION_PATH}/vendor"; then
    echo "Composer dependencies already current (lock ${fingerprint:0:8})"
    echo "PHP dependency integrity checks passed."
    exit 0
fi

# Composer trusts installed metadata even if package files are missing or
# truncated. Rebuild invalid trees in staging and only promote a verified
# tree, so an interrupted install leaves the previous vendor/ in place.
echo "Installing PHP dependencies..."
STAGING_DIR="vendor.staging-$$"
RETIRED_DIR="vendor.retired-$$"
rm -rf vendor.staging-* vendor.retired-*
trap 'rm -rf "${EXTENSION_PATH}/${STAGING_DIR}"' EXIT

COMPOSER_VENDOR_DIR="${STAGING_DIR}" composer install --quiet --no-interaction --prefer-dist
verify_vendor "${EXTENSION_PATH}/${STAGING_DIR}"
if [[ -n "${fingerprint}" ]]; then
    printf '%s\n' "${fingerprint}" > "${STAGING_DIR}/${stamp_name}"
fi

if [[ -e vendor ]]; then
    mv vendor "${RETIRED_DIR}"
fi
mv "${STAGING_DIR}" vendor
rm -rf "${RETIRED_DIR}"

echo "PHP dependency integrity checks passed."
