#!/usr/bin/env bash

validate_extension_input() {
  if [[ "${EXTENSION_INPUT:-}" == *,* ]]; then
    echo "::error::Comma-separated extension input is not supported. Declare multiple extensions in homeboy.json instead." >&2
    return 1
  fi
}

# Use the same extension selection for tree installation and runtime setup.
requested_extension_ids() {
  local config_file="${COMPONENT_DIR:-.}/homeboy.json"

  if [ -n "${EXTENSION_INPUT:-}" ]; then
    printf '%s\n' "${EXTENSION_INPUT}"
  elif [ -f "${config_file}" ]; then
    jq -r '.extensions // {} | keys[]' "${config_file}"
  else
    printf '%s\n' "${EXTENSION_ID:-}"
  fi
}
