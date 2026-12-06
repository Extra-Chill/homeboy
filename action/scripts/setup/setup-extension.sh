#!/usr/bin/env bash

set -euo pipefail

# shellcheck source=/dev/null
source "$(dirname "${BASH_SOURCE[0]}")/requested-extension-ids.sh"
validate_extension_input

ids="$(requested_extension_ids)"
while IFS= read -r extension_id; do
  [ -n "${extension_id}" ] || continue
  homeboy extension setup "${extension_id}"
done <<< "${ids}"
