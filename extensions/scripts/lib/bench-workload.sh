#!/usr/bin/env bash
# Publish the measurement producer's output as a workload envelope. The
# producer file is private to this invocation, not a persisted run format.
set -euo pipefail
runner="$1"
shift
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT
export HOMEBOY_BENCH_RESULTS_FILE="$scratch/measurements.json"
export HOMEBOY_BENCH_LIST_ONLY="${HOMEBOY_WORKLOAD_LIST_ONLY:-0}"
export HOMEBOY_BENCH_SCENARIOS="${HOMEBOY_WORKLOAD_ID:-}"
export HOMEBOY_BENCH_EXTRA_WORKLOADS="${HOMEBOY_WORKLOAD_EXTRA_PATHS:-}"
export HOMEBOY_BENCH_RESULTS_ARTIFACT_DIR="${HOMEBOY_WORKLOAD_ARTIFACT_DIR:-$scratch}"
export HOMEBOY_BENCH_ARTIFACTS_DIR="$HOMEBOY_BENCH_RESULTS_ARTIFACT_DIR"
# Bench controls are workload settings (`--setting iterations=N`). This adapter
# is the only place they become producer env; an unset setting leaves the
# producer's own default in force.
# shellcheck source=/dev/null
source "${HOMEBOY_RUNTIME_SETTINGS_HELPER:?bench workloads declare the runtime-settings helper}"
bench_setting_env() {
    local value
    value="$(homeboy_setting "$1")"
    if [ -n "$value" ]; then export "$2=$value"; else unset "$2"; fi
}
bench_setting_env iterations HOMEBOY_BENCH_ITERATIONS
bench_setting_env warmup HOMEBOY_BENCH_WARMUP_ITERATIONS
bench_setting_env shared_state HOMEBOY_BENCH_SHARED_STATE
HOMEBOY_BENCH_PROGRESS="$(homeboy_setting_bool progress false)"
export HOMEBOY_BENCH_PROGRESS
HOMEBOY_BENCH_ARGS_JSON="$(jq -cn '$ARGS.positional' --args -- "$@")"
export HOMEBOY_BENCH_ARGS_JSON
status=0
bash "$runner" "$@" || status=$?
if [ ! -s "$HOMEBOY_BENCH_RESULTS_FILE" ]; then
    echo 'Benchmark producer did not write measurements' >&2
    exit 1
fi
if [ "$HOMEBOY_BENCH_LIST_ONLY" = 1 ]; then
    jq '{workloads: [.scenarios[] | {id}]}' "$HOMEBOY_BENCH_RESULTS_FILE" > "$HOMEBOY_WORKLOAD_RESULTS_FILE"
else
    jq --arg kind "$HOMEBOY_WORKLOAD_KIND" --arg selected "${HOMEBOY_WORKLOAD_ID:-}" \
       --arg dir "$HOMEBOY_BENCH_RESULTS_ARTIFACT_DIR/" --argjson exit "$status" '
        . as $data | [.scenarios[] | select($selected == "" or .id == $selected)] as $cases
        | (if $exit == 0 and ($cases | length) > 0 then "pass" else "fail" end) as $status
        | {schema: "homeboy/workload-result/v1", kind: $kind, status: $status,
           cases: [$cases[] | {case_id: .id, status: $status}],
           metrics: ([$cases[] | .id as $id | .metrics | to_entries[]
                      | select(.value | type == "number") | .key = ($id + "/" + .key)] | from_entries),
           artifacts: ([ $data | .. | objects | .path? | strings
                        | select(startswith($dir)) | ltrimstr($dir) ] | unique
                        | map({name: ., path: .})),
           payload: ($data | .scenarios = $cases)}
        | if $selected == "" then . else .workload_id = $selected end
    ' "$HOMEBOY_BENCH_RESULTS_FILE" > "$HOMEBOY_WORKLOAD_RESULTS_FILE"
fi
exit "$status"
