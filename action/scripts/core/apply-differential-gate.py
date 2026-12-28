#!/usr/bin/env python3
"""Downgrade lint/test failures when PR metrics do not exceed base metrics."""

from __future__ import annotations

import json
import os
import re
import sys
from collections import deque
from hashlib import sha256
from typing import Any


def read_json(path: str) -> dict[str, Any] | None:
    try:
        with open(path, "r", encoding="utf-8") as handle:
            payload = json.load(handle)
        return payload if isinstance(payload, dict) else None
    except (OSError, json.JSONDecodeError):
        return None


def unwrap(payload: dict[str, Any] | None) -> dict[str, Any]:
    if not payload:
        return {}
    if "success" in payload and isinstance(payload.get("data"), dict):
        return payload["data"]
    return payload


def test_count(payload: dict[str, Any] | None) -> int | None:
    data = unwrap(payload)
    counts = data.get("test_counts", {}) if isinstance(data, dict) else {}
    if isinstance(counts, dict):
        failed = int(counts.get("failed", 0) or 0)
        errors = int(counts.get("errors", 0) or 0)
        if failed or errors or any(key in counts for key in ("failed", "errors")):
            return failed + errors

    failed_tests = data.get("failed_tests", []) if isinstance(data, dict) else []
    if isinstance(data, dict) and "failed_tests" in data and isinstance(failed_tests, list):
        return len(failed_tests)

    summary = data.get("summary", {}) if isinstance(data, dict) else {}
    if isinstance(summary, dict) and isinstance(summary.get("failures"), int):
        return int(summary["failures"])

    return None


def lint_count(payload: dict[str, Any] | None) -> int | None:
    data = unwrap(payload)
    if not isinstance(data, dict):
        return None

    for key in ("lint_findings", "findings", "violations", "top_violations"):
        items = data.get(key)
        if isinstance(items, list):
            return len(items)

    summary = data.get("summary")
    if isinstance(summary, dict):
        for key in ("findings", "failures", "errors"):
            value = summary.get(key)
            if isinstance(value, int):
                return int(value)

    return None


def quality_base_command(command: str) -> str:
    parts = command.split()
    if len(parts) == 1 and parts[0] in {"lint", "test"}:
        return parts[0]
    if len(parts) >= 2 and parts[0] == "review" and parts[1] in {"lint", "test"}:
        return parts[1]
    return ""


def changed_scope_introduced_count(payload: dict[str, Any] | None) -> int | None:
    data = unwrap(payload)
    changed_since = data.get("changed_since", {}) if isinstance(data, dict) else {}
    if not isinstance(changed_since, dict):
        return None

    value = changed_since.get("introduced_failures")
    return int(value) if isinstance(value, int) else None


def output_stem(command: str) -> str:
    return re.sub(r"[^\w.-]+", "-", command).strip("-") or "homeboy-output"


def test_evidence_command_identity(command: str) -> str:
    parts = command.split()
    if len(parts) >= 2 and parts[:2] == ["review", "test"]:
        return "review test"
    if parts and parts[0] == "test":
        return "test"
    return command.strip()


# How a metric was derived. The distinction is load-bearing for the zero guard
# in main(): zero means opposite things depending on provenance.
#
#   SCOPED -- `changed_since.introduced_failures`. A deliberate
#             measurement of what *this change* introduced. Zero is the
#             success case: the repository may be red, but the candidate added
#             nothing to it. This is the entire point of changed-scope gating.
#   TOTAL  -- a raw count of everything the command found. Zero here, on a
#             command that nonetheless failed or timed out, is not a
#             measurement of success; it means the failure went uncounted.
SCOPED = "scoped"
TOTAL = "total"


def metric_for(command: str, directory: str) -> tuple[int | None, str | None]:
    base_command = quality_base_command(command)
    payload = read_json(os.path.join(directory, f"{output_stem(command)}.json"))
    scoped_count = changed_scope_introduced_count(payload)
    if scoped_count is not None:
        return scoped_count, SCOPED
    if base_command == "lint":
        value = lint_count(payload)
    elif base_command == "test":
        value = test_count(payload)
    else:
        return None, None
    return (value, TOTAL) if value is not None else (None, None)


