#!/usr/bin/env bash
set -euo pipefail

# Rust test runner for homeboy review test.
#
# Runs cargo test with standard homeboy extension env vars:
#   HOMEBOY_EXTENSION_PATH  — path to this extension
#   HOMEBOY_COMPONENT_PATH  — path to the Rust project
#   HOMEBOY_SKIP_LINT       — if "1", skip the pre-test lint step
#   HOMEBOY_STEP            — comma-separated steps to run (lint, test)
#   HOMEBOY_SKIP            — comma-separated steps to skip
#   HOMEBOY_DEBUG           — if "1", show debug output
#
# Passthrough args after -- are forwarded to cargo test. The exact replay
# sentinel is intentionally rejected by older adapters rather than letting
# them ignore the selection environment and run the whole suite.
if [ "${1:-}" = "--homeboy-review-exact-replay" ]; then
    if [ -z "${HOMEBOY_REVIEW_EXACT_TEST_IDS:-}" ]; then
        echo "Missing exact review test selection." >&2
        exit 2
    fi
    shift
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHARED_LIB_DIR="${HOMEBOY_SHARED_LIB_DIR:-}"
if [ -z "$SHARED_LIB_DIR" ] && [ -n "${HOMEBOY_EXTENSION_PATH:-}" ] && [ -d "${HOMEBOY_EXTENSION_PATH}/../scripts/lib" ]; then
    SHARED_LIB_DIR="$(cd "${HOMEBOY_EXTENSION_PATH}/../scripts/lib" && pwd)"
fi
SHARED_LIB_DIR="${SHARED_LIB_DIR:-$(cd "${SCRIPT_DIR}/../../scripts/lib" && pwd)}"
# shellcheck source=/dev/null
source "${SHARED_LIB_DIR}/runner-harness.sh"
homeboy_runner_harness_load_adapter test-failures-adapter
homeboy_runner_harness_init --steps --failure-trap --sidecar-writer
SETTINGS_HELPER="$(homeboy_runner_harness_resolve_helper HOMEBOY_RUNTIME_SETTINGS_HELPER settings.sh)" || exit 1
# shellcheck source=/dev/null
homeboy_runner_harness_source_command_capture
# shellcheck source=/dev/null
source "${SETTINGS_HELPER}"

WRITE_TEST_RESULTS_HELPER="${HOMEBOY_RUNTIME_WRITE_TEST_RESULTS:-}"
if [ -n "$WRITE_TEST_RESULTS_HELPER" ] && [ -f "$WRITE_TEST_RESULTS_HELPER" ]; then
    # shellcheck source=/dev/null
    source "$WRITE_TEST_RESULTS_HELPER"
fi

rust_test_runner() {
    case "${HOMEBOY_RUST_TEST_RUNNER:-$(homeboy_setting rust_test_runner '.rust_test_runner // .test_runner' cargo)}" in
        nextest|cargo-nextest|cargo_nextest)
            printf 'nextest'
            ;;
        *)
            printf 'cargo'
            ;;
    esac
}

rust_nextest_fallback_enabled() {
    if [ -n "${HOMEBOY_RUST_NEXTEST_FALLBACK:-}" ]; then
        case "${HOMEBOY_RUST_NEXTEST_FALLBACK}" in
            1|true|TRUE|yes|YES|on|ON) return 0 ;;
            *) return 1 ;;
        esac
    fi

    [ "$(homeboy_setting_bool rust_nextest_fallback true '.rust_nextest_fallback // .nextest_fallback')" = "true" ]
}

# Whether an unsharded nextest run is measured.
#
# This does NOT decide cargo vs nextest. `rust_test_runner` still does, and it
# still defaults to cargo, so no existing component silently changes runner.
# This only decides whether a run that ALREADY selected nextest gets counted.
#
# It defaults on because the status quo it replaces is worse than either
# alternative: nextest emits no `test result:` lines, so the cargo-test adapter
# in parse-test-results.sh matched nothing and an unsharded nextest run produced
# no Homeboy test result at all. Turning this on for those components is purely
# additive. The knob exists as an escape hatch if a future nextest release
# changes its libtest-json projection.
rust_nextest_measured_counts_enabled() {
    if [ -n "${HOMEBOY_RUST_NEXTEST_MEASURED_COUNTS:-}" ]; then
        case "${HOMEBOY_RUST_NEXTEST_MEASURED_COUNTS}" in
            1|true|TRUE|yes|YES|on|ON) return 0 ;;
            *) return 1 ;;
        esac
    fi

    [ "$(homeboy_setting_bool rust_nextest_measured_counts true '.rust_nextest_measured_counts')" = "true" ]
}

rust_cargo_test_threads() {
    local value
    value="${HOMEBOY_RUST_CARGO_TEST_THREADS:-$(homeboy_setting rust_cargo_test_threads '.rust_cargo_test_threads // .cargo_test_threads' '')}"
    case "$value" in
        ''|0) return 1 ;;
        *[!0-9]*) return 1 ;;
        *) printf '%s' "$value" ;;
    esac
}

# Shard replay parallelism.
#
# The `--test-threads 1` here was hard-coded and did NOT come from the
# `rust_cargo_test_threads` setting, whose own default is 0 (nextest's default
# parallelism). So the setting said "parallel" while shard replay ran serial
# regardless, and nothing could change it without editing this file.
#
# Serializing test FUNCTIONS also does not buy what it looks like it buys.
# homeboy-core/src/test_support.rs documents the outcome directly: the HOME
# repoint "is held for this guard's entire lifetime, but that only serializes
# writers. Readers never take it -- including worker threads a test spawns inside
# itself, which is why running the suite with --test-threads=1 did not stop the
# failures". The hazard was fixed properly instead, by a process-local
# `set_home_root_override` read under a mutex (Extra-Chill/homeboy#7505, #11266),
# and nextest already runs every test in its own process.
#
# This makes the value configurable and keeps 1 as the shard default, so nothing
# changes until a caller asks. See Extra-Chill/homeboy#11751 W1-9.
rust_nextest_shard_threads() {
    local value
    value="${HOMEBOY_RUST_NEXTEST_SHARD_THREADS:-$(homeboy_setting rust_nextest_shard_threads '.rust_nextest_shard_threads' '')}"
    if [ -z "$value" ]; then
        value="$(rust_cargo_test_threads || true)"
    fi
    case "$value" in
        '') printf '1' ;;
        *[!0-9]*) printf '1' ;;
        0) printf 'num-cpus' ;;
        *) printf '%s' "$value" ;;
    esac
}

rust_test_scope_json() {
    python3 - "${HOMEBOY_TEST_SCOPE_KIND:-workspace}" "${HOMEBOY_TEST_SCOPE_MESSAGE:-}" "${HOMEBOY_TEST_RUNNER_ARGS:-}" <<'PY'
import json
import sys

kind, message, runner_args_raw = sys.argv[1:]
args = [line for line in runner_args_raw.splitlines() if line]
if not kind or kind == "full":
    kind = "workspace"

print(json.dumps({
    "kind": kind,
    "reason": message,
    "args": args,
}))
PY
}

rust_append_scope_args() {
    local scope_json="$1"
    while IFS= read -r scope_arg; do
        [ -n "$scope_arg" ] || continue
        TEST_ARGS+=("$scope_arg")
    done < <(printf '%s' "$scope_json" | jq -r '.args[]?')
}

rust_nextest_args_from_cargo_args() {
    local saw_separator=0
    for scope_arg in "${TEST_ARGS[@]:3}"; do
        if [ "$scope_arg" = "--" ]; then
            saw_separator=1
            continue
        fi
        NEXTEST_ARGS+=("$scope_arg")
    done
    [ "$saw_separator" -eq 0 ] || return 0
}

rust_emit_test_plan() {
    local runner="$1"
    local runner_command="$2"
    local scope_json="$3"
    local status="$4"
    local exit_code="${5:-0}"
    local plan_tmp

    if ! type homeboy_merge_annotations >/dev/null 2>&1; then
        return 0
    fi

    plan_tmp="$(mktemp)"
    python3 - "$runner" "$runner_command" "$scope_json" "$status" "$exit_code" "$plan_tmp" <<'PY'
import json
import sys

runner, command, scope_raw, status, exit_code, target = sys.argv[1:]
try:
    scope = json.loads(scope_raw)
except json.JSONDecodeError:
    scope = {"kind": "workspace", "reason": "Scope metadata was not available.", "args": []}

record = {
    "type": "rust-test-command",
    "runner": runner,
    "command": command,
    "scope": scope.get("kind") or "workspace",
    "scope_reason": scope.get("reason") or "",
    "args": scope.get("args") or [],
    "status": status,
    "exit_code": int(exit_code or 0),
}

with open(target, "w", encoding="utf-8") as handle:
    json.dump([record], handle, indent=2)
    handle.write("\n")
PY
    homeboy_merge_annotations rust-test-plan "$plan_tmp" || true
    rm -f "$plan_tmp"
}

rust_emit_shard_result() {
    local status="$1" total="$2" executed="$3" passed="$4" failed="$5" skipped="$6" duration_ms="$7"
    local result_tmp
    if type homeboy_write_test_results >/dev/null 2>&1; then
        homeboy_write_test_results "$executed" "$passed" "$failed" "$skipped" "rust-shard"
    fi
    type homeboy_merge_annotations >/dev/null 2>&1 || return 0
    result_tmp="$(mktemp)"
    python3 - "$status" "$total" "$executed" "$passed" "$failed" "$skipped" "$duration_ms" "$result_tmp" <<'PY'
import json
import sys
status, total, executed, passed, failed, skipped, duration, target = sys.argv[1:]
with open(target, "w", encoding="utf-8") as handle:
    json.dump([{"type": "rust-test-shard", "status": status, "total": int(total), "executed": int(executed), "passed": int(passed), "failed": int(failed), "skipped": int(skipped), "duration_ms": int(duration)}], handle)
    handle.write("\n")
PY
    homeboy_merge_annotations rust-test-shard "$result_tmp" || true
    rm -f "$result_tmp"
}

# Persist shard progress after each batch so a shard that never reaches a
# terminal emit still leaves structured counts behind.
#
# The shard's completeness invariant (executed vs total, below) and the
# per-batch membership check in `rust_nextest_counts` both live on the happy
# path. When the wall-clock test budget expires, the supervisor destroys this
# process tree mid-loop and neither ever runs, so the shard dies having emitted
# no result at all -- and the only surviving evidence is the per-test events
# already streamed, which read exactly like an ordinary test failure. A shard
# truncated at 21% of its plan is indistinguishable from one that simply had
# failing tests (#12219).
#
# A signal trap cannot cover this: the observed containment sequence sends
# SIGTERM and SIGKILL in the same millisecond, so there is no window in which a
# handler is guaranteed to run. A checkpoint written after each completed batch
# survives regardless of how the shard dies, and the terminal emit overwrites it
# with the real outcome whenever the shard does finish.
rust_checkpoint_shard_progress() {
    local executed="$1" passed="$2" failed="$3" skipped="$4"
    type homeboy_write_test_results >/dev/null 2>&1 || return 0
    homeboy_write_test_results "$executed" "$passed" "$failed" "$skipped" "rust-shard"
}

