#!/usr/bin/env bash

# Unified scope resolver — detects execution context and computes scope state.
#
# v2: Scope defaults to context-driven. PRs use changed-file scope automatically
# and non-PR events use full scope. Consumers may override with scope=changed
# or scope=full when a workflow needs explicit policy.
#
# Inputs (env vars):
#   GITHUB_EVENT_NAME  — pull_request, schedule, workflow_dispatch, push
#   BASE_SHA           — PR base commit (from github.event.pull_request.base.sha)
#   PUSH_BEFORE_SHA    — commit before a push (github.event.before)
#   HOMEBOY_DIFFERENTIAL_GATING — true when pushes need a baseline ref
#   PR_HEAD_REPO       — full_name of PR head repo (fork detection)
#   PR_HEAD_SHA        — PR head commit used for lint's committed file scope
#   GITHUB_REPOSITORY  — full_name of the base repo
#   SCOPE_INPUT        — auto | changed | full (default: auto)
#   COMMANDS_INPUT     — raw commands input; operations-only invocations skip
#                        base ancestry and use full scope
#   HOMEBOY_PREPARE_ONLY — true when no commands run
#
# Outputs (GITHUB_ENV + GITHUB_OUTPUT):
#   SCOPE_CONTEXT      — pr | push | cron | manual
#   SCOPE_BASE_REF     — PR merge base (also for full scope), or the
#                        commit before a push under differential gating
#   SCOPE_MODE         — changed | full
#   SCOPE_IS_FORK      — true | false

set -euo pipefail

# shellcheck source=action/scripts/core/command-categories.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../core/command-categories.sh"

# ── Step 1: Determine execution context ──

case "${GITHUB_EVENT_NAME:-}" in
  pull_request|pull_request_target|merge_group)
    # A merge-queue entry is a PR candidate: same diff scope and baselines.
    SCOPE_CONTEXT="pr"
    ;;
  push)
    SCOPE_CONTEXT="push"
    ;;
  schedule)
    SCOPE_CONTEXT="cron"
    ;;
  workflow_dispatch)
    SCOPE_CONTEXT="manual"
    ;;
  *)
    SCOPE_CONTEXT="manual"
    ;;
esac

# ── Step 2: Fork detection ──

SCOPE_IS_FORK="false"
if [ "${SCOPE_CONTEXT}" = "pr" ]; then
  if [ -n "${PR_HEAD_REPO:-}" ] && [ "${PR_HEAD_REPO}" != "${GITHUB_REPOSITORY}" ]; then
    SCOPE_IS_FORK="true"
    echo "Fork PR detected: ${PR_HEAD_REPO} → ${GITHUB_REPOSITORY}"
  fi
fi

# ── Step 3: Resolve base ref and scope mode ──

SCOPE_BASE_REF=""
SCOPE_MODE="full"
SCOPE_INPUT="${SCOPE_INPUT:-auto}"

case "${SCOPE_INPUT}" in
  ""|auto|changed|full)
    ;;
  *)
    echo "::warning::Unsupported scope '${SCOPE_INPUT}' - falling back to auto"
    SCOPE_INPUT="auto"
    ;;
esac

OPERATIONS_ONLY=false
if [ "${HOMEBOY_PREPARE_ONLY:-false}" != "true" ] && commands_are_operations_only "${COMMANDS_INPUT:-}"; then
  OPERATIONS_ONLY=true
fi

# PR base resolution supports differential gating independently of candidate scope.
if [ "${OPERATIONS_ONLY}" = "true" ]; then
  # Changed-file scope only feeds quality commands; operations never read it.
  echo "Operations-only invocation: skipping changed-scope resolution (full scope)."
  SCOPE_MODE="full"