def compared_baseline_drift(command: str, directory: str) -> bool | None:
    """Whether the command's own merge-base comparison found new findings.

    `homeboy review lint --changed-since` lints the changed files at the merge
    base itself and records the result as `baseline_comparison` with
    `baseline_provenance.compared`. That is a complete differential measurement
    of this change, so it can decide the verdict when the action's separate
    baseline run produced no measurement. Returns None when no compared
    baseline is present.
    """
    data = unwrap(read_json(os.path.join(directory, f"{output_stem(command)}.json")))
    comparison = data.get("baseline_comparison")
    provenance = data.get("baseline_provenance")
    if not isinstance(comparison, dict) or not isinstance(provenance, dict) or provenance.get("compared") is not True:
        return None
    drift = comparison.get("drift_increased")
    return drift if isinstance(drift, bool) else None


def lint_tool_error(command: str, directory: str) -> str | None:
    """Why the candidate's lint has a tool error, or None when it has none.

    An analyzer that never ran measured nothing, so its failure is neither a
    finding count to compare nor something a red baseline can excuse. An
    unmeasurable comparison base (`baseline_invalid`) is not a candidate tool
    error and keeps the count-based verdict. See Extra-Chill/homeboy#20852.
    """
    if quality_base_command(command) != "lint":
        return None
    data = unwrap(read_json(os.path.join(directory, f"{output_stem(command)}.json")))
    failure = data.get("failure")
    failure = failure if isinstance(failure, dict) else {}
    summary = str(failure.get("summary") or "the lint runner failed")
    if failure.get("category") == "infrastructure":
        return summary
    producers = data.get("producer_summaries")
    errored = [
        str(item.get("tool"))
        for item in (producers if isinstance(producers, list) else [])
        if isinstance(item, dict) and item.get("status") == "error"
    ]
    return f"{', '.join(errored)} did not run: {summary}" if errored else None


def base_command_status(command: str, base_dir: str) -> dict[str, Any]:
    status = read_json(os.path.join(base_dir, "baseline-status.json"))
    if not isinstance(status, dict):
        return {}
    value = status.get(command)
    return value if isinstance(value, dict) else {}


def test_outcomes(command: str, directory: str) -> tuple[str, set[str] | None, set[str] | None]:
    """Read Homeboy-owned per-test outcome and inventory sidecars.

    The inventory makes an empty failure set meaningful. Outcome evidence names
    only failures observed by the adapter; it never invents pass or skip facts.
    Failed IDs stay precise even when the inventory plans coarser units: a new
    failing method in an already-failing test file is still a new failure.
    """
    state, inventory_ids, failed_ids, _units = test_outcomes_with_units(command, directory)
    return state, inventory_ids, failed_ids


def failed_test_units(command: str, directory: str) -> dict[str, str] | None:
    """Map each validated failed test ID to the inventory unit that contains it.

    Runners whose inventory is file-granular (WordPress PHPUnit) report failures
    as `Class::method` and bind them to their planned file through the outcome
    sidecar's `failed_test_units`; exact-ID runners map each failure to itself.
    Use this whenever a failure must be turned into something to run again.
    Returns None unless the evidence is complete. See Extra-Chill/homeboy#18425.
    """
    state, _inventory_ids, failed_ids, units = test_outcomes_with_units(command, directory)
    if state != "complete" or failed_ids is None or units is None:
        return None
    return {identity: units.get(identity, identity) for identity in failed_ids}