rust_shard_cargo_counts() {
    python3 - "$1" <<'PY'
import re
import sys

passed = failed = skipped = 0
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    if not line.startswith("test result:"):
        continue
    for name, target in (("passed", "passed"), ("failed", "failed"), ("ignored", "skipped")):
        match = re.search(rf"(\d+) {name}", line)
        if match:
            if target == "passed": passed += int(match.group(1))
            elif target == "failed": failed += int(match.group(1))
            else: skipped += int(match.group(1))
print(f"{passed}\t{failed}\t{skipped}")
PY
}

rust_nextest_filter() {
    python3 - "$1" <<'PY'
import json
import sys

def escape(value):
    if not isinstance(value, str) or not value:
        raise SystemExit("Rust test shard error: nextest filter identity contains an empty or non-string value")
    escaped = []
    for character in value:
        if character == "\\": escaped.append("\\\\")
        elif character == ")": escaped.append("\\)")
        elif character == ",": escaped.append("\\,")
        elif character == "\n": escaped.append("\\n")
        elif character == "\r": escaped.append("\\r")
        elif character == "\t": escaped.append("\\t")
        elif ord(character) < 32 or ord(character) == 127:
            raise SystemExit("Rust test shard error: nextest filter identity contains a control character")
        else: escaped.append(character)
    return "".join(escaped)

selected = json.load(open(sys.argv[1], encoding="utf-8"))["selected"]
terms = []
for item in selected:
    package, kind, target, name = (escape(item.get(key)) for key in ("package", "target_kind", "target", "name"))
    terms.append(f"package(={package}) and kind(={kind}) and binary(={target}) and test(={name})")
if not terms:
    raise SystemExit("Rust test shard error: nextest filter cannot represent an empty selection")
print(" + ".join(terms))
PY
}

rust_nextest_filter_max_bytes() {
    local configured value
    configured="${HOMEBOY_RUST_NEXTEST_FILTER_MAX_BYTES:-$(homeboy_setting rust_nextest_filter_max_bytes '.rust_nextest_filter_max_bytes' 65536)}"
    case "$configured" in
        ''|0|*[!0-9]*)
            echo "Error: HOMEBOY_RUST_NEXTEST_FILTER_MAX_BYTES must be a positive integer." >&2
            return 1
            ;;
    esac
    value="$(python3 - "$configured" <<'PY'
import os
import subprocess
import sys

configured = int(sys.argv[1])
try:
    arg_max = int(subprocess.check_output(["getconf", "ARG_MAX"], text=True).strip())
except (OSError, subprocess.CalledProcessError, ValueError):
    # This fallback remains below common POSIX ARG_MAX values when getconf is
    # unavailable, so a runner never relies on an optimistic platform guess.
    arg_max = 131072

environment_bytes = sum(len(key.encode()) + len(value.encode()) + 2 for key, value in os.environ.items())
pointer_bytes = (len(os.environ) + 32) * 8
fixed_argv_bytes = 16384
safety_bytes = 65536
per_argument_ceiling = 65536
safe_max = min(per_argument_ceiling, arg_max - environment_bytes - pointer_bytes - fixed_argv_bytes - safety_bytes)
if safe_max <= 0:
    raise SystemExit(
        f"Rust test shard error: no safe nextest filter payload remains "
        f"(ARG_MAX={arg_max}, environment_bytes={environment_bytes})"
    )
if configured > safe_max:
    print(f"{safe_max}|{configured}|{arg_max}|{environment_bytes}")
else:
    print(f"{configured}||{arg_max}|{environment_bytes}")
PY
)" || return 1
    IFS='|' read -r value clamped_from arg_max environment_bytes <<< "$value"
    if [ -n "$clamped_from" ]; then
        echo "Rust nextest filter limit clamped from ${clamped_from} to ${value} bytes (ARG_MAX=${arg_max}, environment_bytes=${environment_bytes})." >&2
    fi
    case "$value" in
        ''|0|*[!0-9]*)
            echo "Error: no safe nextest filter payload remains." >&2
            return 1
            ;;
        *) printf '%s' "$value" ;;
    esac
}

rust_nextest_batches() {
    local shard_file="$1" max_bytes="$2" batch_dir="$3"
    python3 - "$shard_file" "$max_bytes" "$batch_dir" <<'PY'
import json
import pathlib
import sys

shard_path, max_bytes_raw, batch_dir = sys.argv[1:]
max_bytes = int(max_bytes_raw)
shard = json.load(open(shard_path, encoding="utf-8"))
batches = []
current = []
current_size = 0

def term(item):
    def escape(value):
        if not isinstance(value, str) or not value:
            raise SystemExit("Rust test shard error: nextest filter identity contains an empty or non-string value")
        escaped = []
        for character in value:
            if character == "\\": escaped.append("\\\\")
            elif character == ")": escaped.append("\\)")
            elif character == ",": escaped.append("\\,")
            elif character in "\n\r\t" or ord(character) < 32 or ord(character) == 127:
                raise SystemExit("Rust test shard error: nextest filter identity contains a control character")
            else: escaped.append(character)
        return "".join(escaped)
    package, kind, target, name = (escape(item.get(key)) for key in ("package", "target_kind", "target", "name"))
    return f"package(={package}) and kind(={kind}) and binary(={target}) and test(={name})"

for item in shard["selected"]:
    item_term = term(item)
    item_size = len(item_term.encode("utf-8"))
    if item_size > max_bytes:
        raise SystemExit(f"Rust test shard error: nextest identity exceeds filter byte limit ({item['id']!r}: {item_size} > {max_bytes})")
    added_size = item_size if not current else item_size + 3
    if current and current_size + added_size > max_bytes:
        batches.append(current)
        current = []
        current_size = 0
    current.append(item)
    current_size += item_size if current_size == 0 else added_size
if current:
    batches.append(current)
if not batches or any(not batch for batch in batches):
    raise SystemExit("Rust test shard error: nextest batching produced an empty batch")

target_dir = pathlib.Path(batch_dir)
for index, batch in enumerate(batches):
    target = dict(shard, selected=batch)
    filter_bytes = len(" + ".join(term(item) for item in batch).encode("utf-8"))
    if filter_bytes > max_bytes:
        raise SystemExit("Rust test shard error: nextest batch exceeds filter byte limit")
    path = target_dir / f"{index:06d}.json"
    path.write_text(json.dumps(target, separators=(",", ":")), encoding="utf-8")
    print(path)
PY
}

rust_validate_nextest_batches() {
    local shard_file="$1" batch_dir="$2"
    python3 - "$shard_file" "$batch_dir" <<'PY'
import json
import pathlib
import sys

expected = [item["id"] for item in json.load(open(sys.argv[1], encoding="utf-8"))["selected"]]
actual = []
for path in sorted(pathlib.Path(sys.argv[2]).glob("*.json")):
    batch = json.load(open(path, encoding="utf-8"))["selected"]
    if not batch:
        raise SystemExit(f"Rust test shard error: nextest batch is empty: {path.name}")
    actual.extend(item["id"] for item in batch)
if len(actual) != len(set(actual)):
    raise SystemExit("Rust test shard error: nextest batches contain duplicate identities")
if set(actual) != set(expected) or len(actual) != len(expected):
    missing = sorted(set(expected) - set(actual))
    extra = sorted(set(actual) - set(expected))
    raise SystemExit(f"Rust test shard error: nextest batch membership mismatch (missing={missing[:1]}, extra={extra[:1]})")
if actual != expected:
    raise SystemExit("Rust test shard error: nextest batches do not preserve manifest ordering")
PY
}

rust_nextest_execution_data() {
    python3 - "$1" "$2" <<'PY'
import json
import sys

source, target = sys.argv[1:]
data = json.load(open(source, encoding="utf-8"))
data["selected"] = [item for item in data["selected"] if item.get("expected_outcome", "executed") == "executed"]
json.dump(data, open(target, "w"), separators=(",", ":"))
PY
}

rust_validate_nextest_membership() {
    local list_file="$1" shard_file="$2"
    python3 - "$list_file" "$shard_file" <<'PY'
import json
import sys

listed = json.load(open(sys.argv[1], encoding="utf-8"))
expected = [item["id"] for item in json.load(open(sys.argv[2], encoding="utf-8"))["selected"]]
if len(expected) != len(set(expected)):
    raise SystemExit("Rust test shard error: nextest preflight contains duplicate planned identities")
actual = []
for suite in listed.get("rust-suites", {}).values():
    if not all(isinstance(suite.get(key), str) and suite[key] for key in ("package-name", "kind", "binary-name")):
        raise SystemExit("Rust test shard error: nextest preflight emitted a malformed suite identity")
    for name, testcase in suite.get("testcases", {}).items():
        if not isinstance(name, str) or not isinstance(testcase, dict):
            raise SystemExit("Rust test shard error: nextest preflight emitted a malformed testcase identity")
        if testcase.get("filter-match", {}).get("status") == "matches":
            actual.append(f'{suite["package-name"]}::{suite["kind"]}::{suite["binary-name"]}::{name}')
if len(actual) != len(set(actual)):
    raise SystemExit("Rust test shard error: nextest preflight emitted duplicate runnable identities")
if set(actual) != set(expected):
    missing = sorted(set(expected) - set(actual))
    extra = sorted(set(actual) - set(expected))
    raise SystemExit(f"Rust test shard error: nextest exact filter membership mismatch (missing={missing[:1]}, extra={extra[:1]})")
PY
}

rust_capture_stdout() {
    local stdout_file="$1"
    shift
    "$@" > "$stdout_file"
}

# The host capture may retain only a bounded command-log tail. Tee nextest's
# machine events before that boundary so an early failure remains diagnosable.
rust_capture_nextest_events() {
    local events_file="$1"
    shift
    rm -f "${events_file}.complete"
    local -a pipe_status
    if "$@" 2>&1 | tee "$events_file"; then
        pipe_status=("${PIPESTATUS[@]}")
    else
        pipe_status=("${PIPESTATUS[@]}")
    fi
    local child_exit="${pipe_status[0]}" tee_exit="${pipe_status[1]}"
    if [ "$tee_exit" -eq 0 ] && ! : > "${events_file}.complete"; then
        tee_exit=1
    fi
    if [ "$tee_exit" -ne 0 ]; then
        echo "Rust nextest event capture failed; event evidence is incomplete." >&2
    fi
    # Preserve a real child failure when both the child and tee fail. Otherwise,
    # a capture failure must itself make the run fail rather than bless partial
    # evidence as a successful test run.
    [ "$child_exit" -ne 0 ] && return "$child_exit"
    return "$tee_exit"
}

