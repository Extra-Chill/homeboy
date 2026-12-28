#!/usr/bin/env bash
set -euo pipefail

check_extension() (
  local component="$1" id="${1##*/}" tag work binary output reason
  if [[ "$component" == desktop ]]; then
    return 0
  fi

  if ! tag=$(gh api "repos/${GITHUB_REPOSITORY}/releases/latest" --jq .tag_name) || [[ -z "$tag" ]]; then
    echo "::error::Could not identify the latest published Homeboy release for ${id}." >&2
    return 1
  fi

  if ! work=$(mktemp -d); then
    echo "::error::Could not create an isolated manifest check directory for ${id}." >&2
    return 1
  fi
  trap 'rm -rf "$work"' EXIT
  local archive=homeboy-x86_64-unknown-linux-gnu.tar.xz
  if ! gh release download "$tag" --repo "$GITHUB_REPOSITORY" --pattern "$archive" --dir "$work"; then
    echo "::error::Could not download published Homeboy ${tag} for ${id}." >&2
    return 1
  fi
  if ! tar -xJf "$work/$archive" -C "$work" ||
    ! binary=$(find "$work" -type f -name homeboy -print -quit) || [[ ! -x "$binary" ]]; then
    echo "::error::Could not extract the published Homeboy ${tag} binary for ${id}." >&2
    return 1
  fi

  local config="$work/config"
  if ! mkdir -p "$config/extensions" || ! cp -R "$component" "$config/extensions/$id"; then
    echo "::error::Could not stage ${id} for its published Homeboy manifest check." >&2
    return 1
  fi

  if output=$(HOMEBOY_CONFIG_ROOT="$config" "$binary" extension show "$id"); then
    # Homeboy releases predating load-time enforcement can report an unsatisfied
    # constraint even when show exits successfully.
    if ! reason=$(jq -er '
      if .success != true then error("expected a successful extension show result")
      elif .data.extension.core_compatibility.status == "incompatible" then
        "requires Homeboy " + .data.extension.core_compatibility.requires_homeboy
      else "" end' <<< "$output"); then
      echo "::error::Could not read the result of the Homeboy ${tag} manifest check for ${id}." >&2
      return 1
    fi
    [[ -n "$reason" ]] || return 0
  elif ! reason=$(jq -er '
    .diagnostics | select(.details.problem == "homeboy_core.incompatible"
      or .details.category == "manifest_json_malformed"
      or .details.category == "manifest_deserialize_incompatible"
      or .details.category == "manifest_validation_incompatible")
    | .details.diagnostic as $diagnostic
    | if ($diagnostic | type) == "string" and (.message | contains($diagnostic) | not)
      then .message + ": " + $diagnostic else .message end' <<< "$output" 2>/dev/null); then
    echo "::error::Homeboy ${tag} could not complete the manifest check for ${id}." >&2
    printf '%s\n' "$output" >&2
    return 1
  fi

  echo "::error::Homeboy ${tag} refused ${id}'s manifest. The extension release is held and will be retried after the next core release." >&2
  printf '%s\n' "$reason" >&2
  return 1
)

retry_held_extensions() {
  local branch="$1" workflow=extensions-release.yml conclusion
  if ! conclusion=$(gh run list --repo "$GITHUB_REPOSITORY" --workflow "$workflow" \
    --branch "$branch" --status completed --limit 1 --json conclusion --jq '.[0].conclusion // ""'); then
    echo "::warning::Could not look up the latest completed extension release run." >&2
  elif [[ "$conclusion" == failure ]]; then
    if ! gh workflow run "$workflow" --repo "$GITHUB_REPOSITORY" --ref "$branch"; then
      echo "::warning::Could not dispatch the extension release retry." >&2
    fi
  fi
}

case "${1:-}" in
  check) check_extension "$2" ;;
  retry) retry_held_extensions "$2" ;;
  *) echo "Usage: $0 check <component-path> | retry <default-branch>" >&2; exit 2 ;;
esac