def test_outcomes_with_units(
    command: str, directory: str
) -> tuple[str, set[str] | None, set[str] | None, dict[str, str] | None]:
    stem = output_stem(command)
    evidence_command = test_evidence_command_identity(command)
    outcomes = read_json(os.path.join(directory, f"{stem}.test-outcomes.json"))
    inventory = read_json(os.path.join(directory, f"{stem}.test-inventory.json"))
    if outcomes is None or inventory is None:
        return "missing", None, None, None
    tests = inventory.get("tests") if isinstance(inventory, dict) else None
    failed_ids = outcomes.get("failed_test_ids") if isinstance(outcomes, dict) else None
    provenance = ("runner", "runner_fingerprint", "workspace_fingerprint", "execution_fingerprint")
    if (
        not isinstance(outcomes, dict)
        or not isinstance(inventory, dict)
        or outcomes.get("schema") != "homeboy/test-outcomes/v1"
        or inventory.get("schema") != "homeboy/test-inventory/v1"
        or outcomes.get("command") != evidence_command
        or inventory.get("command") != evidence_command
        or any(not isinstance(inventory.get(key), str) or not inventory[key] for key in provenance)
        or any(not isinstance(outcomes.get(key), str) or outcomes[key] != inventory[key] for key in provenance)
        or not isinstance(inventory.get("inventory_fingerprint"), str)
        or not isinstance(outcomes.get("inventory_fingerprint"), str)
        or outcomes["inventory_fingerprint"] != inventory["inventory_fingerprint"]
        or not isinstance(tests, list)
        or not isinstance(failed_ids, list)
    ):
        return "invalid", None, None, None
    # Optional and additive: failures reported more precisely than the planned
    # unit name the inventory entry that contains them (#18425).
    units = outcomes.get("failed_test_units", {})
    if not isinstance(units, dict) or any(
        not isinstance(key, str) or not key or not isinstance(value, str) or not value
        for key, value in units.items()
    ):
        return "invalid", None, None, None
    inventory_ids = [item.get("id") for item in tests if isinstance(item, dict)]
    inventory_set = set(inventory_ids)
    if (
        len(inventory_ids) != len(tests)
        # An empty inventory is valid: a changed-scope run can correctly select
        # zero tests (Extra-Chill/homeboy#15022). It yields an empty failure set.
        or any(not isinstance(value, str) or not value for value in inventory_ids + failed_ids)
        or len(inventory_set) != len(inventory_ids)
        or len(set(failed_ids)) != len(failed_ids)
        # Every failure is bound to exactly one inventory unit: itself, or the
        # unit its mapping names. A mapping never shadows an inventory ID.
        or any(
            (identity in inventory_set) == (identity in units)
            for identity in failed_ids
        )
        or not set(units).issubset(failed_ids)
        or not set(units.values()).issubset(inventory_set)
    ):
        return "invalid", None, None, None
    canonical_inventory = {
        "command": evidence_command,
        "execution_fingerprint": inventory["execution_fingerprint"],
        "runner": inventory["runner"],
        "runner_fingerprint": inventory["runner_fingerprint"],
        "schema": "homeboy/test-inventory/v1",
        "tests": [{"id": identity} for identity in sorted(inventory_ids)],
        "workspace_fingerprint": inventory["workspace_fingerprint"],
    }
    expected_fingerprint = sha256(
        json.dumps(canonical_inventory, sort_keys=True, separators=(",", ":")).encode("utf-8")
    ).hexdigest()
    if (
        any(len(inventory[key]) != 64 or any(char not in "0123456789abcdef" for char in inventory[key]) for key in ("runner_fingerprint", "workspace_fingerprint", "execution_fingerprint", "inventory_fingerprint"))
        or inventory["inventory_fingerprint"] != expected_fingerprint
    ):
        return "invalid", None, None, None
    return "complete", inventory_set, set(failed_ids), dict(units)


def test_evidence_defect(command: str, directory: str) -> str | None:
    """The producer's own account of why its sidecars are not evidence.

    Homeboy writes `{"invalid_evidence": {"type": ..., "reason": ...}}` in place
    of the outcome/inventory bodies when the run could not produce them, and that
    reason names the failing producer or field. Reading it costs nothing and is
    the difference between "the sidecars are malformed" -- which sent
    `Extra-Chill/extrachill-users#377` through two identical rerun cycles with
    nothing to act on -- and naming the defect. See Extra-Chill/homeboy#13494.
    """
    stem = output_stem(command)
    for suffix in ("test-outcomes", "test-inventory"):
        payload = read_json(os.path.join(directory, f"{stem}.{suffix}.json"))
        declared = payload.get("invalid_evidence") if isinstance(payload, dict) else None
        reason = declared.get("reason") if isinstance(declared, dict) else None
        if isinstance(reason, str) and reason.strip():
            return reason.strip()
    return None


def failure_detail_names(command: str, directory: str) -> tuple[set[str] | None, str | None]:
    """Failed test names from the command's own failure details, when complete.

    This is the presentation fallback for naming new failures when per-test
    outcome evidence is unusable. It never decides a verdict. The names count
    only when they account for every reported failure: a capped or partial list
    would make a pre-existing failure look new. Returns the name set, or None
    plus the reason the details cannot be used. See Extra-Chill/homeboy#18363.
    """
    payload = read_json(os.path.join(directory, f"{output_stem(command)}.json"))
    if payload is None:
        return None, "structured output is missing"
    count = test_count(payload)
    if count is None:
        return None, "structured output has no failure count"
    summary = unwrap(payload).get("summary")
    failures = summary.get("failures") if isinstance(summary, dict) else None
    if not isinstance(failures, list):
        failures = []
    names = [item.get("test_name") if isinstance(item, dict) else None for item in failures]
    if any(not isinstance(name, str) or not name.strip() or name.strip() == "unknown test" for name in names):
        return None, "failure details include an unnamed test"
    unique = {name.strip() for name in names}
    if len(unique) != count:
        return None, f"failure details name {len(unique)} of {count} failed test(s)"
    return unique, None


