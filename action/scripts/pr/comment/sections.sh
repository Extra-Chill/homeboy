#!/usr/bin/env bash

set -euo pipefail

source "${GITHUB_ACTION_PATH}/scripts/scope/context.sh"
source "${GITHUB_ACTION_PATH}/scripts/pr/comment/lib.sh"
source "${GITHUB_ACTION_PATH}/scripts/pr/comment/timeout-triage.sh"

append_binary_source_warning() {
  [ "${BINARY_SOURCE:-source}" = "fallback" ] || return 0
  SECTION_BODY+="> :warning: **binary-source:** fallback release binary (source build failed)"$'\n\n'
}

status_icon() {
  case "$1" in
    pass|passed) printf '%s\n' ':white_check_mark:' ;;
    fail|failed) printf '%s\n' ':x:' ;;
    # Distinct from :x: on purpose. A reader scanning section icons must be
    # able to tell "this change broke tests" from "the suite never finished"
    # without opening the run.
    timeout) printf '%s\n' ':hourglass_flowing_sand:' ;;
    baseline_red|inconclusive|no_measurement) printf '%s\n' ':warning:' ;;
    invalid_evidence|no_comparable_evidence) printf '%s\n' ':x:' ;;
    not_run) printf '%s\n' ':fast_forward:' ;;
    skipped) printf '%s\n' ':fast_forward:' ;;
    *) printf '%s\n' ':warning:' ;;
  esac
}

status_label() {
  case "$1" in
    pass|passed) printf '%s\n' 'passed' ;;
    fail|failed) printf '%s\n' 'failed' ;;
    timeout) printf '%s\n' 'timed out' ;;
    baseline_red) printf '%s\n' 'baseline red' ;;
    inconclusive) printf '%s\n' 'inconclusive' ;;
    no_measurement) printf '%s\n' 'no measurement' ;;
    invalid_evidence) printf '%s\n' 'invalid evidence' ;;
    no_comparable_evidence) printf '%s\n' 'no comparable evidence' ;;
    not_run) printf '%s\n' 'not run (setup failed)' ;;
    skipped) printf '%s\n' 'skipped' ;;
    *) printf '%s\n' 'unknown' ;;
  esac
}

scope_suffix_for_command() {
  local command="$1"
  local scope_flags
  scope_flags="$(scope_flags_for "${command}")"

  if [ -n "${scope_flags}" ]; then
    printf ' %s\n' "${scope_flags}"
  else
    printf '\n'
  fi
}

append_json_hints() {
  local json_file="$1"
  local hints

  hints="$(jq -r '(.data.hints // .hints // [])[]? | gsub("@"; "@\u200b")' "${json_file}" 2>/dev/null || true)"
  [ -n "${hints}" ] || return 0

  while IFS= read -r hint; do
    [ -n "${hint}" ] || continue
    SECTION_BODY+="> :information_source: ${hint}"$'\n'
  done <<< "${hints}"
}

