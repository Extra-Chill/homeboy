#!/usr/bin/env bash

# Prepare the component once the runtimes are on PATH.
#
# Platform wiring (shivammathur/setup-php, actions/setup-node, corepack) is
# handled by action.yml composite steps. Dependency policy is not this
# script's: which package manager runs, with which flags, is decided by Homeboy
# core and the component's extensions (`homeboy component setup`), never by
# shell literals here.
#
# Reads:
#   PORTABLE_EXTENSION    — primary extension id (wordpress, rust, nodejs)
#   COMPONENT_DIR         — directory containing homeboy.json (default ".")
#   AUTO_SETUP            — "true" (default) or "false" to skip
#   WP_CODEBOX_SOURCE_SHA — WP Codebox commit an earlier setup resolved

set -euo pipefail

if [ "${AUTO_SETUP:-true}" = "false" ]; then
  echo "Auto-setup disabled, skipping"
  exit 0
fi

EXTENSION="${PORTABLE_EXTENSION:-}"
COMPONENT_DIR="${COMPONENT_DIR:-.}"

# ── Extension setup ──
# Extension installation ran the extension's setup before PHP/Node existed on
# the runner. Run it again now that they do.

if [ -n "${EXTENSION}" ]; then
  echo "Setting up Homeboy extension dependencies (${EXTENSION})..."
  # Extension installation may already have resolved a moving WP Codebox ref.
  # Reuse that commit when setup runs again so checkout and provenance agree.
  if [ -n "${WP_CODEBOX_SOURCE_SHA:-}" ]; then
    HOMEBOY_WP_CODEBOX_REF="${WP_CODEBOX_SOURCE_SHA}" homeboy extension setup "${EXTENSION}" 2>&1
  else
    homeboy extension setup "${EXTENSION}" 2>&1
  fi
fi

# ── Component dependencies ──
# Core installs through the providers the component and its extensions
# declare. A component without one is a no-op.

is_transient_install_failure() {
  local log="$1"
  # An actual resolution or lockfile error wins over any earlier fetch noise.
  # npm peer-dependency *warnings* do not match this check.
  if grep -Eiq \
    -e 'npm (ERR!|error) code (ERESOLVE|EUSAGE)\b|ERR_PNPM_[A-Z_]*LOCKFILE' \
    -e 'lock file does not contain a compatible set of packages|is not present in the lock file' \
    "${log}"; then
    return 1
  fi

  # Homeboy forwards provider diagnostics (sometimes inside a JSON string).
  # Look for network codes and explicit fetch/HTTP or Composer transport errors,
  # not bare numbers such as versions, process exit codes, or port numbers.
  grep -Eiq \
    -e '\b(EIDLETIMEOUT|ETIMEDOUT|ECONNRESET|EAI_AGAIN|ENOTFOUND|E5[0-9]{2})\b' \
    -e 'ERR_PNPM_FETCH_5[0-9]{2}\b|HTTP(/[0-9.]+)?( status( code)?| code)?[: ]+5[0-9]{2}\b' \
    -e '5[0-9]{2} (Internal Server Error|Bad Gateway|Service Unavailable|Gateway Time-?out)\b' \
    -e 'curl error (5|6|7|18|28|52|55|56)\b' \
    -e 'Idle timeout reached for host|Could not resolve (host|proxy)|Connection reset by peer|Operation timed out' \
    "${log}"
}

install_component_dependencies() (
  local attempt status log
  local max_attempts=3 delay=2
  log="$(mktemp)"
  trap 'rm -f "${log}"' EXIT

  # All attempts and backoffs share the step's existing setup timeout.
  for ((attempt = 1; attempt <= max_attempts; attempt++)); do
    if homeboy component setup --path "${COMPONENT_DIR}" >"${log}" 2>&1; then
      cat "${log}"
      return 0
    else
      status=$?
    fi
    cat "${log}"

    if ! is_transient_install_failure "${log}"; then
      echo "Component dependency setup failed: deterministic failure (exit ${status})." >&2
      return "${status}"
    fi
    if [ "${attempt}" -eq "${max_attempts}" ]; then
      echo "Component dependency setup failed: transient network failure after ${attempt} attempts (exit ${status})." >&2
      return "${status}"
    fi

    echo "Component dependency setup: transient network failure on attempt ${attempt}/${max_attempts}; retrying in ${delay}s." >&2
    sleep "${delay}"
    delay=$((delay * 2))
  done
)

echo "Installing component dependencies (${COMPONENT_DIR})..."
install_component_dependencies

echo "Auto-setup complete"