def new_failed_tests_unavailable_reason(command: str, current_dir: str, base_dir: str) -> str:
    """Say why no failed test IDs could be compared, naming each unusable source."""
    parts = []
    for label, directory in (("candidate", current_dir), ("baseline", base_dir)):
        evidence = test_outcomes(command, directory)[0]
        if evidence != "complete":
            defect = test_evidence_defect(command, directory)
            parts.append(f"{label} per-test outcomes {evidence}" + (f" ({defect})" if defect else ""))
    for label, directory in (("candidate", current_dir), ("baseline", base_dir)):
        names, reason = failure_detail_names(command, directory)
        if names is None:
            parts.append(f"{label} {reason}")
    detail = "; ".join(parts) if parts else "no comparable failed test evidence"
    return f"New failing test IDs are unavailable: {detail}."


def annotate_test_verdict(command: str, verdict: dict[str, Any], current_dir: str, base_dir: str) -> None:
    """Name the new failing tests, or say why they cannot be named."""
    if "new_failed_tests" in verdict:
        verdict["new_failed_tests_basis"] = "per_test_outcomes"
        return
    current, _ = failure_detail_names(command, current_dir)
    baseline, _ = failure_detail_names(command, base_dir)
    if current is not None and baseline is not None:
        verdict["new_failed_tests"] = sorted(current - baseline)
        verdict["new_failed_tests_basis"] = "failure_details"
        return
    verdict["new_failed_tests_unavailable_reason"] = new_failed_tests_unavailable_reason(
        command, current_dir, base_dir
    )


DIFFERENTIAL_GATE_KEYS = (
    "status",
    "new_findings",
    "baseline_findings",
    "new_failed_tests",
    "new_failed_tests_basis",
    "new_failed_tests_unavailable_reason",
    "reason",
)


def record_differential_in_output(command: str, verdict: dict[str, Any], current_dir: str) -> None:
    """Copy the test verdict into the command's own JSON as `differential_gate`.

    Reviewers open `review-test.json` first. Without this the artifact held
    only totals, so a differential "1 new finding" could not be traced to a
    test without downloading raw runner output.
    """
    path = os.path.join(current_dir, f"{output_stem(command)}.json")
    payload = read_json(path)
    if payload is None:
        return
    target = payload["data"] if "success" in payload and isinstance(payload.get("data"), dict) else payload
    target["differential_gate"] = {key: verdict[key] for key in DIFFERENTIAL_GATE_KEYS if key in verdict}
    try:
        with open(path, "w", encoding="utf-8") as handle:
            json.dump(payload, handle, indent=2)
    except OSError:
        pass


RETRY_SCHEMA = "homeboy/test-retry/v1"


def retry_evidence(command: str, directory: str) -> dict[str, Any] | None:
    """Read the optional retry sidecar written by retry-introduced-test-failures.sh.

    Absence is the common case -- most commands, and most test runs even when
    retry is enabled, never produce one -- and means no retry was attempted.
    Callers must fall back to the pre-retry verdict, never treat a missing or
    malformed sidecar as "retried and still failing": that would let a
    producer bug silently manufacture new blocking failures instead of simply
    not helping. See Extra-Chill/homeboy#14984.
    """
    stem = output_stem(command)
    payload = read_json(os.path.join(directory, f"{stem}.test-retry.json"))
    if not isinstance(payload, dict):
        return None
    flaky = payload.get("flaky")
    still_failing = payload.get("still_failing")
    infrastructure = payload.get("infrastructure_errors", [])
    if (
        payload.get("schema") != RETRY_SCHEMA
        or payload.get("command") != test_evidence_command_identity(command)
        or not isinstance(flaky, list)
        or not isinstance(still_failing, list)
        or not isinstance(infrastructure, list)
        or any(not isinstance(value, str) or not value for value in flaky + still_failing)
        or any(not isinstance(value, str) or not value for value in infrastructure)
    ):
        return None
    return payload


def invalid_evidence_detail(command: str, sides: list[tuple[str, str, str]]) -> str:
    """Name the invalid side(s), and why, when the producer said why."""
    described = []
    for label, directory, evidence in sides:
        if evidence != "invalid":
            continue
        reason = test_evidence_defect(command, directory)
        described.append(f"{label}: {reason}" if reason else label)
    return f" ({'; '.join(described)})" if described else ""


