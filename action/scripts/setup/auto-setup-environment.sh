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

echo "Installing component dependencies (${COMPONENT_DIR})..."
homeboy component setup --path "${COMPONENT_DIR}" 2>&1

echo "Auto-setup complete"
