#!/usr/bin/env bash
# Resolve the consumer repository without checking out or reading PR code.
set -euo pipefail
workspace="$(mktemp -d)"
trap 'rm -rf "${workspace}"' EXIT
export HOMEBOY_OUTPUT_DIR="${HOMEBOY_OUTPUT_DIR:+$(realpath "${HOMEBOY_OUTPUT_DIR}")}"
export RESULTS="${RESULTS:-'{}'}"
git -C "${workspace}" init -q
git -C "${workspace}" remote add origin "${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}.git"
cd "${workspace}"
# A portable identity makes the synthetic checkout resolvable by the comment CLI.
source "${GITHUB_ACTION_PATH}/scripts/core/lib.sh"
jq -n --arg id "$(resolve_component_id)" '{id:$id}' > homeboy.json
bash "${GITHUB_ACTION_PATH}/scripts/pr/post-pr-comment.sh"