def shared_test_evidence_defect(command: str, current_dir: str, base_dir: str) -> str | None:
    """Return a producer-declared defect only when both sides report it exactly."""
    current = test_evidence_defect(command, current_dir)
    baseline = test_evidence_defect(command, base_dir)
    return current if current and current == baseline else None


def command_label(command: str, metadata: dict[str, Any]) -> str:
    full = metadata.get("command")
    if isinstance(full, str) and full:
        return full
    return f"homeboy {command}"


def command_failed(metadata: dict[str, Any]) -> bool:
    if metadata.get("status") == "fail":
        return True
    try:
        return int(metadata.get("exit_code") or 0) != 0
    except (TypeError, ValueError):
        return False


def emit_introduced(command: str, current_dir: str, base_dir: str) -> int:
    """Print the candidate-only failed test identities for one command.

    A retry orchestrator (retry-introduced-test-failures.sh) calls this
    before it has a live workspace to retry anything in, so it knows exactly
    which identities are worth the cost of a checkout and a rebuild, and
    which runner produced them. This reuses the same `test_outcomes()`
    validation the gate itself relies on, rather than re-deriving it in
    shell. See Extra-Chill/homeboy#14984.
    """
    current_evidence, _current_inventory, current_failed = test_outcomes(command, current_dir)
    base_evidence, _base_inventory, base_failed = test_outcomes(command, base_dir)
    if current_evidence != "complete" or base_evidence != "complete" or current_failed is None or base_failed is None:
        print(json.dumps({"introduced": [], "runner": None}, separators=(",", ":")))
        return 0

    runner: str | None = None
    payload = read_json(os.path.join(current_dir, f"{output_stem(command)}.test-outcomes.json"))
    if isinstance(payload, dict) and isinstance(payload.get("runner"), str):
        runner = payload["runner"]

    introduced = sorted(current_failed - base_failed)
    print(json.dumps({"introduced": introduced, "runner": runner}, separators=(",", ":")))
    return 0


