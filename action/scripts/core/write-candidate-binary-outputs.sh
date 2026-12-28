#!/usr/bin/env bash

set -euo pipefail

binary="${1:?Candidate Homeboy binary path is required}"
if [[ "${binary}" == *$'\n'* || "${binary}" == *$'\r'* ]] || [ ! -f "${binary}" ]; then
  echo '::error::Candidate Homeboy binary path must name an existing file on a single line.'
  exit 1
fi

# Execute the exact file, including when its path is just a filename.
executable="${binary}"
[[ "${executable}" == /* ]] || executable="./${executable}"
if ! cli_revision="$("${executable}" --version 2>/dev/null)" || [ -z "${cli_revision}" ] || [[ "${cli_revision}" == *$'\n'* || "${cli_revision}" == *$'\r'* ]]; then
  echo "::error::Candidate binary '${binary}' did not report a single-line CLI revision with '--version'."
  exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
  digest="$(sha256sum < "${binary}" | cut -d' ' -f1)"
else
  digest="$(shasum -a 256 < "${binary}" | cut -d' ' -f1)"
fi

printf 'binary-path=%s\nbinary-sha256=%s\ncli-revision=%s\n' \
  "${binary}" "${digest}" "${cli_revision}" >> "${GITHUB_OUTPUT}"
echo "Identified ${binary} (${digest}; ${cli_revision})."
