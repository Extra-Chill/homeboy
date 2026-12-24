#!/usr/bin/env bash

# Command categorisation shared by command resolution and scope resolution.
# Source this file — do not execute directly.
#
# Categories:
#   quality     — review lint, review test, review build, bench, ...
#   release     — release
#   operations  — deploy, git (passthrough; never auto-inferred)

# Print the category of one command: quality | release | operations.
command_category() {
  local base
  base="$(printf '%s' "$1" | awk '{print $1}')"
  case "${base}" in
    release) printf 'release\n' ;;
    deploy|git) printf 'operations\n' ;;
    *) printf 'quality\n' ;;
  esac
}

# Does this comma-separated command list contain a release command?
# Returns exit 0 (true) or 1 (false).
commands_include_release() {
  local cmd
  local -a commands
  IFS=',' read -ra commands <<< "$1"
  for cmd in "${commands[@]}"; do
    [ "$(command_category "${cmd}")" != release ] || return 0
  done
  return 1
}

# Is this comma-separated command list operations-only: at least one operations
# command and no quality or release command? Operations-only invocations never
# read extension runtime setup or changed-file scope.
# Returns exit 0 (true) or 1 (false).
commands_are_operations_only() {
  local list="$1" cmd has_operations=false
  local -a commands
  IFS=',' read -ra commands <<< "${list}"
  for cmd in "${commands[@]}"; do
    cmd="$(printf '%s' "${cmd}" | xargs)"
    [ -z "${cmd}" ] && continue
    case "$(command_category "${cmd}")" in
      operations) has_operations=true ;;
      *) return 1 ;;
    esac
  done
  [ "${has_operations}" = true ]
}