def main() -> int:
    if len(sys.argv) == 5 and sys.argv[1] == "--emit-introduced":
        return emit_introduced(sys.argv[2], sys.argv[3], sys.argv[4])

    if len(sys.argv) not in {4, 5}:
        print(
            "usage: apply-differential-gate.py RESULTS_JSON CURRENT_DIR BASE_DIR [CANDIDATE_LOG_DIR]\n"
            "       apply-differential-gate.py --emit-introduced COMMAND CURRENT_DIR BASE_DIR",
            file=sys.stderr,
        )
        return 2

    results = json.loads(sys.argv[1] or "{}")
    current_dir = sys.argv[2]
    base_dir = sys.argv[3]
    log_dir = sys.argv[4] if len(sys.argv) == 5 else current_dir

    if not isinstance(results, dict):
        print(sys.argv[1])
        return 0

    adjusted = dict(results)
    comment_verdicts: dict[str, Any] = {}
    for command, status in list(adjusted.items()):
        base_command = quality_base_command(command)
        # A timeout is admitted here so that a candidate which ran out of clock
        # can still be recognised as pre-existing when the baseline ran out of
        # clock too. Before this, `timeout` skipped the gate entirely and stayed
        # a hard red even when main was equally unable to finish, which is the
        # one thing differential gating exists to rule out.
        if status not in {"pass", "fail", "timeout"}:
            continue

        current_count, current_kind = metric_for(command, current_dir)
        baseline_count, _ = metric_for(command, base_dir)
        introduced_count = None
        if status == "pass":
            introduced_count = 0
        elif current_count is not None and baseline_count is not None:
            introduced_count = (current_count if current_kind == SCOPED
                                else max(0, current_count - baseline_count))
        comment_verdicts[command] = {
            "new_findings": introduced_count,
            "baseline_findings": baseline_count,
        }
        if status == "pass":
            continue

        timed_out = status == "timeout"
        diagnostic = ""
        if status == "fail":
            try:
                with open(os.path.join(log_dir, f"{output_stem(command)}.log"),
                          encoding="utf-8", errors="replace") as handle:
                    diagnostic = "".join(deque(handle, maxlen=10)).rstrip()
            except OSError:
                pass
            # The wrapper appends this verdict after the producer's output.
            # Findings describe the producer, not whether its cleanup passed.
            last_line = diagnostic.rsplit("\n", 1)[-1]
            if last_line.startswith(f"homeboy {command}: containment failed (exit code 125):"):
                comment_verdicts[command]["diagnostic"] = last_line
                continue

        current, current_kind = metric_for(command, current_dir)
        base, _base_kind = metric_for(command, base_dir)
        base_metadata = base_command_status(command, base_dir)
        base_failed = command_failed(base_metadata)
        base_structured = base_metadata.get("structured_output") is True

        tool_error = lint_tool_error(command, current_dir) if status == "fail" else None
        if tool_error:
            comment_verdicts[command]["reason"] = tool_error
            print(
                f"::error::Differential gate kept {command} failed: {tool_error}",
                file=sys.stderr,
            )
            continue

        # Explicit execution success is stronger than absent/zero metrics.
        # Do not infer a healthy baseline merely from missing failure evidence.
        baseline_passed = base_metadata.get("status") == "pass" and base_metadata.get("exit_code") == 0
        unattributed = current is None or (current == 0 and current_kind != SCOPED)
        if base_command == "test":
            unattributed = test_outcomes(command, current_dir)[0] == "missing"
        if status == "fail" and baseline_passed and unattributed:
            comment_verdicts[command]["introduced_failure"] = True
            if diagnostic:
                comment_verdicts[command]["diagnostic"] = diagnostic
            continue

        if base_command not in {"lint", "test"}:
            continue

        if base_command == "test":
            current_evidence, current_inventory, current_failed = test_outcomes(command, current_dir)
            base_evidence, base_inventory, base_failed = test_outcomes(command, base_dir)
            if "invalid" in {current_evidence, base_evidence}:
                shared_defect = None
                if current_evidence == base_evidence == "invalid":
                    shared_defect = shared_test_evidence_defect(command, current_dir, base_dir)
                if shared_defect:
                    adjusted[command] = "inconclusive"
                    comment_verdicts[command]["reason"] = (
                        "Candidate and baseline declared the same test evidence producer defect: "
                        f"{shared_defect}."
                    )
                    run_id = os.environ.get("GITHUB_RUN_ID", "").strip()
                    retry = f" Retry after repairing the producer: gh run rerun {run_id} --failed." if run_id else ""
                    print(
                        f"::warning::Differential gate marked {command} inconclusive: candidate and baseline "
                        f"declared the same test evidence producer defect: {shared_defect}.{retry}",
                        file=sys.stderr,
                    )
                    continue
                adjusted[command] = "invalid_evidence"
                detail = invalid_evidence_detail(
                    command,
                    [
                        ("candidate", current_dir, current_evidence),
                        ("baseline", base_dir, base_evidence),
                    ],
                )
                print(
                    f"::error::Differential gate rejected {command}: type=invalid_evidence; "
                    "Homeboy per-test outcome/inventory sidecars are malformed, duplicate, or "
                    f"provenance-mismatched{detail}.",
                    file=sys.stderr,
                )
                continue
            if current_evidence != "complete" or base_evidence != "complete":
                adjusted[command] = "no_comparable_evidence"
                print(
                    f"::error::Differential gate rejected {command}: type=no_comparable_evidence; "
                    "both failed phases require complete Homeboy per-test outcome and inventory sidecars.",
                    file=sys.stderr,
                )
                continue
            assert current_inventory is not None and current_failed is not None
            assert base_inventory is not None and base_failed is not None
            if not current_failed:
                adjusted[command] = "invalid_evidence"
                print(
                    f"::error::Differential gate rejected {command}: type=invalid_evidence; "
                    "the candidate command failed but its complete outcome evidence contains no failed identity.",
                    file=sys.stderr,
                )
                continue
            candidate_only_inventory = current_inventory - base_inventory
            baseline_only_inventory = base_inventory - current_inventory
            introduced = current_failed - base_failed

            # Before blaming the PR for these, honor evidence that they were
            # retried in isolation and passed. A test present in `flaky` but
            # not in `introduced` (already excluded by the baseline, or by a
            # producer that retried something out of scope) changes nothing
            # here -- only confirmed candidate-only identities are eligible
            # for exclusion. See Extra-Chill/homeboy#14984.
            retry = retry_evidence(command, current_dir)
            if retry is not None:
                flaky = set(retry.get("flaky", [])) & introduced
                if flaky:
                    introduced = introduced - flaky
                    print(
                        f"::warning::Differential gate marked {len(flaky)} candidate-only failed "
                        f"test identity(s) for {command} flaky: passed on retry and excluded from "
                        f"introduced-failure attribution: {', '.join(sorted(flaky))}.",
                        file=sys.stderr,
                    )

            comment_verdicts[command]["new_findings"] = len(introduced)
            comment_verdicts[command]["new_failed_tests"] = sorted(introduced)
            if introduced:
                infrastructure = set(retry.get("infrastructure_errors", [])) & introduced if retry else set()
                if infrastructure:
                    adjusted[command] = "invalid_evidence"
                    print(
                        f"::error::Differential gate rejected {command}: type=invalid_evidence; "
                        f"retry infrastructure could not establish exact outcomes for: {', '.join(sorted(infrastructure))}. "
                        "Inspect retained test-retry attempt logs; this is not confirmed introduced-failure attribution.",
                        file=sys.stderr,
                    )
                    continue
                print(
                    f"::error::Differential gate rejected {command}: {len(introduced)} candidate-only "
                    f"failed test identity(s): {', '.join(sorted(introduced))}.",
                    file=sys.stderr,
                )
                continue
            adjusted[command] = "baseline_red"
            if candidate_only_inventory:
                print(
                    f"::notice::Differential gate admitted {len(candidate_only_inventory)} "
                    f"passing candidate-only test identity(s) for {command}.",
                    file=sys.stderr,
                )
            if baseline_only_inventory:
                print(
                    f"::warning::Differential gate marked {command} baseline_red: "
                    f"{len(baseline_only_inventory)} baseline-only inventory identity(s) drifted or were flaky; "
                    "they were excluded from introduced-failure attribution.",
                    file=sys.stderr,
                )
            else:
                print(
                    f"::warning::Differential gate marked {command} baseline_red: all candidate failed identities reproduce on the baseline.",
                    file=sys.stderr,
                )
            continue

        if base_failed and (base is None or not base_structured):
            # `baseline_red` asserts something specific: this failure is
            # pre-existing. That claim needs an observation on the candidate
            # side to rest on -- "the same thing is wrong on main" presumes we
            # know what is wrong here.
            #
            # When the candidate also produced no measurement, there is no such
            # observation. A double timeout is the concrete case: both sides ran
            # out of clock, neither wrote counts, and nothing at all is known
            # about the command. Reporting that as `baseline_red` overstates it,
            # and it is indistinguishable in the results JSON from a genuine
            # measured-and-unchanged failure.
            #
            # `no_measurement` is deliberately non-blocking, exactly like
            # `baseline_red`: a candidate is still not answerable for an
            # infrastructure condition it did not cause, which is the decision
            # the "timeout that also times out on the baseline" case encodes.
            # This only stops the two states from being reported as one, so the
            # absence of evidence is visible and countable rather than dressed
            # up as a diagnosis. See Extra-Chill/homeboy#10999.
            if timed_out or current is None:
                adjusted[command] = "no_measurement"
                print(
                    f"::warning::Differential gate marked {command} no_measurement: neither the candidate nor the baseline produced comparable counts (baseline command `{command_label(command, base_metadata)}` exited {base_metadata.get('exit_code', 'unknown')}). Nothing is known about this command -- this is not evidence that the failure is pre-existing.",
                    file=sys.stderr,
                )
                continue

            adjusted[command] = "baseline_red"
            print(
                f"::warning::Differential gate marked {command} baseline_red: baseline command `{command_label(command, base_metadata)}` exited {base_metadata.get('exit_code', 'unknown')} before comparable counts were available",
                file=sys.stderr,
            )
            continue

        # Past this point the baseline is healthy, so an incomplete candidate
        # run is the candidate's problem and must keep blocking.
        #
        # This guard must precede every count-based branch below. Counts from a
        # suite that was killed mid-run are not comparable to counts from one
        # that finished: a timeout typically reports *fewer* failures than the
        # baseline (often zero, because the results sidecar was never written),
        # so `current <= base` would read as an improvement and silently mark
        # the command `pass`. Turning "the suite never finished" into a green
        # gate is a strictly worse failure than the false red this change
        # exists to remove. `inconclusive` is equally wrong here -- it only
        # warns, and a timeout against a healthy baseline is actionable.
        if timed_out:
            print(
                f"::error::Differential gate kept {command} as timeout: the candidate run did not "
                f"finish, so its counts are not comparable to the baseline. Raise the command's "
                f"execution budget or reduce suite duration; do not read this as a test failure.",
                file=sys.stderr,
            )
            continue

        if base is None:
            drift = compared_baseline_drift(command, current_dir)
            if drift is True:
                print(
                    f"::error::Differential gate rejected {command}: the baseline run produced no "
                    f"measurement, but the command's own merge-base comparison found new findings.",
                    file=sys.stderr,
                )
                continue
            if drift is False:
                comment_verdicts[command]["new_findings"] = 0
                adjusted[command] = "baseline_red"
                print(
                    f"::warning::Differential gate marked {command} baseline_red: the command's own "
                    f"merge-base comparison found no new findings; every finding is pre-existing.",
                    file=sys.stderr,
                )
                continue

        if current is None or base is None:
            adjusted[command] = "inconclusive"
            print(
                f"::warning::Differential gate marked {command} inconclusive: current={current if current is not None else 'unavailable'} base={base if base is not None else 'unavailable'}",
                file=sys.stderr,
            )
            continue

        if current > base:
            print(
                f"::error::Differential gate rejected {command}: current={current} base={base}",
                file=sys.stderr,
            )
            continue

        # `current == base` with something still red is not an improvement, and
        # `pass` is an actively false statement about it: it renders a green
        # check with no annotation anywhere, so a command that is red on the
        # base branch stays red forever because no run ever reports it.
        # `baseline_red` says the true thing -- this is pre-existing -- and
        # still only warns in enforce-final-status.sh, so no PR that was
        # previously mergeable becomes blocked. See Extra-Chill/homeboy#10657.
        if current == base and base > 0:
            adjusted[command] = "baseline_red"
            print(
                f"::warning::Differential gate marked {command} baseline_red: "
                f"{current} failure(s) reproduce unchanged on the baseline "
                f"(current={current} base={base}). Nothing regressed, but nothing "
                f"improved either -- this command is red on the base branch.",
                file=sys.stderr,
            )
            continue

        # Zero total findings on a command that failed or timed out is not a
        # clean result; it is an uncounted failure. A killed run is the concrete
        # case: the child dies before writing its results sidecar, `test_counts`
        # still carries `failed: 0`, and `0 <= base` would read a suite that
        # never finished as a clean sweep. Compile errors and harness crashes
        # land here too -- the command failed for a reason the counts do not
        # describe, so the counts cannot license a pass.
        #
        # A genuine "fixed the last failure" run cannot reach this branch: it
        # exits 0, is classified `pass` upstream, and never enters the gate.
        #
        # SCOPED is deliberately exempt -- there, zero is the measurement, not
        # the absence of one. See Extra-Chill/homeboy#10685.
        if current == 0 and current_kind != SCOPED:
            adjusted[command] = "inconclusive"
            print(
                f"::warning::Differential gate marked {command} inconclusive: the command "
                f"failed but reported 0 findings/failures (base={base}), so its own failure "
                f"is uncounted. An incomplete, killed, or non-reporting run is never "
                f"accepted as an improvement.",
                file=sys.stderr,
            )
            continue

        adjusted[command] = "pass"
        print(
            f"::notice::Differential gate accepted {command}: current={current} base={base}",
            file=sys.stderr,
        )

    for command, verdict in comment_verdicts.items():
        verdict["status"] = adjusted[command]
        if quality_base_command(command) == "lint":
            candidate = unwrap(read_json(os.path.join(current_dir, f"{output_stem(command)}.json")))
            baseline = unwrap(read_json(os.path.join(base_dir, f"{output_stem(command)}.json")))
            current_items = candidate.get("lint_findings")
            base_items = baseline.get("lint_findings")
            if isinstance(current_items, list) and isinstance(base_items, list):
                fingerprints = {item.get("fingerprint") for item in base_items if isinstance(item, dict)}
                new_items = [item for item in current_items if isinstance(item, dict)
                             and item.get("fingerprint") and item["fingerprint"] not in fingerprints]
                verdict["new_finding_details"] = new_items
                verdict["new_findings"] = len(new_items)
                if new_items and results[command] == "fail" and adjusted[command] in {"pass", "baseline_red"}:
                    verdict["status"] = "fail"
        if adjusted[command] == "inconclusive" and "reason" not in verdict:
            verdict["reason"] = "Differential evidence is missing or insufficient; inspect the gate log for the producer diagnostic."
        if quality_base_command(command) == "test" and results[command] != "pass":
            annotate_test_verdict(command, verdict, current_dir, base_dir)
            record_differential_in_output(command, verdict, current_dir)
    # Retain the gate's verdict for downstream presentation. Consumers must not
    # infer success from raw candidate totals or run the gate a second time.
    with open(os.path.join(current_dir, "differential-comment.json"), "w", encoding="utf-8") as handle:
        json.dump({"schema": "homeboy/differential-comment/v1", "commands": comment_verdicts}, handle)

    print(json.dumps(adjusted, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