rust_nextest_counts() {
    python3 - "${EXTENSION_PATH}/scripts" "$1" "$2" "$3" "$4" <<'PY'
import json
import sys

sys.path.insert(0, sys.argv[1])

from nextest_events_lib import (
    FAILED_STATUSES,
    PASSED_STATUSES,
    SKIPPED_STATUSES,
    TERMINAL_STATUSES,
    failure_context,
    read_test_events,
    retry_base_identity,
)
from rust_test_identity import canonical_test_id

expected = json.load(open(sys.argv[3], encoding="utf-8"))["selected"]
failed_names_file = sys.argv[4]
failure_context_file = sys.argv[5]

def planned_identity(item):
    values = (item.get("package"), item.get("target_kind"), item.get("target"), item.get("name"))
    if not all(isinstance(value, str) and value for value in values):
        raise SystemExit("Rust test shard error: shard manifest contains a malformed planned nextest identity")
    return values

def planned_outcome(item):
    outcome = item.get("expected_outcome", "executed")
    if outcome not in {"executed", "skipped"}:
        raise SystemExit("Rust test shard error: shard manifest contains an invalid planned nextest outcome")
    return outcome

planned_by_emitted = {}
expected_identities = set()
expected_skipped = set()
for item in expected:
    planned = planned_identity(item)
    package, target_kind, target, test = planned
    if planned in expected_identities:
        raise SystemExit(f"Rust test shard error: shard manifest contains a duplicate planned nextest identity: {package}::{target_kind}::{target}::{test}")
    expected_identities.add(planned)
    if planned_outcome(item) == "skipped":
        expected_skipped.add(planned)
    emitted = package, target, test
    if emitted in planned_by_emitted:
        raise SystemExit(f"Rust test shard error: nextest output identity is ambiguous: {package}::{target}${test}")
    planned_by_emitted[emitted] = planned

outcomes = {}
contexts = {}
for name, emitted, status, event in read_test_events(sys.argv[2]):
    if emitted is None:
        # Child processes inherit libtest JSON. Scheduler preflight, not their
        # diagnostics, is the authority for shard membership.
        continue
    exact = planned_by_emitted.get(emitted)
    retry_base = retry_base_identity(emitted)
    if exact:
        normalized = planned_by_emitted.get(retry_base) if retry_base != "invalid" and retry_base else None
        if normalized:
            raise SystemExit(f"Rust test shard error: nextest retry suffix is ambiguous between planned identities: {name}")
        planned = exact
    elif retry_base == "invalid":
        base = emitted[0], emitted[1], emitted[2].rpartition("#")[0]
        if base in planned_by_emitted:
            raise SystemExit(f"Rust test shard error: nextest emitted a malformed retry suffix: {name}")
        continue
    else:
        planned = planned_by_emitted.get(retry_base) if retry_base else None
    if not planned:
        continue
    if status not in TERMINAL_STATUSES:
        continue
    if planned in outcomes:
        raise SystemExit(f"Rust test shard error: nextest emitted an unexpected or duplicate test identity: {name}")
    outcomes[planned] = status
    if status in FAILED_STATUSES:
        contexts[planned] = failure_context(event)
    else:
        contexts.pop(planned, None)
missing = expected_identities - outcomes.keys()
unexpected_missing = missing - expected_skipped
if unexpected_missing:
    raise SystemExit(f"Rust test shard error: nextest executed membership does not match the shard manifest (missing={sorted(unexpected_missing)[:1]})")
# Nextest intentionally omits ignored tests from its default event stream.
# Their listed disposition is canonical execution policy, not a relaxed match.
passed = sum(status in PASSED_STATUSES for status in outcomes.values())
failed_names = sorted(
    canonical_test_id(package, target_kind, target, test)
    for (package, target_kind, target, test), status in outcomes.items()
    if status in FAILED_STATUSES
)
failed = len(failed_names)
skipped = sum(status in SKIPPED_STATUSES for status in outcomes.values()) + len(missing)
with open(failed_names_file, "w", encoding="utf-8") as handle:
    handle.write("\n".join(failed_names))
    if failed_names:
        handle.write("\n")
with open(failure_context_file, "w", encoding="utf-8") as handle:
    json.dump([
        {"name": canonical_test_id(package, target_kind, target, test), "stdout_excerpt": contexts.get((package, target_kind, target, test), ("", ""))[0], "stderr_excerpt": contexts.get((package, target_kind, target, test), ("", ""))[1]}
        for package, target_kind, target, test in sorted(expected_identities)
        if outcomes.get((package, target_kind, target, test)) in FAILED_STATUSES
    ], handle)
print(f"{passed}\t{failed}\t{skipped}")
PY
}

# Counts for an unsharded nextest run.
#
# The sharded counter above reconciles emitted identities against a planned
# manifest and hard-errors on any mismatch. That is correct for replay and
# impossible here: nothing planned this run, so there is no `selected` list to
# reconcile against. What survives is the event stream itself, which already
# carries every terminal outcome nextest observed. Reading it is the shared half
# (nextest_events_lib); only the reconciliation is dropped.
#
# Prints "total\tpassed\tfailed\tskipped" -- the same tuple the cargo adapter
# emits through parse-test-results.sh -- and writes failed identities one per
# line to the second argument. Runtime events omit target kind, so the caller
# resolves these projections against nextest's structured inventory before
# writing failure evidence.
#
# Returns 1 and prints nothing when the stream carried no terminal test event.
# A compile failure, a crash before the first test, and a filter that matched
# nothing all land there, and all three must reach the caller as "unmeasured"
# rather than as a fabricated zero that would read as a pass.
rust_nextest_unsharded_counts() {
    python3 - "${EXTENSION_PATH}/scripts" "$1" "$2" "$3" <<'PY'
import json
import sys

sys.path.insert(0, sys.argv[1])

from nextest_events_lib import (
    FAILED_STATUSES,
    PASSED_STATUSES,
    SKIPPED_STATUSES,
    TERMINAL_STATUSES,
    failure_context,
    read_test_events,
    retry_base_identity,
)

failed_names_file = sys.argv[3]
failure_context_file = sys.argv[4]

outcomes = {}
contexts = {}
for name, emitted, status, event in read_test_events(sys.argv[2]):
    # An unplanned identity is not evidence of anything wrong here. Child
    # processes inherit libtest JSON, and with no manifest there is nothing to
    # call it a mismatch against -- so it is simply not one of our tests.
    if emitted is None or status not in TERMINAL_STATUSES:
        continue
    # Fold retry attempts onto the identity they retried. nextest appends the
    # decimal attempt only above one, so `t` and `t#2` are one test with one
    # outcome and the final attempt is the one nextest itself reports. Without
    # this a flaky-then-green test would be counted twice, once red.
    base = retry_base_identity(emitted)
    if base is not None and base != "invalid":
        emitted = base
    outcomes[emitted] = status
    if status in FAILED_STATUSES:
        contexts[emitted] = failure_context(event)
    else:
        contexts.pop(emitted, None)

if not outcomes:
    raise SystemExit(1)

failed_names = sorted(
    f"{package}::{target}${test}"
    for (package, target, test), status in outcomes.items()
    if status in FAILED_STATUSES
)
passed = sum(status in PASSED_STATUSES for status in outcomes.values())
# nextest omits tests it never ran from its default event stream, so an
# unsharded skip count reflects the skips nextest actually reported and does not
# reconstruct `#[ignore]` membership the way a shard manifest can.
skipped = sum(status in SKIPPED_STATUSES for status in outcomes.values())
failed = len(failed_names)
with open(failed_names_file, "w", encoding="utf-8") as handle:
    handle.write("\n".join(failed_names))
    if failed_names:
        handle.write("\n")
with open(failure_context_file, "w", encoding="utf-8") as handle:
    json.dump([
        {"name": f"{package}::{target}${test}", "stdout_excerpt": contexts.get((package, target, test), ("", ""))[0], "stderr_excerpt": contexts.get((package, target, test), ("", ""))[1]}
        for package, target, test in sorted(outcomes)
        if outcomes[(package, target, test)] in FAILED_STATUSES
    ], handle)
print(f"{passed + failed + skipped}\t{passed}\t{failed}\t{skipped}")
PY
}

rust_merge_failure_evidence() {
    local failed_names_file="$1" inventory_file="${2:-}" context_file="${3:-}" records_file failures_file canonical_names name record
    homeboy_test_failures_enabled || return 0
    [ -s "$failed_names_file" ] || return 0

    canonical_names="$(mktemp)" || return 1
    if [ -n "$inventory_file" ]; then
        if ! python3 - "${EXTENSION_PATH}/scripts" "$failed_names_file" "$inventory_file" "$canonical_names" "$context_file" <<'PY'
import json
import sys

sys.path.insert(0, sys.argv[1])
from nextest_events_lib import emitted_identity
from rust_test_identity import canonical_test_id

inventory = json.load(open(sys.argv[3], encoding="utf-8"))
tests = inventory.get("inventory", inventory).get("tests", [])
contexts = {item.get("name"): item for item in json.load(open(sys.argv[5], encoding="utf-8"))} if sys.argv[5] else {}
with open(sys.argv[4], "w", encoding="utf-8") as output:
    for raw in open(sys.argv[2], encoding="utf-8"):
        package, target, name = emitted_identity(raw.rstrip("\n"))
        matches = [
            item for item in tests
            if item.get("package") == package
            and item.get("target") == target
            and item.get("name") == name
        ]
        if len(matches) != 1:
            raise SystemExit(
                f"Rust test failure identity is not uniquely present in inventory: {raw.rstrip()!r}"
            )
        item = matches[0]
        canonical = canonical_test_id(package, item["target_kind"], target, name)
        context = contexts.get(raw.rstrip("\n"), {})
        output.write(json.dumps({"name": canonical, "stdout_excerpt": context.get("stdout_excerpt", ""), "stderr_excerpt": context.get("stderr_excerpt", "")}) + "\n")
PY
        then
            rm -f "$canonical_names"
            return 1
        fi
    else
        if ! python3 - "$failed_names_file" "$canonical_names" "$context_file" <<'PY'
import json
import sys

contexts = {item.get("name"): item for item in json.load(open(sys.argv[3], encoding="utf-8"))} if sys.argv[3] else {}
with open(sys.argv[2], "w", encoding="utf-8") as output:
    for raw in open(sys.argv[1], encoding="utf-8"):
        name = raw.rstrip("\n")
        if name:
            context = contexts.get(name, {})
            output.write(json.dumps({"name": name, "stdout_excerpt": context.get("stdout_excerpt", ""), "stderr_excerpt": context.get("stderr_excerpt", "")}) + "\n")
PY
        then
            rm -f "$canonical_names"
            return 1
        fi
    fi

    records_file="$(mktemp)" || return 1
    failures_file="$(mktemp)" || {
        rm -f "$records_file"
        return 1
    }
    while IFS= read -r record; do
        [ -n "$record" ] || continue
        name="$(printf '%s' "$record" | jq -r '.name')"
        record="$(homeboy_test_failure_record_json "rust-test" "$name" "" "" "" "Rust test runner reported failed test: ${name}" "test_failure" "$(printf '%s' "$record" | jq -r '.stdout_excerpt // ""')" "$(printf '%s' "$record" | jq -r '.stderr_excerpt // ""')")"
        printf '%s\n' "$record" >> "$records_file"
    done < "$canonical_names"
    if ! jq -s '.' "$records_file" > "$failures_file"; then
        rm -f "$records_file" "$failures_file"
        rm -f "$canonical_names"
        return 1
    fi
    if homeboy_test_failures_merge_file "$failures_file"; then
        :
    else
        local merge_exit=$?
        rm -f "$records_file" "$failures_file"
        rm -f "$canonical_names"
        return "$merge_exit"
    fi
    rm -f "$records_file" "$failures_file"
    rm -f "$canonical_names"
}

