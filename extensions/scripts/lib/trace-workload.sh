#!/usr/bin/env bash
# Publish a trace runner's output as a workload envelope. The runner keeps its
# own `HOMEBOY_TRACE_*` contract; this adapter maps the generic
# `HOMEBOY_WORKLOAD_*` env onto it and converts the trace results (or the
# scenario inventory in list mode) into `homeboy/workload-result/v1`.
set -euo pipefail
runner="$1"
shift
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT
export HOMEBOY_TRACE_RESULTS_FILE="$scratch/trace-results.json"
export HOMEBOY_TRACE_LIST_ONLY="${HOMEBOY_WORKLOAD_LIST_ONLY:-0}"
export HOMEBOY_TRACE_SCENARIO="${HOMEBOY_WORKLOAD_ID:-}"
export HOMEBOY_TRACE_EXTRA_WORKLOADS="${HOMEBOY_WORKLOAD_EXTRA_PATHS:-}"
export HOMEBOY_TRACE_ARTIFACT_DIR="${HOMEBOY_WORKLOAD_ARTIFACT_DIR:-$scratch/artifacts}"
mkdir -p "$HOMEBOY_TRACE_ARTIFACT_DIR"
status=0
if [ "$HOMEBOY_TRACE_LIST_ONLY" = 1 ]; then
    # Runners may print the scenario inventory instead of writing the file.
    bash "$runner" "$@" > "$scratch/list-stdout.json" || status=$?
    if [ ! -s "$HOMEBOY_TRACE_RESULTS_FILE" ] && jq -e . "$scratch/list-stdout.json" >/dev/null 2>&1; then
        cp "$scratch/list-stdout.json" "$HOMEBOY_TRACE_RESULTS_FILE"
    fi
else
    bash "$runner" "$@" || status=$?
fi
if [ ! -s "$HOMEBOY_TRACE_RESULTS_FILE" ]; then
    echo 'Trace runner did not write results' >&2
    exit 1
fi
if [ "$HOMEBOY_TRACE_LIST_ONLY" = 1 ]; then
    jq '{workloads: [.scenarios[]? | {id} + (if .summary then {description: .summary} else {} end)]}' \
        "$HOMEBOY_TRACE_RESULTS_FILE" > "$HOMEBOY_WORKLOAD_RESULTS_FILE"
    exit "$status"
fi
artifacts="$(cd "$HOMEBOY_TRACE_ARTIFACT_DIR" && find . -type f | sed 's|^\./||' | sort \
    | jq -R . | jq -s 'map({name: ., path: .})')"
jq --arg kind "$HOMEBOY_WORKLOAD_KIND" --argjson exit "$status" --argjson artifacts "$artifacts" '
    (.status // "error") as $trace_status
    | (if $exit != 0 and $trace_status == "pass" then "error" else $trace_status end) as $status
    | {schema: "homeboy/workload-result/v1", kind: $kind, status: $status,
       workload_id: .scenario_id,
       cases: [{case_id: .scenario_id, status: $status}],
       metrics: (((.metrics // {}) | with_entries(select(.value | type == "number")))
                 + ([.span_results[]? | select(.duration_ms | type == "number")
                     | {key: ("span/" + .id + "/duration_ms"), value: .duration_ms}] | from_entries)),
       artifacts: $artifacts,
       payload: .}
' "$HOMEBOY_TRACE_RESULTS_FILE" > "$HOMEBOY_WORKLOAD_RESULTS_FILE"
exit "$status"