elif [ "${SCOPE_CONTEXT}" = "pr" ] || [ "${SCOPE_INPUT}" = "changed" ]; then
  if [ -n "${BASE_SHA:-}" ]; then
    # Fetch enough ancestry for three-dot diff (base...HEAD) to find the merge base.
    # GitHub's default checkout is --depth=1 (shallow), which only has the tip commits.
    echo "Fetching base ancestry for scoped diffs (${BASE_SHA:0:8})..."

    git fetch origin "${BASE_SHA}" --depth=50 2>/dev/null || true
    git fetch --deepen=50 2>/dev/null || true

    if ! git merge-base "${BASE_SHA}" HEAD >/dev/null 2>&1; then
      echo "Merge base not found with depth=50, deepening further..."
      git fetch --deepen=200 2>/dev/null || true

      if ! git merge-base "${BASE_SHA}" HEAD >/dev/null 2>&1; then
        echo "Merge base still not found, unshallowing..."
        git fetch --unshallow 2>/dev/null || true
      fi
    fi

    if git merge-base "${BASE_SHA}" HEAD >/dev/null 2>&1; then
      MERGE_BASE=$(git merge-base "${BASE_SHA}" HEAD)
      echo "Merge base found: ${MERGE_BASE:0:8}"
      if [ "${SCOPE_CONTEXT}" = "pr" ]; then
        SCOPE_BASE_REF="${MERGE_BASE}"
      else
        SCOPE_BASE_REF="${BASE_SHA}"
      fi
      if [ "${SCOPE_INPUT}" != "full" ]; then
        SCOPE_MODE="changed"
        # A shallow synthetic merge checkout may not have the PR parent or
        # its ancestry. Fetch it without replacing the checkout lint will run on.
        if [ "${SCOPE_CONTEXT}" = "pr" ] && [ -n "${PR_HEAD_SHA:-}" ] &&
          ! git merge-base "${SCOPE_BASE_REF}" "${PR_HEAD_SHA}" >/dev/null 2>&1; then
          if ! git fetch --no-tags origin "${PR_HEAD_SHA}"; then
            echo "::warning::Could not fetch PR head ${PR_HEAD_SHA:0:8} — keeping existing scope behaviour"
          fi
        fi
      fi
    else
      echo "::warning::Could not find merge base — falling back to full scope"
      SCOPE_MODE="full"
    fi
  elif [ "${SCOPE_CONTEXT}" = "pr" ]; then
    echo "::warning::PR event but no BASE_SHA provided — falling back to full scope"
    SCOPE_MODE="full"
  else
    echo "::warning::scope=changed requires a pull request base SHA - falling back to full scope"
    SCOPE_MODE="full"
  fi
else
  # Non-PR auto scope uses full scope.
  SCOPE_MODE="full"
fi

# A differentially gated push compares against the commit it replaced. This only
# names the baseline: SCOPE_MODE, and so the candidate's scope, is untouched.
# Release invocations never check out another commit.
if [ "${SCOPE_CONTEXT}" = "push" ] && [ "${HOMEBOY_DIFFERENTIAL_GATING:-false}" = "true" ] &&
  [ -z "${SCOPE_BASE_REF}" ] && [[ "${PUSH_BEFORE_SHA:-}" =~ [^0] ]] &&
  [ "${OPERATIONS_ONLY}" != "true" ] && [ "${HOMEBOY_PREPARE_ONLY:-false}" != "true" ] &&
  [ "${COMMANDS_INPUT:-}" != "none" ] && ! commands_include_release "${COMMANDS_INPUT:-}"; then
  # Fetch only a missing commit: a depth-limited fetch can shallow a full clone.
  if git cat-file -e "${PUSH_BEFORE_SHA}^{commit}" 2>/dev/null ||
    { git fetch --no-tags --depth=1 origin "${PUSH_BEFORE_SHA}" 2>/dev/null &&
      git cat-file -e "${PUSH_BEFORE_SHA}^{commit}" 2>/dev/null; }; then
    SCOPE_BASE_REF="${PUSH_BEFORE_SHA}"
  else
    echo "::warning::Could not fetch pre-push commit ${PUSH_BEFORE_SHA:0:8} — running without a differential baseline"
  fi
fi

# ── Step 4: Write outputs ──

echo "SCOPE_CONTEXT=${SCOPE_CONTEXT}" >> "${GITHUB_ENV}"
echo "SCOPE_BASE_REF=${SCOPE_BASE_REF}" >> "${GITHUB_ENV}"
echo "SCOPE_MODE=${SCOPE_MODE}" >> "${GITHUB_ENV}"
echo "SCOPE_IS_FORK=${SCOPE_IS_FORK}" >> "${GITHUB_ENV}"

echo "scope-context=${SCOPE_CONTEXT}" >> "${GITHUB_OUTPUT}"
echo "scope-base-ref=${SCOPE_BASE_REF}" >> "${GITHUB_OUTPUT}"
echo "scope-mode=${SCOPE_MODE}" >> "${GITHUB_OUTPUT}"
echo "scope-is-fork=${SCOPE_IS_FORK}" >> "${GITHUB_OUTPUT}"

echo "Scope resolved: context=${SCOPE_CONTEXT} input=${SCOPE_INPUT} mode=${SCOPE_MODE} fork=${SCOPE_IS_FORK} base_ref=${SCOPE_BASE_REF:-(none)}"