rust_run_test_child() {
    env \
        -u HOMEBOY_RUNTIME_SIDECAR_WRITER \
        -u HOMEBOY_TEST_RESULTS_FILE \
        -u HOMEBOY_TEST_FAILURES_FILE \
        -u HOMEBOY_NO_TESTS_APPLICABLE_FILE \
        -u HOMEBOY_ANNOTATIONS_DIR \
        "$@"
}

rust_nextest_cleanup() {
    local status="${1:-$?}" path
    for path in "${NEXTEST_BATCH_FAILED_NAMES:-}" "${NEXTEST_BATCH_FAILURE_CONTEXT:-}" "${NEXTEST_FAILED_NAMES:-}" "${NEXTEST_FAILURE_CONTEXT:-}" "${NEXTEST_EXECUTION_DATA:-}" "${SHARD_OUTPUT:-}" "${SHARD_EVENTS:-}" "${NEXTEST_LIST_JSON:-}" "${NEXTEST_LIST_OUTPUT:-}" "${SHARD_DATA:-}"; do
        [ -z "$path" ] || homeboy_runner_harness_cleanup_path file "$path" || true
    done
    if [ -n "${SHARD_EVENTS:-}" ]; then
        homeboy_runner_harness_cleanup_path file "${SHARD_EVENTS}.complete" || true
    fi
    [ -z "${NEXTEST_BATCH_DIR:-}" ] || homeboy_runner_harness_cleanup_path directory "$NEXTEST_BATCH_DIR" || true
    return "$status"
}

if [ "${HOMEBOY_DEBUG:-}" = "1" ]; then
    echo "DEBUG: Rust Test Environment:"
    echo "HOMEBOY_EXTENSION_PATH=${HOMEBOY_EXTENSION_PATH:-NOT_SET}"
    echo "HOMEBOY_COMPONENT_PATH=${HOMEBOY_COMPONENT_PATH:-NOT_SET}"
    echo "HOMEBOY_SKIP_LINT=${HOMEBOY_SKIP_LINT:-NOT_SET}"
    echo "PROJECT_PATH=${PROJECT_PATH}"
    echo "Passthrough args: $*"
fi

# Verify this is a Rust project
if [ ! -f "${PROJECT_PATH}/Cargo.toml" ]; then
    echo "Error: No Cargo.toml found at ${PROJECT_PATH}"
    echo "Not a Rust project — cannot run tests."
    exit 1
fi

echo "Running Rust tests..."

# ── Step 1: Pre-test lint (unless skipped) ──
if [ "${HOMEBOY_TEST_INVENTORY_ONLY:-}" = "1" ]; then
    echo "Skipping lint (test inventory only)"
elif should_run_step "lint" && [ "${HOMEBOY_SKIP_LINT:-}" != "1" ]; then
    LINT_RUNNER="${EXTENSION_PATH}/scripts/lint-runner.sh"
    if [ -f "$LINT_RUNNER" ]; then
        echo ""
        echo "Running pre-test lint checks..."
        HOMEBOY_SUMMARY_MODE=1 bash "$LINT_RUNNER"
        echo ""
    fi
elif ! should_run_step "lint"; then
    echo "Skipping lint (step filter)"
else
    echo "Skipping lint (--skip-lint)"
fi

# ── Step 2: cargo test (with optional coverage) ──
if ! should_run_step "test"; then
    echo "Skipping tests (step filter)"
    exit 0
fi

