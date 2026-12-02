#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_SCRIPT="${ROOT_DIR}/scripts/build/install-composer-dependencies.sh"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-wordpress-composer-vendor.XXXXXX")"
trap 'rm -rf "${WORK_DIR}"' EXIT

EXTENSION_DIR="${WORK_DIR}/wordpress"
BIN_DIR="${WORK_DIR}/bin"
mkdir -p "${EXTENSION_DIR}/scripts/build" "${EXTENSION_DIR}/vendor/composer" "${BIN_DIR}"
cp "${INSTALL_SCRIPT}" "${EXTENSION_DIR}/scripts/build/install-composer-dependencies.sh"
printf '%s\n' '{}' > "${EXTENSION_DIR}/composer.json"
printf '%s\n' '{}' > "${EXTENSION_DIR}/composer.lock"
printf '%s\n' 'stale package metadata' > "${EXTENSION_DIR}/vendor/composer/installed.php"
printf '%s\n' 'truncated package payload' > "${EXTENSION_DIR}/vendor/.incomplete"

cat > "${BIN_DIR}/composer" <<'SH'
#!/usr/bin/env bash
set -euo pipefail

vendor="${COMPOSER_VENDOR_DIR:-vendor}"
if [[ -e "${vendor}/.incomplete" || -e "${vendor}/composer/installed.php" ]]; then
    echo "stale vendor tree survived into composer install" >&2
    exit 91
fi

printf '%s\n' "$*" >> "${FAKE_COMPOSER_ARGS}"
if [[ "${FAKE_COMPOSER_FAIL:-0}" == "1" ]]; then
    mkdir -p "${vendor}/partial"
    echo "network failure mid-install" >&2
    exit 1
fi
mkdir -p "${vendor}/composer" "${vendor}/bin" "${vendor}/wp-phpunit/wp-phpunit"

cat > "${vendor}/composer/ClassLoader.php" <<'PHP'
<?php
namespace Composer\Autoload;
class ClassLoader {}
PHP

cat > "${vendor}/autoload.php" <<'PHP'
<?php
require __DIR__ . '/composer/ClassLoader.php';
return new Composer\Autoload\ClassLoader();
PHP

cat > "${vendor}/bin/phpcs" <<'SH_BIN'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${FAKE_PHPCS_ARGS}"
echo "PHP_CodeSniffer fixture"
SH_BIN

cat > "${vendor}/bin/phpstan" <<'SH_BIN'
#!/usr/bin/env bash
# Real PHPStan also loads ./vendor/autoload.php from the working directory.
# When that is a different tree with the same autoloader class, PHP fatals.
own_vendor="$(cd "$(dirname "$0")/.." && pwd)"
if [[ -f "${PWD}/vendor/autoload.php" && "$(cd "${PWD}/vendor" && pwd)" != "${own_vendor}" ]]; then
    echo "PHP Fatal error:  Cannot declare class ComposerAutoloaderInitFixture, because the name is already in use" >&2
    exit 255
fi
if [[ "${FAKE_CORRUPT_PHPSTAN:-0}" == "1" ]]; then
    echo "corrupted phpstan.phar" >&2
    exit 2
fi
echo "PHPStan fixture"
SH_BIN

chmod +x "${vendor}/bin/phpcs" "${vendor}/bin/phpstan"
printf '%s\n' '<?php' > "${vendor}/wp-phpunit/wp-phpunit/wp-tests-config.php"
SH
chmod +x "${BIN_DIR}/composer"

export FAKE_COMPOSER_ARGS="${WORK_DIR}/composer-args.txt"
export FAKE_PHPCS_ARGS="${WORK_DIR}/phpcs-args.txt"
install_dependencies() {
    PATH="${BIN_DIR}:${PATH}" bash "${EXTENSION_DIR}/scripts/build/install-composer-dependencies.sh"
}

install_dependencies

if [[ -e "${EXTENSION_DIR}/vendor/.incomplete" ]]; then
    echo "Incomplete vendor payload survived the clean install." >&2
    exit 1
fi

if ! grep -q -- 'install --quiet --no-interaction --prefer-dist' "${WORK_DIR}/composer-args.txt"; then
    echo "Expected a lockfile-backed Composer install." >&2
    exit 1
fi

for setup_case in matching changed-lock missing-tree corrupt-tree; do
    : > "${FAKE_COMPOSER_ARGS}"
    : > "${FAKE_PHPCS_ARGS}"
    case "${setup_case}" in
        changed-lock)
            # The staged and live autoloaders must not collide (#2932).
            printf '%s\n' '{"packages":[]}' > "${EXTENSION_DIR}/composer.lock"
            ;;
        missing-tree) rm -rf "${EXTENSION_DIR}/vendor" ;;
        corrupt-tree)
            # Leave the matching stamp intact but make the live PHPStan fail.
            printf '%s\n' '#!/usr/bin/env bash' 'exit 2' > "${EXTENSION_DIR}/vendor/bin/phpstan"
            ;;
    esac

    install_dependencies > "${WORK_DIR}/setup.out"
    if [[ "${setup_case}" == matching ]]; then
        [[ ! -s "${FAKE_COMPOSER_ARGS}" ]]
        grep -q '^Composer dependencies already current (lock [0-9a-f]\{8\})$' "${WORK_DIR}/setup.out"
    else
        grep -q '^install ' "${FAKE_COMPOSER_ARGS}"
    fi
    grep -qx -- '--version' "${FAKE_PHPCS_ARGS}"
    grep -q '^PHP dependency integrity checks passed\.$' "${WORK_DIR}/setup.out"
done

# Force a staged install for the failure cases below.
printf '%s\n' '{"packages-dev":[]}' > "${EXTENSION_DIR}/composer.lock"
if FAKE_CORRUPT_PHPSTAN=1 install_dependencies >/dev/null 2>&1; then
    echo "A corrupt PHPStan executable passed the vendor integrity check." >&2
    exit 1
fi

if [[ ! -f "${EXTENSION_DIR}/vendor/wp-phpunit/wp-phpunit/wp-tests-config.php" ]]; then
    echo "A corrupt PHPStan install replaced the previous working vendor tree." >&2
    exit 1
fi

if FAKE_COMPOSER_FAIL=1 install_dependencies >/dev/null 2>&1; then
    echo "A failed Composer install reported success." >&2
    exit 1
fi

if [[ ! -f "${EXTENSION_DIR}/vendor/wp-phpunit/wp-phpunit/wp-tests-config.php" ]]; then
    echo "A failed Composer install removed the previous working vendor tree." >&2
    exit 1
fi

if compgen -G "${EXTENSION_DIR}/vendor.staging-*" >/dev/null || compgen -G "${EXTENSION_DIR}/vendor.retired-*" >/dev/null; then
    echo "A failed Composer install left staging or retired vendor directories behind." >&2
    exit 1
fi

echo "WordPress extension Composer vendor integrity smoke passed."
