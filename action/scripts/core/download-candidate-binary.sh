#!/usr/bin/env bash

set -euo pipefail

repository="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"
run_id="${GITHUB_RUN_ID:?GITHUB_RUN_ID is required}"
destination="${BINARY_DESTINATION:-.homeboy-bin}"
selected=""
selected_attempt=0

while IFS= read -r name; do
  if [[ "${name}" =~ ^homeboy-candidate-binary-([0-9]+)$ ]]; then
    attempt="${BASH_REMATCH[1]}"
    if [ "${attempt}" -gt "${selected_attempt}" ]; then
      selected="${name}"
      selected_attempt="${attempt}"
    fi
  fi
done < <(gh api "repos/${repository}/actions/runs/${run_id}/artifacts" --paginate --jq '.artifacts[].name')

if [ -z "${selected}" ]; then
  echo "::error::No candidate Homeboy binary artifact exists for run ${run_id}."
  exit 1
fi

rm -rf "${destination}"
mkdir -p "${destination}"
gh run download "${run_id}" --repo "${repository}" --name "${selected}" --dir "${destination}"

binary="${destination}/homeboy"
if [ ! -f "${binary}" ]; then
  echo "::error::Artifact ${selected} did not contain homeboy."
  exit 1
fi

chmod +x "${binary}"
bash "$(dirname "${BASH_SOURCE[0]}")/write-candidate-binary-outputs.sh" "${binary}"
printf 'artifact-name=%s\n' "${selected}" >> "${GITHUB_OUTPUT}"
echo "Selected ${selected}."