# Coverage mode: use cargo-tarpaulin if HOMEBOY_COVERAGE=1
if [ "${HOMEBOY_TEST_INVENTORY_ONLY:-}" != "1" ] && [ "${HOMEBOY_COVERAGE:-}" = "1" ]; then
    if command -v cargo-tarpaulin &>/dev/null; then
        echo "Running cargo tarpaulin (test + coverage)..."

        COVERAGE_JSON_FILE=$(mktemp --suffix=.json)
        TARPAULIN_ARGS=(
            tarpaulin
            --manifest-path "${PROJECT_PATH}/Cargo.toml"
            --out Json
            --output-dir "$(dirname "$COVERAGE_JSON_FILE")"
        )

        if [ "${HOMEBOY_DEBUG:-}" = "1" ]; then
            echo "DEBUG: cargo ${TARPAULIN_ARGS[*]} $*"
        fi

        homeboy_run_step_capture TEST_TMPFILE TEST_EXIT "cargo tarpaulin" -- rust_run_test_child cargo "${TARPAULIN_ARGS[@]}" "$@" || true

        # Parse test results for homeboy core (best-effort, non-blocking)
        PARSE_RESULTS="${EXTENSION_PATH}/scripts/parse-test-results.sh"
        if [ -n "${HOMEBOY_TEST_RESULTS_FILE:-}" ] && [ -f "$PARSE_RESULTS" ]; then
            bash "$PARSE_RESULTS" "$TEST_TMPFILE" || true
        fi

        TEST_OUTPUT=$(cat "$TEST_TMPFILE")
        homeboy_cleanup_step_capture "$TEST_TMPFILE"


        if [ $TEST_EXIT -ne 0 ]; then
            SUMMARY=$(echo "$TEST_OUTPUT" | grep -E "^test result:" | tail -1 || true)
            FAILURES=$(echo "$TEST_OUTPUT" | grep -E "^---- .* ----$|^test .* FAILED$" || true)
            if [ -n "$SUMMARY" ]; then echo ""; echo "$SUMMARY"; fi
            FAILED_STEP="cargo tarpaulin"
            FAILURE_REPLAY_MODE="none"
            rm -f "$COVERAGE_JSON_FILE"
            exit $TEST_EXIT
        fi

        # Parse tarpaulin JSON output for coverage summary
        # Tarpaulin writes to tarpaulin-report.json in output-dir
        TARPAULIN_REPORT="$(dirname "$COVERAGE_JSON_FILE")/tarpaulin-report.json"
        if [ -f "$TARPAULIN_REPORT" ]; then
            # Extract coverage from tarpaulin JSON
            COVERAGE_DATA=$(python3 -c "
import json, sys, os
with open('$TARPAULIN_REPORT') as f:
    data = json.load(f)
files = []
total_lines = 0
covered_lines = 0
source_dir = '${PROJECT_PATH}/'
for fpath, traces in data.get('files', {}).items():
    rel = fpath.replace(source_dir, '') if fpath.startswith(source_dir) else fpath
    flines = len(traces)
    fcovered = sum(1 for t in traces if t.get('hits', 0) > 0)
    total_lines += flines
    covered_lines += fcovered
    pct = round((fcovered / flines) * 100, 2) if flines > 0 else 100
    files.append({'file': rel, 'lines': flines, 'covered': fcovered, 'line_pct': pct})
files.sort(key=lambda x: x['line_pct'])
line_pct = round((covered_lines / total_lines) * 100, 2) if total_lines > 0 else 0
result = {
    'totals': {
        'lines': {'total': total_lines, 'covered': covered_lines, 'pct': line_pct},
        'methods': {'total': 0, 'covered': 0, 'pct': 0},
        'classes': {'total': 0, 'covered': 0, 'pct': 0}
    },
    'files': files
}
print(json.dumps(result, indent=2))
" 2>/dev/null || true)

            if [ -n "$COVERAGE_DATA" ]; then
                LINE_PCT=$(echo "$COVERAGE_DATA" | jq -r '.totals.lines.pct')
                LINE_TOTAL=$(echo "$COVERAGE_DATA" | jq -r '.totals.lines.total')
                LINE_COVERED=$(echo "$COVERAGE_DATA" | jq -r '.totals.lines.covered')
                echo ""
                echo "============================================"
                echo "COVERAGE SUMMARY"
                echo "============================================"
                echo "  Lines: ${LINE_PCT}% (${LINE_COVERED}/${LINE_TOTAL})"
                echo ""

                if [ -n "${HOMEBOY_COVERAGE_FILE:-}" ]; then
                    echo "$COVERAGE_DATA" > "$HOMEBOY_COVERAGE_FILE"
                fi

                if [ -n "${HOMEBOY_COVERAGE_MIN:-}" ]; then
                    BELOW=$(echo "$LINE_PCT < ${HOMEBOY_COVERAGE_MIN}" | bc -l 2>/dev/null || echo "0")
                    if [ "$BELOW" = "1" ]; then
                        echo "COVERAGE FAILED: ${LINE_PCT}% is below minimum ${HOMEBOY_COVERAGE_MIN}%"
                        FAILED_STEP="Coverage threshold (${LINE_PCT}% < ${HOMEBOY_COVERAGE_MIN}%)"
                        rm -f "$TARPAULIN_REPORT" "$COVERAGE_JSON_FILE"
                        exit 1
                    fi
                fi
            fi

            rm -f "$TARPAULIN_REPORT" "$COVERAGE_JSON_FILE"
        fi

        echo "Rust tests passed (with coverage)"
        exit 0
    else
        echo ""
        echo "WARNING: Coverage requested but cargo-tarpaulin not found."
        echo "  Install: cargo install cargo-tarpaulin"
        echo "  Falling back to cargo test without coverage."
        echo ""
    fi
fi

SELECTED_RUNNER="$(rust_test_runner)"
SCOPE_JSON="$(rust_test_scope_json)"
SCOPE_KIND="$(printf '%s' "$SCOPE_JSON" | jq -r '.kind // "workspace"')"
SCOPE_REASON="$(printf '%s' "$SCOPE_JSON" | jq -r '.reason // empty')"

if [ "$SCOPE_KIND" = "fallback" ]; then
    echo "Rust test scope fallback: ${SCOPE_REASON}"
elif [ -n "$SCOPE_REASON" ]; then
    echo "Rust test scope: ${SCOPE_REASON}"
fi

if [ "$SELECTED_RUNNER" = "nextest" ]; then
    if cargo nextest --version >/dev/null 2>&1; then
        echo "Running cargo nextest..."
    elif rust_nextest_fallback_enabled; then
        echo "WARNING: cargo-nextest requested but not available; falling back to cargo test."
        echo "  Install: cargo install cargo-nextest"
        SELECTED_RUNNER="cargo"
    else
        echo "Error: cargo-nextest requested but not available."
        echo "Install it with: cargo install cargo-nextest"
        rust_emit_test_plan "nextest" "cargo nextest run" "$SCOPE_JSON" "missing-runner" 127
        exit 127
    fi
else
    echo "Running cargo test..."
fi

# Shard manifests and changed-source selections are Rust-owned because Cargo
# target identities and their resolution are runner-specific. Changed selections
# A prebuilt `cargo nextest archive` makes list/run execution-only. Without it,
# every shard recompiles the entire workspace to execute its own slice, so a
# four-shard run performs five identical full-workspace debug compiles. The
# archive carries its own workspace, so `--archive-file` replaces
# `--workspace`/`--manifest-path` rather than joining them.
rust_nextest_archive_args() {
    [ -n "${HOMEBOY_RUST_NEXTEST_ARCHIVE:-}" ] || return 1
    if [ ! -f "${HOMEBOY_RUST_NEXTEST_ARCHIVE}" ]; then
        echo "Rust test error: HOMEBOY_RUST_NEXTEST_ARCHIVE does not exist: ${HOMEBOY_RUST_NEXTEST_ARCHIVE}" >&2
        return 2
    fi
    printf '%s\n' --archive-file "${HOMEBOY_RUST_NEXTEST_ARCHIVE}"
}

rust_nextest_materialized_archive_args() {
    local extract_dir="$1"
    printf '%s\n' \
        --cargo-metadata "${extract_dir}/target/nextest/cargo-metadata.json" \
        --binaries-metadata "${extract_dir}/target/nextest/binaries-metadata.json" \
        --target-dir-remap "${extract_dir}/target"
}

rust_validate_materialized_archive() {
    local extract_dir="$1"
    if [ ! -f "${extract_dir}/target/nextest/cargo-metadata.json" ] || [ ! -f "${extract_dir}/target/nextest/binaries-metadata.json" ]; then
        echo "Rust test error: nextest archive materialization did not produce replay metadata in ${extract_dir}/target/nextest" >&2
        return 1
    fi
}

# Preflight listing and execution take different workspace arguments without an
# archive, and both are pinned by tests; only the archive case is shared.
rust_nextest_list_source_args() {
    local status
    rust_nextest_archive_args && return 0
    status=$?
    [ "$status" -eq 2 ] && return 1
    printf '%s\n' --workspace
}

rust_nextest_run_source_args() {
    local status
    rust_nextest_archive_args && return 0
    status=$?
    [ "$status" -eq 2 ] && return 1
    printf '%s\n' --manifest-path "${PROJECT_PATH}/Cargo.toml" --workspace
}

# resolve against the current inventory, then reuse the exact replay and
# ARG_MAX-safe batching path below.
if [ -n "${HOMEBOY_TEST_SHARD_MANIFEST:-}${HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE:-}${HOMEBOY_TEST_INVENTORY_FILE:-}${HOMEBOY_TEST_INVENTORY_ONLY:-}${HOMEBOY_REVIEW_EXACT_TEST_IDS:-}" ]; then
    if [ "$#" -gt 0 ]; then
        echo "Error: test shard inventory and replay do not support passthrough arguments." >&2
        echo "Remove arguments after -- and encode selection in HOMEBOY_TEST_SHARD_MANIFEST." >&2
        exit 2
    fi
    if [ -n "${HOMEBOY_TEST_SHARD_MANIFEST:-}" ] && [ -n "${HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE:-}" ]; then
        echo "Error: HOMEBOY_TEST_SHARD_MANIFEST and HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE are mutually exclusive." >&2
        exit 2
    fi
    SHARD_TOOL="${EXTENSION_PATH}/scripts/test-shard-inventory.py"
    SHARD_DATA="$(mktemp)"
    NEXTEST_ARCHIVE_EXTRACT_DIR="${HOMEBOY_RUST_NEXTEST_EXTRACT_DIR:-}"
    if [ "$SELECTED_RUNNER" = "nextest" ] && [ -n "${HOMEBOY_RUST_NEXTEST_ARCHIVE:-}" ]; then
        if [ ! -f "${HOMEBOY_RUST_NEXTEST_ARCHIVE}" ]; then
            echo "Rust test error: HOMEBOY_RUST_NEXTEST_ARCHIVE does not exist: ${HOMEBOY_RUST_NEXTEST_ARCHIVE}" >&2
            rm -f "$SHARD_DATA"
            exit 1
        fi
        if [ -z "$NEXTEST_ARCHIVE_EXTRACT_DIR" ] && ! homeboy_runner_harness_temp_dir NEXTEST_ARCHIVE_EXTRACT_DIR; then
            rm -f "$SHARD_DATA"
            exit 1
        fi
        export HOMEBOY_RUST_NEXTEST_EXTRACT_DIR="$NEXTEST_ARCHIVE_EXTRACT_DIR"
    fi
    SHARD_ARGS=(--project "$PROJECT_PATH" --runner "$SELECTED_RUNNER" --output "$SHARD_DATA")
    if [ -n "${HOMEBOY_TEST_SHARD_MANIFEST:-}" ]; then
        SHARD_ARGS+=(--manifest "$HOMEBOY_TEST_SHARD_MANIFEST")
    fi
    if [ -n "${HOMEBOY_REVIEW_EXACT_TEST_IDS:-}" ]; then
        SHARD_ARGS+=(--exact-ids-json "$HOMEBOY_REVIEW_EXACT_TEST_IDS")
    fi
    if [ -n "${HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE:-}" ]; then
        if [ ! -f "$HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE" ] || [ "$(wc -c < "$HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE")" -gt 1048576 ]; then
            echo "Rust changed-test selection is unavailable or exceeds its 1 MiB bound; running the full test command." >&2
            unset HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE
            exec bash "$0" "$@"
        fi
        SHARD_ARGS+=(--changed-selection-file "$HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE")
    fi
    if [ "${HOMEBOY_TEST_INVENTORY_ONLY:-}" = "1" ]; then
        SHARD_ARGS+=(--inventory-only)
    fi
    if ! python3 "$SHARD_TOOL" "${SHARD_ARGS[@]}"; then
        rm -f "$SHARD_DATA"
        exit 1
    fi
    if [ -n "${HOMEBOY_TEST_INVENTORY_FILE:-}" ]; then
        cp "$SHARD_DATA" "$HOMEBOY_TEST_INVENTORY_FILE"
    fi
    if [ "${HOMEBOY_TEST_INVENTORY_ONLY:-}" = "1" ]; then
        # Inventory-only is the shard *planner*. A changed-selection that widened
        # to the full inventory here multiplies every downstream shard's work, so
        # it must be announced at the point of planning rather than inferred later
        # from an unexpectedly large plan (Extra-Chill/homeboy#12219).
        if jq -e '.fallback_reason? // empty' "$SHARD_DATA" >/dev/null; then
            echo "$(jq -r '.fallback_reason' "$SHARD_DATA") Test shard planning widened to the full inventory." >&2
        fi
        cat "$SHARD_DATA"
        rm -f "$SHARD_DATA"
        exit 0
    fi
    if [ -n "${HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE:-}" ] && jq -e '.fallback_reason? // empty' "$SHARD_DATA" >/dev/null; then
        # `jq -r '.fallback_reason'` without a file argument reads stdin, not the
        # shard data, so this diagnostic reported an empty reason and the widening
        # looked unexplained on this path too.
        echo "$(jq -r '.fallback_reason' "$SHARD_DATA") Running the full test command." >&2
        rm -f "$SHARD_DATA"
        unset HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE
        exec bash "$0" "$@"
    fi
    if [ -z "${HOMEBOY_TEST_SHARD_MANIFEST:-}${HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE:-}${HOMEBOY_REVIEW_EXACT_TEST_IDS:-}" ]; then
        rm -f "$SHARD_DATA"
        exit 0
    fi
    SHARD_STARTED="$(date +%s)"
    SHARD_TOTAL="$(jq '.selected | length' "$SHARD_DATA")"
    if [ -n "${HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE:-}" ]; then
        echo "Rust changed-test selection: selected=${SHARD_TOTAL} total=$(jq '.total_count // (.inventory.tests | length)' "$SHARD_DATA")"
    fi
    SHARD_PASSED=0
    SHARD_FAILED=0
    SHARD_SKIPPED=0
    if [ "$SELECTED_RUNNER" = "nextest" ]; then
        # Nextest intentionally omits planned ignored tests from its event
        # stream. Cargo replays and counts each ignored identity directly.
        SHARD_SKIPPED="$(jq '[.selected[] | select(.expected_outcome == "skipped")] | length' "$SHARD_DATA")"
        if ! NEXTEST_MAX_BYTES="$(rust_nextest_filter_max_bytes)"; then
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
            rm -f "$SHARD_DATA"
            exit 1
        fi
        NEXTEST_EXECUTION_DATA=""
        NEXTEST_BATCH_DIR=""
        NEXTEST_FAILED_NAMES=""
        NEXTEST_BATCH_FAILED_NAMES=""
        SHARD_OUTPUT=""
        NEXTEST_LIST_JSON=""
        NEXTEST_LIST_OUTPUT=""
        if ! NEXTEST_EXECUTION_DATA="$(mktemp)"; then
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
            rust_nextest_cleanup 1
            exit 1
        fi
        homeboy_runner_harness_register_cleanup "$NEXTEST_EXECUTION_DATA"
        if ! rust_nextest_execution_data "$SHARD_DATA" "$NEXTEST_EXECUTION_DATA"; then
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
            rust_nextest_cleanup 1
            exit 1
        fi
        if ! NEXTEST_RUNNABLE_TOTAL="$(jq '.selected | length' "$NEXTEST_EXECUTION_DATA")"; then
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
            rust_nextest_cleanup 1
            exit 1
        fi
        if ! homeboy_runner_harness_temp_dir NEXTEST_BATCH_DIR; then
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
            rust_nextest_cleanup 1
            exit 1
        fi
        if [ "$NEXTEST_RUNNABLE_TOTAL" -gt 0 ] && { ! rust_nextest_batches "$NEXTEST_EXECUTION_DATA" "$NEXTEST_MAX_BYTES" "$NEXTEST_BATCH_DIR" || ! rust_validate_nextest_batches "$NEXTEST_EXECUTION_DATA" "$NEXTEST_BATCH_DIR"; }; then
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
            rust_nextest_cleanup 1
            exit 1
        fi
        # Resolve the test source once. Preflight and execution must agree on it:
        # listing from the workspace while running from an archive (or the
        # reverse) would validate membership against binaries that are not the
        # ones executed.
        NEXTEST_LIST_SOURCE_ARGS=()
        NEXTEST_RUN_SOURCE_ARGS=()
        if [ -n "${HOMEBOY_RUST_NEXTEST_ARCHIVE:-}" ]; then
            if ! rust_validate_materialized_archive "$NEXTEST_ARCHIVE_EXTRACT_DIR"; then
                SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
                rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
                rust_nextest_cleanup 1
                exit 1
            fi
            while IFS= read -r NEXTEST_SOURCE_ARG; do
                NEXTEST_RUN_SOURCE_ARGS+=("$NEXTEST_SOURCE_ARG")
            done < <(rust_nextest_materialized_archive_args "$NEXTEST_ARCHIVE_EXTRACT_DIR")
            NEXTEST_LIST_SOURCE_ARGS=("${NEXTEST_RUN_SOURCE_ARGS[@]}")
        else
            while IFS= read -r NEXTEST_SOURCE_ARG; do
                NEXTEST_LIST_SOURCE_ARGS+=("$NEXTEST_SOURCE_ARG")
            done < <(rust_nextest_list_source_args) || true
            while IFS= read -r NEXTEST_SOURCE_ARG; do
                NEXTEST_RUN_SOURCE_ARGS+=("$NEXTEST_SOURCE_ARG")
            done < <(rust_nextest_run_source_args) || true
        fi
        if [ "${#NEXTEST_LIST_SOURCE_ARGS[@]}" -eq 0 ] || [ "${#NEXTEST_RUN_SOURCE_ARGS[@]}" -eq 0 ]; then
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
            rust_nextest_cleanup 1
            exit 1
        fi

        # Capture filter argv values once. Preflight and execution consume the
        # same shell-owned bytes, never a mutable filter file.
        declare -A NEXTEST_FILTERS NEXTEST_FILTER_DIGESTS
        for NEXTEST_BATCH in "$NEXTEST_BATCH_DIR"/*.json; do
            [ -f "$NEXTEST_BATCH" ] || continue
            NEXTEST_FILTER="$(rust_nextest_filter "$NEXTEST_BATCH")"
            NEXTEST_FILTERS["$NEXTEST_BATCH"]="$NEXTEST_FILTER"
            NEXTEST_FILTER_DIGESTS["$NEXTEST_BATCH"]="$(printf '%s' "$NEXTEST_FILTER" | shasum -a 256 | cut -d ' ' -f 1)"
            if ! NEXTEST_LIST_JSON="$(mktemp)"; then
                SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
                rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
                rust_nextest_cleanup 1
                exit 1
            fi
            homeboy_runner_harness_register_cleanup "$NEXTEST_LIST_JSON"
            homeboy_run_step_capture NEXTEST_LIST_OUTPUT NEXTEST_LIST_EXIT "cargo nextest list" -- rust_capture_stdout "$NEXTEST_LIST_JSON" rust_run_test_child cargo nextest list "${NEXTEST_LIST_SOURCE_ARGS[@]}" --message-format json -E "$NEXTEST_FILTER" || true
            if [ "$NEXTEST_LIST_EXIT" -ne 0 ] || ! rust_validate_nextest_membership "$NEXTEST_LIST_JSON" "$NEXTEST_BATCH"; then
                SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
                rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
                homeboy_cleanup_step_capture "$NEXTEST_LIST_OUTPUT"
                homeboy_cleanup_step_capture "$NEXTEST_LIST_JSON"
                rust_nextest_cleanup 1
                exit 1
            fi
            homeboy_cleanup_step_capture "$NEXTEST_LIST_OUTPUT"
            homeboy_cleanup_step_capture "$NEXTEST_LIST_JSON"
        done
        echo "Replaying Rust nextest shard: ${NEXTEST_RUNNABLE_TOTAL} runnable identities and ${SHARD_SKIPPED} planned skipped identities"
        SHARD_EXIT=0
        if ! NEXTEST_FAILED_NAMES="$(mktemp)"; then
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
            rust_nextest_cleanup 1
            exit 1
        fi
        homeboy_runner_harness_register_cleanup "$NEXTEST_FAILED_NAMES"
        NEXTEST_FAILURE_CONTEXT="$(mktemp)" || {
            rust_nextest_cleanup 1
            exit 1
        }
        printf '[]\n' > "$NEXTEST_FAILURE_CONTEXT"
        homeboy_runner_harness_register_cleanup "$NEXTEST_FAILURE_CONTEXT"
        for NEXTEST_BATCH in "$NEXTEST_BATCH_DIR"/*.json; do
            [ -f "$NEXTEST_BATCH" ] || continue
            NEXTEST_FILTER="${NEXTEST_FILTERS[$NEXTEST_BATCH]}"
            if [ "$(printf '%s' "$NEXTEST_FILTER" | shasum -a 256 | cut -d ' ' -f 1)" != "${NEXTEST_FILTER_DIGESTS[$NEXTEST_BATCH]}" ]; then
                echo "Rust test shard error: nextest filter changed after preflight." >&2
                SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
                rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
                rust_nextest_cleanup 1
                exit 1
            fi
            SHARD_EVENTS="$(mktemp)" || {
                rust_nextest_cleanup 1
                exit 1
            }
            homeboy_runner_harness_register_cleanup "$SHARD_EVENTS"
            homeboy_run_step_capture SHARD_OUTPUT NEXTEST_BATCH_EXIT "cargo nextest run" -- rust_capture_nextest_events "$SHARD_EVENTS" rust_run_test_child env NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1 cargo nextest run "${NEXTEST_RUN_SOURCE_ARGS[@]}" --test-threads "$(rust_nextest_shard_threads)" --no-fail-fast --no-tests fail --message-format libtest-json-plus --message-format-version 0.1 -E "$NEXTEST_FILTER" || true
            [ ! -f "${SHARD_EVENTS}.complete" ] || homeboy_runner_harness_register_cleanup "${SHARD_EVENTS}.complete"
            if [ ! -f "${SHARD_EVENTS}.complete" ]; then
                echo "Rust shard event capture is incomplete; not deriving counts from a partial batch." >&2
                SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
                SHARD_EXECUTED=$((SHARD_PASSED + SHARD_FAILED + SHARD_SKIPPED))
                rust_merge_failure_evidence "$NEXTEST_FAILED_NAMES" "" "$NEXTEST_FAILURE_CONTEXT" || true
                rust_emit_shard_result truncated "$SHARD_TOTAL" "$SHARD_EXECUTED" "$SHARD_PASSED" "$SHARD_FAILED" "$SHARD_SKIPPED" "$((SHARD_ELAPSED*1000))"
                rust_nextest_cleanup 1
                exit 1
            fi
            if ! NEXTEST_BATCH_FAILED_NAMES="$(mktemp)"; then
                SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
                rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
                rust_nextest_cleanup 1
                exit 1
            fi
            homeboy_runner_harness_register_cleanup "$NEXTEST_BATCH_FAILED_NAMES"
            NEXTEST_BATCH_FAILURE_CONTEXT="$(mktemp)" || {
                rust_nextest_cleanup 1
                exit 1
            }
            homeboy_runner_harness_register_cleanup "$NEXTEST_BATCH_FAILURE_CONTEXT"
            if ! NEXTEST_COUNTS="$(rust_nextest_counts "$SHARD_EVENTS" "$NEXTEST_BATCH" "$NEXTEST_BATCH_FAILED_NAMES" "$NEXTEST_BATCH_FAILURE_CONTEXT")"; then
                SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
                rust_emit_shard_result failed "$SHARD_TOTAL" 0 0 0 0 "$((SHARD_ELAPSED*1000))"
                rust_nextest_cleanup 1
                exit 1
            fi
            IFS=$'\t' read -r PASSED FAILED SKIPPED <<< "$NEXTEST_COUNTS"
            cat "$NEXTEST_BATCH_FAILED_NAMES" >> "$NEXTEST_FAILED_NAMES"
            jq -s 'add' "$NEXTEST_FAILURE_CONTEXT" "$NEXTEST_BATCH_FAILURE_CONTEXT" > "${NEXTEST_FAILURE_CONTEXT}.next"
            mv "${NEXTEST_FAILURE_CONTEXT}.next" "$NEXTEST_FAILURE_CONTEXT"
            rm -f "$NEXTEST_BATCH_FAILED_NAMES"
            rm -f "$NEXTEST_BATCH_FAILURE_CONTEXT"
            rm -f "$SHARD_EVENTS"
            SHARD_PASSED=$((SHARD_PASSED + PASSED))
            SHARD_FAILED=$((SHARD_FAILED + FAILED))
            SHARD_SKIPPED=$((SHARD_SKIPPED + SKIPPED))
            [ "$NEXTEST_BATCH_EXIT" -eq 0 ] || SHARD_EXIT="$NEXTEST_BATCH_EXIT"
            rm -f "$SHARD_OUTPUT"
            # Checkpoint after every completed batch. If the shard is killed
            # before its terminal emit, this is the last word on how much of the
            # plan actually ran (#12219).
            SHARD_EXECUTED=$((SHARD_PASSED + SHARD_FAILED + SHARD_SKIPPED))
            rust_checkpoint_shard_progress "$SHARD_EXECUTED" "$SHARD_PASSED" "$SHARD_FAILED" "$SHARD_SKIPPED"
            echo "Rust shard progress: executed=${SHARD_EXECUTED}/${SHARD_TOTAL} passed=${SHARD_PASSED} failed=${SHARD_FAILED} skipped=${SHARD_SKIPPED}"
        done
        if rust_merge_failure_evidence "$NEXTEST_FAILED_NAMES" "" "$NEXTEST_FAILURE_CONTEXT"; then
            :
        else
            NEXTEST_MERGE_EXIT=$?
            SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
            SHARD_EXECUTED=$((SHARD_PASSED + SHARD_FAILED + SHARD_SKIPPED))
            rust_emit_shard_result failed "$SHARD_TOTAL" "$SHARD_EXECUTED" "$SHARD_PASSED" "$SHARD_FAILED" "$SHARD_SKIPPED" "$((SHARD_ELAPSED*1000))"
            rust_nextest_cleanup "$NEXTEST_MERGE_EXIT"
            exit "$NEXTEST_MERGE_EXIT"
        fi
        rust_nextest_cleanup 0
    else
        CARGO_FAILED_IDS=""
        if homeboy_test_failures_enabled; then
            CARGO_FAILED_IDS="$(mktemp)"
        fi
        while IFS=$'\t' read -r test_id package target target_kind name; do
            case "$target_kind" in
                lib|rlib|proc-macro|cdylib|staticlib|dylib) TARGET_ARGS=(--lib) ;;
                bin) TARGET_ARGS=(--bin "$target") ;;
                doc) TARGET_ARGS=(--doc) ;;
                example) TARGET_ARGS=(--example "$target") ;;
                bench) TARGET_ARGS=(--bench "$target") ;;
                *) TARGET_ARGS=(--test "$target") ;;
            esac
            echo "Replaying Rust shard test: ${package}::${target}::${name}"
            homeboy_run_step_capture SHARD_OUTPUT SHARD_EXIT "cargo test" -- rust_run_test_child cargo test --manifest-path "${PROJECT_PATH}/Cargo.toml" -p "$package" "${TARGET_ARGS[@]}" -- "$name" --exact --test-threads=1 || true
            IFS=$'\t' read -r PASSED FAILED SKIPPED < <(rust_shard_cargo_counts "$SHARD_OUTPUT")
            if [ "$FAILED" -gt 0 ] && [ -n "$CARGO_FAILED_IDS" ]; then
                printf '%s\n' "$test_id" >> "$CARGO_FAILED_IDS"
            fi
            rm -f "$SHARD_OUTPUT"
            SHARD_PASSED=$((SHARD_PASSED + PASSED))
            SHARD_FAILED=$((SHARD_FAILED + FAILED))
            SHARD_SKIPPED=$((SHARD_SKIPPED + SKIPPED))
            # Durability of shard progress must not depend on which runner the
            # component selected (#12219). This path already pays for one cargo
            # invocation per identity, so the checkpoint is negligible beside it.
            SHARD_EXECUTED=$((SHARD_PASSED + SHARD_FAILED + SHARD_SKIPPED))
            rust_checkpoint_shard_progress "$SHARD_EXECUTED" "$SHARD_PASSED" "$SHARD_FAILED" "$SHARD_SKIPPED"
        done < <(jq -r '.selected[] | [.id, .package, .target, .target_kind, .name] | @tsv' "$SHARD_DATA")
        if [ -n "$CARGO_FAILED_IDS" ]; then
            rust_merge_failure_evidence "$CARGO_FAILED_IDS" || true
            rm -f "$CARGO_FAILED_IDS"
        fi
    fi
    SHARD_ELAPSED=$(( $(date +%s) - SHARD_STARTED ))
    SHARD_EXECUTED=$((SHARD_PASSED + SHARD_FAILED + SHARD_SKIPPED))
    if [ "$SHARD_EXECUTED" -ne "$SHARD_TOTAL" ] || [ "$SHARD_FAILED" -ne 0 ] || [ "${SHARD_EXIT:-0}" -ne 0 ]; then
        SHARD_STATUS=failed
        if [ "$SHARD_EXECUTED" -ne "$SHARD_TOTAL" ]; then
            # An incomplete plan is a different finding from a red one, and the
            # distinction is the entire signal: "failed" alone reads as "these
            # tests are broken" when the truth may be that most of the shard
            # never ran. Name the gap in both the log line and the emitted
            # status so neither a human nor a consumer has to infer it (#12219).
            SHARD_STATUS=truncated
            echo "Rust shard truncated: executed ${SHARD_EXECUTED} of ${SHARD_TOTAL} planned identities; $((SHARD_TOTAL - SHARD_EXECUTED)) never ran" >&2
        fi
        echo "Rust shard result: status=${SHARD_STATUS} total=${SHARD_TOTAL} executed=${SHARD_EXECUTED} passed=${SHARD_PASSED} failed=${SHARD_FAILED} skipped=${SHARD_SKIPPED}" >&2
        rust_emit_shard_result "$SHARD_STATUS" "$SHARD_TOTAL" "$SHARD_EXECUTED" "$SHARD_PASSED" "$SHARD_FAILED" "$SHARD_SKIPPED" "$((SHARD_ELAPSED*1000))"
        rm -f "$SHARD_DATA"
        exit 1
    fi
    echo "Rust shard result: total=${SHARD_TOTAL} passed=${SHARD_PASSED} failed=${SHARD_FAILED} skipped=${SHARD_SKIPPED} duration_ms=$((SHARD_ELAPSED*1000))"
    rust_emit_shard_result completed "$SHARD_TOTAL" "$SHARD_EXECUTED" "$SHARD_PASSED" "$SHARD_FAILED" "$SHARD_SKIPPED" "$((SHARD_ELAPSED*1000))"
    rm -f "$SHARD_DATA"
    exit 0
fi

# Unsharded measurement state. Resolved once, before the command is built, so a
# widened re-run and the zero-test checks below all read the same decision.
NEXTEST_MEASURED=0
RUST_MEASURED_STATUS=unmeasured
RUST_MEASURED_TOTAL=0
RUST_MEASURED_PASSED=0
RUST_MEASURED_FAILED=0
RUST_MEASURED_SKIPPED=0
RUST_MEASURED_FAILED_NAMES=""
RUST_MEASURED_FAILURE_CONTEXT=""
RUST_NEXTEST_EVENTS=""
if [ "$SELECTED_RUNNER" = "nextest" ] && rust_nextest_measured_counts_enabled; then
    NEXTEST_MEASURED=1
fi

TEST_ARGS=(
    test
    --manifest-path "${PROJECT_PATH}/Cargo.toml"
)

# Test every workspace member -- not just the root package.
#
# At a hybrid root (a Cargo.toml that is both [package] and [workspace]),
# `cargo test` without `--workspace` runs ONLY the root package's targets and
# silently skips every member crate. Member crates are still compiled as test
# targets, so nothing looks wrong: the binaries are built and never executed.
#
# This used to be added only for `workspace`/`full` scope kinds, which meant
# every other kind (`args`, `rust_filter`, `rust_integration`) inherited the
# root-package-only default. On this repository that hid ten genuinely failing
# member-crate tests from CI indefinitely, including a real release-timeout
# defect (#10477).
#
# `--workspace` is now the default and is withheld only when the scope args
# already choose packages themselves, so an intentionally narrow scope such as
# `-p <crate> --lib` stays narrow.
SCOPE_ARGS_FLAT=" $(printf '%s' "$SCOPE_JSON" | jq -r '.args[]?' | tr '\n' ' ') "
case "$SCOPE_ARGS_FLAT" in
    *" -p "* | *" --package "* | *" --workspace "* | *" --exclude "*)
        WORKSPACE_SELECTION="scope args select packages explicitly"
        ;;
    *)
        TEST_ARGS+=(--workspace)
        WORKSPACE_SELECTION="--workspace (all members)"
        ;;
esac

if [ -n "${HOMEBOY_TEST_SCOPE_MESSAGE:-}" ]; then
    echo "$HOMEBOY_TEST_SCOPE_MESSAGE"
fi

rust_append_scope_args "$SCOPE_JSON"

# Always state the resolved scope and the exact cargo invocation. "Which targets
# ran" was previously only recoverable by reverse-engineering `Running
# deps/<crate>-<hash>` lines out of the log, which is how a root-package-only
# run went unnoticed across three separate scope fixes (#10477).
echo "Rust test scope kind: ${SCOPE_KIND}"
echo "Rust test package selection: ${WORKSPACE_SELECTION}"
echo "Rust test invocation: cargo ${TEST_ARGS[*]}"
# Which runner ran, and whether its result was measured, must be readable
# straight from the log. "Measured" and "unmeasured" are different outcomes for
# the same green exit code, and an operator should never have to infer which
# one they got from the absence of a sidecar.
if [ "$SELECTED_RUNNER" = "nextest" ]; then
    if [ "$NEXTEST_MEASURED" = "1" ]; then
        echo "Rust test runner: cargo nextest (measured counts from libtest-json-plus)"
    else
        echo "Rust test runner: cargo nextest (unmeasured; rust_nextest_measured_counts is off)"
    fi
else
    echo "Rust test runner: cargo test"
fi

# Builds COMMAND_LABEL/COMMAND_BINARY from the current TEST_ARGS. Shared so a
# widened re-run reuses the exact runner selection the first attempt used.
rust_build_test_command() {
    COMMAND_LABEL="cargo test"
    COMMAND_BINARY=(cargo "${TEST_ARGS[@]}")

    if [ "$SELECTED_RUNNER" = "cargo" ]; then
        CARGO_TEST_THREADS="$(rust_cargo_test_threads || true)"
        if [ -n "$CARGO_TEST_THREADS" ]; then
            COMMAND_BINARY+=(-- --test-threads="$CARGO_TEST_THREADS")
        fi
    fi

    if [ "$SELECTED_RUNNER" = "nextest" ]; then
        NEXTEST_ARGS=(
            run
            --manifest-path "${PROJECT_PATH}/Cargo.toml"
        )
        rust_nextest_args_from_cargo_args
        COMMAND_LABEL="cargo nextest run"
        COMMAND_BINARY=(cargo nextest "${NEXTEST_ARGS[@]}")
        if [ "$NEXTEST_MEASURED" = "1" ]; then
            # `--no-fail-fast` matches shard replay for the same reason: a
            # stream truncated at the first failure cannot be counted.
            #
            # `--no-tests` deliberately does NOT match it. Shard replay
            # preflights exact membership, so an empty match there is a broken
            # plan and `fail` is the right answer. Unsharded, the filter is
            # derived from changed file paths, and an empty match is the
            # scope-derivation gap the widening below exists to absorb -- a
            # `#[path]`-mounted module compiles a filter that matches nothing.
            # `fail` would exit non-zero, the widening requires exit 0, and the
            # run would go red for code that was never executed. That is exactly
            # the false failure #10477 documents, so `warn` is used to keep the
            # empty match measurable and let the widening do its job.
            NEXTEST_ARGS+=(
                --no-fail-fast
                --no-tests warn
                --message-format libtest-json-plus
                --message-format-version 0.1
            )
            COMMAND_BINARY=(env NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1 cargo nextest "${NEXTEST_ARGS[@]}")
        fi
    fi
}

PARSE_RESULTS="${EXTENSION_PATH}/scripts/parse-test-results.sh"

# Turn the captured nextest stream into a Homeboy test result.
#
# The written tuple is (total, passed, failed, skipped, partial) -- the same
# shape and the same helper the cargo path reaches through
# parse-test-results.sh, which ends in `homeboy_write_test_results` with those
# five values. `partial` is empty because an unsharded run is the whole run;
# only shard replay has a partial slice to label.
#
# When the stream carried no terminal test event the result is deliberately not
# written. Homeboy reads a missing test.results as "no structured counts", and
# that is the signal a compile failure or an aborted run has to reach. Writing
# an all-zero result instead would be indistinguishable from a suite that
# legitimately ran nothing, and would report a broken build as a pass.
rust_measure_nextest_run() {
    RUST_MEASURED_STATUS=unmeasured
    RUST_MEASURED_TOTAL=0
    RUST_MEASURED_PASSED=0
    RUST_MEASURED_FAILED=0
    RUST_MEASURED_SKIPPED=0
    RUST_MEASURED_FAILED_NAMES=""
    RUST_MEASURED_FAILURE_CONTEXT=""

    local failed_names failure_context counts
    if ! homeboy_runner_harness_temp failed_names "homeboy-rust-nextest-failed.XXXXXX"; then
        echo "Rust nextest counts unavailable: could not allocate a failed-name file." >&2
        return 0
    fi
    if ! homeboy_runner_harness_temp failure_context "homeboy-rust-nextest-failure-context.XXXXXX"; then
        rm -f "$failed_names"
        echo "Rust nextest counts unavailable: could not allocate a failure-context file." >&2
        return 0
    fi

    if ! counts="$(rust_nextest_unsharded_counts "${RUST_NEXTEST_EVENTS:-$TEST_TMPFILE}" "$failed_names" "$failure_context")"; then
        echo "Rust nextest reported no structured test counts: the run emitted no test events." >&2
        rm -f "$failed_names" "$failure_context"
        return 0
    fi

    IFS=$'\t' read -r RUST_MEASURED_TOTAL RUST_MEASURED_PASSED RUST_MEASURED_FAILED RUST_MEASURED_SKIPPED <<< "$counts"
    RUST_MEASURED_STATUS=measured
    RUST_MEASURED_FAILED_NAMES="$failed_names"
    RUST_MEASURED_FAILURE_CONTEXT="$failure_context"
    if type homeboy_write_test_results >/dev/null 2>&1; then
        homeboy_write_test_results "$RUST_MEASURED_TOTAL" "$RUST_MEASURED_PASSED" "$RUST_MEASURED_FAILED" "$RUST_MEASURED_SKIPPED" ""
    fi
    echo "Rust nextest result: total=${RUST_MEASURED_TOTAL} passed=${RUST_MEASURED_PASSED} failed=${RUST_MEASURED_FAILED} skipped=${RUST_MEASURED_SKIPPED}"
}

rust_execute_test_run() {
    if [ "${HOMEBOY_DEBUG:-}" = "1" ]; then
        echo "DEBUG: ${COMMAND_BINARY[*]} $*"
    fi

    rust_emit_test_plan "$SELECTED_RUNNER" "$COMMAND_LABEL" "$SCOPE_JSON" "started" 0
    if [ "$NEXTEST_MEASURED" = "1" ]; then
        RUST_NEXTEST_EVENTS="$(mktemp)" || {
            echo "Rust nextest counts unavailable: could not allocate an event file." >&2
            return 1
        }
        homeboy_runner_harness_register_cleanup "$RUST_NEXTEST_EVENTS"
        homeboy_run_step_capture TEST_TMPFILE TEST_EXIT "$COMMAND_LABEL" -- rust_capture_nextest_events "$RUST_NEXTEST_EVENTS" rust_run_test_child "${COMMAND_BINARY[@]}" "$@" || true
        [ ! -f "${RUST_NEXTEST_EVENTS}.complete" ] || homeboy_runner_harness_register_cleanup "${RUST_NEXTEST_EVENTS}.complete"
    else
        homeboy_run_step_capture TEST_TMPFILE TEST_EXIT "$COMMAND_LABEL" -- rust_run_test_child "${COMMAND_BINARY[@]}" "$@" || true
    fi
    rust_emit_test_plan "$SELECTED_RUNNER" "$COMMAND_LABEL" "$SCOPE_JSON" "completed" "$TEST_EXIT"

    if [ "$NEXTEST_MEASURED" = "1" ]; then
        # The cargo adapter keys on `test result:` lines, which a libtest-json
        # stream never contains. Routing this run through it would parse nothing
        # and write nothing.
        if [ -f "${RUST_NEXTEST_EVENTS}.complete" ]; then
            rust_measure_nextest_run
        else
            echo "Rust nextest event capture is incomplete; not deriving counts from a partial stream." >&2
        fi
        return 0
    fi

    # Parse test results for homeboy core (best-effort, non-blocking)
    if [ -n "${HOMEBOY_TEST_RESULTS_FILE:-}" ] && [ -f "$PARSE_RESULTS" ]; then
        bash "$PARSE_RESULTS" "$TEST_TMPFILE" || true
    fi
}

# Reports whether the captured run executed no tests at all. Cargo runs several
# test binaries (unit, integration, doc-tests) and some legitimately have zero
# tests, so only a zero total across every summary line counts.
rust_run_executed_no_tests() {
    if [ "$NEXTEST_MEASURED" = "1" ]; then
        # A measured run states its own execution count, so ask it. Grepping
        # "N passed" out of a libtest-json stream would find nothing on a run
        # that passed hundreds of tests and widen every derived scope to the
        # full suite -- the precise cost this whole path exists to avoid.
        # An unmeasured stream did not execute anything we can account for,
        # which on a green exit is the widening case too.
        [ "$RUST_MEASURED_STATUS" != "measured" ] || [ "$RUST_MEASURED_TOTAL" -eq 0 ]
        return
    fi
    local total
    total=$( { grep -Eo '[0-9]+ passed' "$TEST_TMPFILE" || true; } | awk '{s+=$1} END {print s+0}' )
    [ "$total" -eq 0 ]
}

rust_build_test_command
rust_execute_test_run "$@"

# A derived scope that selects zero tests is a scope-derivation gap, not a
# failing test suite: the filter is built from changed file paths, so a module
# mounted with `#[path]` (or any future derivation gap) compiles a filter that
# matches nothing. Failing there reports a red build for code that was never
# executed. Widen to the full suite once instead, so the worst case is a slow
# pass rather than a false failure.
if [ "$TEST_EXIT" -eq 0 ] \
    && [ -n "${HOMEBOY_CHANGED_TEST_FILES:-}" ] \
    && [ "$SCOPE_KIND" != "workspace" ] && [ "$SCOPE_KIND" != "full" ] \
    && rust_run_executed_no_tests; then
    echo ""
    echo "Derived test scope executed no tests; re-running the full test command."
    rm -f "$TEST_TMPFILE"
    if [ -n "${RUST_NEXTEST_EVENTS:-}" ]; then
        rm -f "$RUST_NEXTEST_EVENTS" "${RUST_NEXTEST_EVENTS}.complete"
    fi
    RUST_NEXTEST_EVENTS=""

    TEST_ARGS=(
        test
        --manifest-path "${PROJECT_PATH}/Cargo.toml"
        --workspace
    )
    SCOPE_KIND="full"
    WORKSPACE_SELECTION="--workspace (all members)"
    echo "Rust test invocation: cargo ${TEST_ARGS[*]}"
    SCOPE_JSON="$(printf '%s' "$SCOPE_JSON" | jq -c '.kind = "full" | .args = [] | .reason = "Derived scope executed no tests; widened to the full test command."')"
    rust_build_test_command
    rust_execute_test_run "$@"
fi

TEST_OUTPUT=$(cat "$TEST_TMPFILE")

# A measured failure is a failure even if the runner exited zero. The counts are
# the evidence and the exit code is a summary of it; when they disagree, trust
# the evidence rather than let a red suite through on a green code.
if [ "$NEXTEST_MEASURED" = "1" ] && [ "$TEST_EXIT" -eq 0 ] && [ "$RUST_MEASURED_FAILED" -gt 0 ]; then
    echo "Rust nextest reported ${RUST_MEASURED_FAILED} failed test(s) with a zero exit code; treating the run as failed." >&2
    TEST_EXIT=1
fi

# The cargo summary line does not exist in a libtest-json stream, so a measured
# run reports the counts it derived instead of grepping for a line that is
# structurally absent.
rust_test_summary_line() {
    if [ "$NEXTEST_MEASURED" = "1" ]; then
        [ "$RUST_MEASURED_STATUS" = "measured" ] || return 0
        printf 'test result: %s. %s passed; %s failed; %s ignored' \
            "$([ "$RUST_MEASURED_FAILED" -eq 0 ] && printf 'ok' || printf 'FAILED')" \
            "$RUST_MEASURED_PASSED" "$RUST_MEASURED_FAILED" "$RUST_MEASURED_SKIPPED"
        return 0
    fi
    echo "$TEST_OUTPUT" | grep -E "^test result:" | tail -1 || true
}

if [ $TEST_EXIT -eq 0 ]; then
    # Extract test summary line
    SUMMARY=$(rust_test_summary_line)
    if [ -n "$SUMMARY" ]; then
        echo ""
        echo "$SUMMARY"
    fi
    echo ""
    echo "Rust tests passed"
    rm -f "$TEST_TMPFILE"
    if [ -n "${RUST_NEXTEST_EVENTS:-}" ]; then
        rm -f "$RUST_NEXTEST_EVENTS" "${RUST_NEXTEST_EVENTS}.complete"
    fi
else
    # Extract failure details
    SUMMARY=$(rust_test_summary_line)
    FAILURES=$(echo "$TEST_OUTPUT" | grep -E "^---- .* ----$|^test .* FAILED$" || true)

    if [ -n "$SUMMARY" ]; then
        echo ""
        echo "$SUMMARY"
    fi

    if [ "$NEXTEST_MEASURED" = "1" ]; then
        # The identities came out of the event stream, so reuse the shard path's
        # evidence writer rather than re-deriving them by scraping cargo-shaped
        # text that a libtest-json run never produced.
        RUST_FAILURE_INVENTORY=""
        if [ -n "${RUST_MEASURED_FAILED_NAMES:-}" ] && homeboy_runner_harness_temp RUST_FAILURE_INVENTORY "homeboy-rust-nextest-inventory.XXXXXX"; then
            python3 "${EXTENSION_PATH}/scripts/test-shard-inventory.py" \
                --project "$PROJECT_PATH" --runner nextest --output "$RUST_FAILURE_INVENTORY" || true
        fi
        rust_merge_failure_evidence "${RUST_MEASURED_FAILED_NAMES:-}" "$RUST_FAILURE_INVENTORY" "${RUST_MEASURED_FAILURE_CONTEXT:-}" || true
    elif homeboy_test_failures_enabled; then
        homeboy_runner_harness_temp TEST_FAILURES_TMP "homeboy-rust-test-failures.XXXXXX"
        homeboy_runner_harness_temp TEST_FAILURE_INVENTORY "homeboy-rust-cargo-inventory.XXXXXX"
        homeboy_runner_harness_temp TEST_FAILURE_MAP "homeboy-rust-cargo-failure-map.XXXXXX"
        python3 "${EXTENSION_PATH}/scripts/test-shard-inventory.py" \
            --project "$PROJECT_PATH" --runner cargo --output "$TEST_FAILURE_INVENTORY" \
            --failure-map-output "$TEST_FAILURE_MAP" || true
        python3 "${EXTENSION_PATH}/scripts/parse-test-failures.py" "$PROJECT_PATH" "$TEST_TMPFILE" "$TEST_FAILURES_TMP" "$TEST_FAILURE_MAP"
        homeboy_test_failures_merge_file "$TEST_FAILURES_TMP"
    fi

    FAILED_STEP="$COMMAND_LABEL"
    FAILURE_REPLAY_MODE="none"
    rm -f "$TEST_TMPFILE"
    if [ -n "${RUST_NEXTEST_EVENTS:-}" ]; then
        rm -f "$RUST_NEXTEST_EVENTS" "${RUST_NEXTEST_EVENTS}.complete"
    fi
    exit $TEST_EXIT
fi

# Detect zero-test runs — only warn if NO test result line shows passed tests.
# Cargo runs multiple test binaries (unit, integration, doc-tests); some may
# legitimately have 0 tests while others have hundreds.
#
# A derived scope has already been widened to the full command by this point,
# so reaching here on a changed-files run means the whole suite executed
# nothing — a real configuration problem rather than a scoping gap.
#
# A measured run already knows its own pass count. Grepping a libtest-json
# stream for "N passed" would find nothing on a fully green suite and fire this
# warning -- and, with HOMEBOY_CHANGED_TEST_FILES set, exit 1 on a run in which
# every test passed.
if [ "$NEXTEST_MEASURED" = "1" ]; then
    TOTAL_PASSED="$RUST_MEASURED_PASSED"
else
    TOTAL_PASSED=$( { echo "$TEST_OUTPUT" | grep -Eo '[0-9]+ passed' || true; } | awk '{s+=$1} END {print s+0}' )
fi
if [ "$TOTAL_PASSED" -eq 0 ]; then
    TEST_FILE_COUNT=$(find "$PROJECT_PATH" -name "*test*" -name "*.rs" -not -path "*/target/*" 2>/dev/null | wc -l | tr -d ' ')
    if [ "$TEST_FILE_COUNT" -gt 0 ]; then
        echo ""
        echo "============================================"
        echo "WARNING: ${COMMAND_LABEL} ran 0 tests"
        echo "============================================"
        echo ""
        echo "Found ${TEST_FILE_COUNT} test files but no tests were executed."
        echo "This may indicate a configuration issue."
        if [ -n "${HOMEBOY_CHANGED_TEST_FILES:-}" ]; then
            FAILED_STEP="$COMMAND_LABEL"
            FAILURE_REPLAY_MODE="none"
            rm -f "$TEST_TMPFILE"
            exit 1
        fi
    fi
fi

rm -f "$TEST_TMPFILE"