# Findings come from `data.findings`, the field Homeboy writes. Older pinned
# binaries wrote `lint_findings` and `failed_tests`.
append_lint_details() {
  local json_file="$1"
  local details

  details="$(jq -r '
    def safe: tostring | gsub("@"; "@\u200b") | gsub("[`\r\n]"; " ");
    (if (.data | type) == "object" then .data else . end)
    | ((.formatting_findings.files // []) as $files
       | ($files[:10][] | "- `" + safe + "` needs formatting"),
         (if ($files | length) > 10 then "- _… \($files | length - 10) more file(s) need formatting_" else empty end)),
      ((.findings // .lint_findings // []) as $findings
       | ($findings | group_by(.category // .tool // "lint") | sort_by(-length)) as $groups
       | ($groups[:10][] | "- `" + (.[0] | .category // .tool // "lint" | safe) + "` — \(length) finding(s)"),
         (if ($groups | length) > 10 then "- _… \($groups | length - 10) more categories_" else empty end),
         (if ($findings | length) > 0 then "- _Total: \($findings | length) finding(s)_" else empty end))
  ' "${json_file}" 2>/dev/null || true)"

  if [ -n "${details}" ]; then
    SECTION_BODY+="${details}"$'\n'
  fi
}

append_test_details() {
  local json_file="$1"
  local details counts failed passed skipped total

  failed="$(jq -r '(.data.test_counts.failed // .test_counts.failed // 0)' "${json_file}" 2>/dev/null || printf '0')"
  passed="$(jq -r '(.data.test_counts.passed // .test_counts.passed // 0)' "${json_file}" 2>/dev/null || printf '0')"
  skipped="$(jq -r '(.data.test_counts.skipped // .test_counts.skipped // 0)' "${json_file}" 2>/dev/null || printf '0')"
  total="$(jq -r '(.data.test_counts.total // .test_counts.total // 0)' "${json_file}" 2>/dev/null || printf '0')"

  if [ "${total}" != "0" ] && [ "${total}" != "null" ]; then
    if [ "${failed}" != "0" ] && [ "${failed}" != "null" ]; then
      SECTION_BODY+="- **${failed} failed** out of ${total} total"$'\n'
    elif [ "${passed}" != "0" ] && [ "${passed}" != "null" ]; then
      SECTION_BODY+="- ${passed} passed"$'\n'
    fi
    if [ "${skipped}" != "0" ] && [ "${skipped}" != "null" ]; then
      SECTION_BODY+="- ${skipped} skipped"$'\n'
    fi
  fi

  details="$(jq -r '
    def safe: tostring | gsub("@"; "@\u200b") | gsub("[`\r\n]"; " ");
    (if (.data | type) == "object" then .data else . end)
    | (.findings // .failed_tests // []) as $tests
    | ($tests[:10][]
       | (.metadata.test_name // .name // .test // .case // .message // "test") as $name
       | "- `" + ($name | safe) + "`"
         + (if .message and .message != $name then " — `" + (.message | safe | .[:300]) + "`" else "" end)
         + (if .file then " (`" + (.file | safe) + (if .line then ":\(.line)" else "" end) + "`)" else "" end)),
      (if ($tests | length) > 10 then "- _… \($tests | length - 10) more failed test(s)_" else empty end)
  ' "${json_file}" 2>/dev/null || true)"
  if [ -n "${details}" ]; then
    SECTION_BODY+="${details}"$'\n'
  fi
}

append_command_details() {
  local command="$1"
  local json_file="$2"

  case "$(quality_base_command "${command}")" in
    lint) append_lint_details "${json_file}" ;;
    test) append_test_details "${json_file}" ;;
  esac
}

# Name the failing tests the differential gate found new relative to the
# baseline, capped for the comment, or say why they cannot be named.
# See Extra-Chill/homeboy#18363.
append_differential_failed_tests() {
  local verdict="$1" lines

  lines="$(printf '%s' "${verdict}" | jq -r --argjson limit "${DIFFERENTIAL_FAILED_TEST_LIMIT:-10}" '
    def safe: tostring | gsub("@"; "@\u200b") | gsub("[`\r\n]"; " ");
    if (.new_failed_tests | type) == "array" then
      (.new_failed_tests | length) as $total
      | if $total == 0 then
          "No failing test is new relative to the baseline by test ID."
        else
          (if .new_failed_tests_basis == "failure_details"
            then "New failing tests (\($total), from failure details; per-test outcome evidence was not usable):"
            else "New failing tests (\($total)):" end),
          (.new_failed_tests[:$limit][] | "- `" + safe + "`"),
          (if $total > $limit then "- …and \($total - $limit) more" else empty end)
        end
    elif (.new_failed_tests_unavailable_reason | type) == "string" then
      "> " + (.new_failed_tests_unavailable_reason | safe)
    else empty end
  ' 2>/dev/null || true)"
  if [ -n "${lines}" ]; then
    SECTION_BODY+="${lines}"$'\n\n'
  fi
}

append_split_command_section() {
  local command="$1"
  local status json_file scope_suffix icon label verdict count baseline

  verdict="$(differential_verdict "${command}" 2>/dev/null || true)"
  if [ -n "${verdict}" ]; then
    status="$(printf '%s' "${verdict}" | jq -r '.status')"
    count="$(printf '%s' "${verdict}" | jq -r '.new_findings // "unknown"')"
    baseline="$(printf '%s' "${verdict}" | jq -r '.baseline_findings // "unknown"')"
    icon="$(status_icon "${status}")"
    if { [ "${status}" = pass ] || [ "${status}" = baseline_red ]; } && [ "${count}" = 0 ]; then
      SECTION_BODY+=":white_check_mark: **${command}** — no new findings"$'\n\n'
      return 0
    else
      SECTION_BODY+="${icon} **${command}** — $(status_label "${status}") (differential); ${count} new finding(s)"$'\n\n'
    fi
    if [ "${status}" = inconclusive ]; then
      SECTION_BODY+="$(printf '%s' "${verdict}" | jq -r '.reason // "Differential evidence is insufficient; inspect the gate log for the producer diagnostic."' | python3 -c 'import sys; print(sys.stdin.read().replace("@", "@\u200b"))')"$'\n\n'
    fi
    if [ "$(quality_base_command "${command}")" = test ]; then
      append_differential_failed_tests "${verdict}"
    fi
    if [ "${baseline}" != unknown ] && [ "${baseline}" != 0 ]; then
      SECTION_BODY+="<details><summary>Baseline: ${baseline} pre-existing finding(s)</summary>"$'\n\n'
      SECTION_BODY+="Baseline debt is not attributed to this PR."$'\n\n</details>\n\n'
    fi
    return 0
  fi

  status="$(command_status "${command}")"
  icon="$(status_icon "${status}")"
  label="$(status_label "${status}")"
  json_file="$(summary_json_for_command "${command}")"
  scope_suffix="$(scope_suffix_for_command "${command}")"

  SECTION_BODY+="${icon} **${command}** — ${label}"$'\n'

  if [ "${status}" = "not_run" ]; then
    SECTION_BODY+="> Setup did not complete, so this command was not executed."$'\n\n'
    return 0
  elif [ -n "${json_file}" ] && [ -f "${json_file}" ]; then
    append_command_details "${command}" "${json_file}"
    append_json_hints "${json_file}"
  else
    SECTION_BODY+="> :warning: Structured output for \`${command}\` was not found. Check the action logs for details."$'\n'
  fi

  if [ "${status}" = "timeout" ]; then
    append_timeout_triage "${command}" "${json_file}"
  fi

  case "${command}" in
    lint|test|build)
      SECTION_BODY+="> Deep dive: homeboy review ${command} ${COMP_ID}${scope_suffix}"$'\n\n'
      ;;
    *)
      SECTION_BODY+="> Deep dive: homeboy ${command} ${COMP_ID}${scope_suffix}"$'\n\n'
      ;;
  esac
}

append_split_command_sections() {
  local selected command

  IFS=',' read -ra selected <<< "${COMMANDS:-}"
  for command in "${selected[@]}"; do
    command="$(echo "${command}" | xargs)"
    [ -n "${command}" ] || continue
    append_split_command_section "${command}"
  done
}

append_observation_artifact_guidance() {
  local ci_artifact="${HOMEBOY_CI_RESULTS_ARTIFACT:-}"
  local observation_artifact="${HOMEBOY_OBSERVATIONS_ARTIFACT:-}"
  local run_url="${GITHUB_RUN_URL:-}"

  [ -n "${ci_artifact}${observation_artifact}" ] || return 0

  SECTION_BODY+="<details><summary>Artifacts and drill-down</summary>"$'\n\n'

  if [ -n "${ci_artifact}" ]; then
    SECTION_BODY+="- CI results artifact: \`${ci_artifact}\` contains immediate command JSON for this action invocation."$'\n'
  fi

  if [ -n "${observation_artifact}" ]; then
    SECTION_BODY+="- Observation artifact: \`${observation_artifact}\` contains exported Homeboy run history for deeper queries."$'\n'
    SECTION_BODY+="- Drill-down: download the observation artifact, then run \`homeboy runs import <dir>\`, \`homeboy runs list\`, and \`homeboy runs findings <run-id>\`."$'\n'
  fi

  if [ -n "${run_url}" ]; then
    SECTION_BODY+="- Artifacts are attached to the workflow run: ${run_url}"$'\n'
  fi

  SECTION_BODY+=$'\n</details>\n\n'
}

build_section_body() {
  SECTION_BODY="### ${SECTION_TITLE}"$'\n\n'
  append_binary_source_warning
  local setup_file="${HOMEBOY_SETUP_RESULT_FILE:-${OUTPUT_DIR:+${OUTPUT_DIR}/setup.json}}"
  if [ -n "${setup_file}" ] && [ -f "${setup_file}" ] && jq -e '.schema == "homeboy/action-setup-result/v1" and (.status == "failed" or .status == "timeout")' "${setup_file}" >/dev/null 2>&1; then
    SECTION_BODY+="$(jq -r '"`:x:` **Setup failed - " + .owner + "**\n\n- Step: `" + .step + "`\n- Diagnostic: " + (if .diagnostic == "" then "Inspect the retained setup log." else .diagnostic end) + "\n- Replay: `" + .replay_command + "`\n"' "${setup_file}")"$'\n'
  fi
  append_split_command_sections
  append_observation_artifact_guidance
}

# Build the shared tooling footer written at the bottom of every Homeboy Results
# comment. The footer is handed to Homeboy core with `git pr comment
# --footer-file`, so section merging, idempotency, and footer placement stay in
# the core PR-comment surface.
#
# Writes to stdout so the caller can redirect to a tmp file.
build_tooling_footer() {
  local cli_version="${HOMEBOY_CLI_VERSION:-unknown}"
  local extension_id="${HOMEBOY_EXTENSION_ID:-auto}"
  local extension_source="${HOMEBOY_EXTENSION_SOURCE:-auto}"
  local extension_revision="${HOMEBOY_EXTENSION_REVISION:-unknown}"
  local action_repository="${HOMEBOY_ACTION_REPOSITORY:-unknown}"
  local action_ref="${HOMEBOY_ACTION_REF:-unknown}"

  printf '<details><summary>Tooling versions</summary>\n\n'
  printf '%s\n' "- Homeboy CLI: \`${cli_version}\`"
  printf '%s\n' "- Extension: \`${extension_id}\` from \`${extension_source}\`"
  printf '%s\n' "- Extension revision: \`${extension_revision}\`"
  printf '%s\n' "- Action: \`${action_repository}@${action_ref}\`"
  printf '\n</details>\n\n'
}
