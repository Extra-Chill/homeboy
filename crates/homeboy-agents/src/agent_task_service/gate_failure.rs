//! Stable operator projection of retained deterministic gate failures.
use crate::agent_task_gate::is_materialized_label;
use serde_json::{json, Value};

/// Project the first rejecting gate, including native Lab execution evidence.
/// Successful reports (including accepted inherited failures) are not failures.
///
/// `cancellation` is the Cook's mission cancellation fence
/// ([`crate::agent_task_lifecycle::cook_cancellation_fence`]). A gate that
/// stopped without a verdict under that fence was cancelled, not starved of
/// its environment.
pub fn gate_failure_projection(promotion: &Value, cancellation: Option<&Value>) -> Option<Value> {
    let (index, gate) = first_rejecting_gate(promotion)?;
    Some(project_gate(promotion, index, gate, cancellation))
}

/// Name the mutation independently of the process exit code or output tail.
pub(super) fn workspace_mutation_summary(gate: &Value) -> Option<String> {
    if gate["visibility"] == "private" {
        return None;
    }
    let mutation = &gate["workspace_mutation"];
    if mutation["expected_tree"] == mutation["actual_tree"] {
        return None;
    }
    let paths = mutation["differing_paths"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(|path| path.replace(['\r', '\n'], " "))
        .collect::<Vec<_>>();
    let paths = if paths.is_empty() {
        "unknown paths".into()
    } else {
        paths.join(", ")
    };
    Some(homeboy_core::redaction::redact_string(&format!(
        "{} modified tracked files ({paths}); gates must leave the tree unchanged",
        gate["id"].as_str().unwrap_or("gate"),
    )))
}

/// The retained gate selected by the failure projection.
pub fn first_rejecting_gate(promotion: &Value) -> Option<(usize, &Value)> {
    promotion
        .get("deterministic_gates")?
        .as_array()?
        .iter()
        .enumerate()
        .find(|(_, gate)| {
            matches!(
                gate["status"].as_str(),
                Some("failed" | "failure" | "unavailable" | "deferred")
            ) || (gate["status"] == "accepted_inherited_failure"
                && workspace_mutation_summary(gate).is_some())
        })
}

const GATE_FAILURE_TAIL_LINES: usize = 20;
const GATE_FAILURE_LINE_CHARS: usize = 300;

/// Every failed or `accepted_inherited_failure` gate, projected like
/// [`gate_failure_projection`] but bounded to what a status line needs: the
/// gate, its reason, exit code, a short output tail and the artifact handle
/// of its full output (#19838).
pub fn gate_failure_summaries(promotion: &Value) -> Vec<Value> {
    promotion
        .get("deterministic_gates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, gate)| {
            matches!(
                gate["status"].as_str(),
                Some("failed" | "failure" | "accepted_inherited_failure")
            )
        })
        .map(|(index, gate)| {
            let failure = project_gate(promotion, index, gate, None);
            let mut output = json!({
                "gate": failure["gate"],
                "reason": failure["reason"],
                "command": failure["command"],
                "message": failure["message"],
                "output_tail": failure["output_tail"],
                "error_line": failure["error_line"],
                "artifact": failure["artifact"],
            });
            if let Some(log) = failure.get("log_artifact") {
                output["log_artifact"] = log.clone();
            }
            if let Some(code) = failure.get("exit_code") {
                output["exit_code"] = code.clone();
            }
            output
        })
        .collect()
}

fn project_gate(
    promotion: &Value,
    index: usize,
    gate: &Value,
    cancellation: Option<&Value>,
) -> Value {
    let text = |path: &str| gate.pointer(path).and_then(Value::as_str);
    let inherited = text("/status") == Some("accepted_inherited_failure");
    let unavailable = matches!(text("/status"), Some("unavailable" | "deferred"));
    // A gate whose environment failed before a verdict (a Homeboy setup error,
    // a missing tool, disk exhaustion) is infrastructure, not a candidate
    // failure: its next step is a re-gate, not another provider attempt.
    let environment = text("/failure_evidence/classification") == Some("environment");
    let fenced = cancellation.filter(|_| {
        unavailable || (environment && text("/termination").unwrap_or("completed") == "completed")
    });
    let termination = if text("/termination") == Some("cancelled") || fenced.is_some() {
        "cancelled"
    } else if unavailable {
        "unavailable"
    } else {
        text("/termination")
            .or_else(|| text("/lab_receipt/termination"))
            .unwrap_or("completed")
    };
    let reason = if termination == "cancelled" {
        "cancelled"
    } else if unavailable || (environment && termination == "completed") {
        "gate_environment_unavailable"
    } else if matches!(termination, "timed_out" | "no_progress" | "cancelled") {
        termination
    } else if inherited {
        "accepted_inherited_failure"
    } else if text("/baseline_comparison/result") == Some("baseline_red")
        || promotion["reason_code"] == "baseline_red"
    {
        "baseline_red"
    } else {
        "gate_failed"
    };
    let revealed = text("/visibility") != Some("private")
        || text("/reveal_policy").unwrap_or("full_evidence") == "full_evidence";
    let command = revealed
        .then(|| {
            text("/failure_evidence/command")
                .map(str::to_owned)
                .or_else(|| {
                    gate.get("command").and_then(|command| match command {
                        Value::String(command) => Some(command.clone()),
                        Value::Array(parts) => Some(
                            parts
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(" "),
                        ),
                        _ => None,
                    })
                })
                .map(|command| homeboy_core::redaction::redact_string(&command))
        })
        .flatten();
    let stdout = stream_text(gate, "stdout");
    let stderr = stream_text(gate, "stderr");
    let nested = nested_review_result(stdout);
    let failed_tests = revealed
        .then(|| failed_test_ids(gate, nested.as_ref()))
        .unwrap_or_default();
    let output_tail = revealed.then(|| {
        let combined = match nested.as_ref() {
            // A nested Homeboy review envelope is read structurally: its raw
            // bytes end in the last passing tests, never the failure (#19585).
            Some(nested) => nested.excerpt(&failed_tests, stderr),
            None => [stdout, stderr]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
        };
        let combined = if combined.is_empty() && unavailable && fenced.is_none() {
            text("/lab_receipt/diagnostic/details/diagnostic/details/stderr")
                .or_else(|| text("/lab_receipt/diagnostic/details/stderr"))
                .or_else(|| text("/lab_receipt/diagnostic/message"))
                .unwrap_or("")
                .to_string()
        } else {
            combined
        };
        clean_gate_output(&combined)
    });
    let first_error_line = output_tail.as_deref().and_then(first_error_line);
    let output_tail = output_tail.as_deref().map(meaningful_output_tail);
    let transport = (unavailable && fenced.is_none())
        .then(|| transport_diagnostic(&gate["lab_receipt"]))
        .flatten();
    // A materialized `--verify @file` program is named by its content hash,
    // which means nothing to a reviewer; name the gate by its command instead.
    let label = text("/label").filter(|label| !is_materialized_label(label));
    let gate_name = match (label, command.as_deref()) {
        (Some(label), _) => format!("{label}#{}", index + 1),
        // A multi-line program is not a name; it stays in `command` (#20480).
        (None, Some(command))
            if !command.is_empty() && !command.contains('\n') && text("/label").is_some() =>
        {
            command.to_string()
        }
        _ => format!(
            "{}#{}",
            text("/id")
                .filter(|id| !is_materialized_label(id))
                .unwrap_or("verify"),
            index + 1
        ),
    };
    let cancelled = fenced.map(|fence| {
        json!({
            "actor": fence["actor"].as_str().unwrap_or("operator"),
            "at": fence["cancelled_at"],
            "reason": fence["reason"],
        })
    });
    let mutation = workspace_mutation_summary(gate);
    let message = match (transport, cancelled.as_ref()) {
        (Some(cause), _) => cause["message"].as_str().map(str::to_owned),
        (None, Some(cancel)) => Some(format!(
            "cancelled by {} at {}",
            cancel["actor"].as_str().unwrap_or("operator"),
            cancel["at"].as_str().unwrap_or("unknown time")
        )),
        (None, None) => {
            if let Some(summary) = &mutation {
                Some(summary.clone())
            } else {
                let summary = text("/failure_evidence/summary")
                    .filter(|summary| !summary.trim().is_empty())
                    .map(homeboy_core::redaction::redact_string);
                // An accepted inherited failure is one the baseline shares.
                match (inherited, summary) {
                    (true, Some(summary)) => {
                        Some(format!("the baseline failed the same way: {summary}"))
                    }
                    (true, None) => Some("the baseline failed the same way".to_string()),
                    (false, summary) => summary,
                }
            }
        }
    };
    let error_line = mutation.or_else(|| output_tail.as_deref().and_then(last_error_line));
    let test_counts = revealed
        .then(|| nested.as_ref().and_then(|nested| nested.counts.clone()))
        .flatten();
    let mut failure = json!({
        "gate": gate_name,
        "command": command,
        "failed_tests": failed_tests,
        "test_counts": test_counts,
        "error_code": transport.and_then(|cause| cause["code"].as_str()),
        "message": message,
        "cancellation": cancelled,
        "next_action": transport.and_then(|cause| transport_next_action(cause)),
        "termination": termination,
        "reason": reason,
        "output_tail": output_tail,
        "error_line": error_line,
        "first_error_line": first_error_line,
        "failing_statement": revealed.then(|| text("/failing_statement")).flatten(),
        "artifact": gate.pointer("/lab_receipt/artifact_ref").or_else(|| gate.get("artifact_ref")),
    });
    if let Some(log) = gate.get("log_artifact_ref").filter(|_| revealed) {
        failure["log_artifact"] = log.clone();
    }
    if !unavailable && gate.pointer("/lab_receipt/executed") != Some(&Value::Bool(false)) {
        if let Some(code) = [
            "/exit_code",
            "/lab_receipt/exit_code",
            "/failure_evidence/exit_code",
        ]
        .iter()
        .find_map(|path| gate.pointer(path).and_then(Value::as_i64))
        {
            failure["exit_code"] = json!(code);
        }
    }
    failure
}

fn clean_gate_output(output: &str) -> String {
    let plain = strip_escaped_ansi(&crate::agent_task_review_dossier::plain_text(output));
    homeboy_core::redaction::redact_string(&plain)
}

pub(super) fn first_error_line(output: &str) -> Option<String> {
    let lines = || {
        output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let line = lines()
        .find(|line| is_failure_output_line(line))
        .or_else(|| lines().find(|line| reads_as_error(line)))
        .or_else(|| lines().last())?;
    Some(homeboy_engine_primitives::text::truncate_chars(
        line,
        GATE_ERROR_LINE_MAX_CHARS,
        "…",
    ))
}

pub(super) fn gate_notification_error(output: &str) -> Option<String> {
    first_error_line(&clean_gate_output(output))
}

/// The first line that reads as a failure or error, without falling back to
/// the last output line, so callers can prefer their own fallback.
pub(super) fn recognized_gate_error(output: &str) -> Option<String> {
    let output = clean_gate_output(output);
    let lines = || {
        output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let line = lines()
        .find(|line| is_failure_output_line(line))
        .or_else(|| lines().find(|line| reads_as_error(line)))?;
    Some(homeboy_engine_primitives::text::truncate_chars(
        line,
        GATE_ERROR_LINE_MAX_CHARS,
        "…",
    ))
}

/// Prefer failure headers and their context over later progress/cleanup noise.
/// Reserve space for a JSON verdict even when stderr follows it.
fn meaningful_output_tail(output: &str) -> String {
    let lines = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let verdict = lines.iter().rposition(|line| {
        let line = line.trim();
        line.starts_with('{') && serde_json::from_str::<Value>(line).is_ok_and(|v| v.is_object())
    });
    let mut selected = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if is_failure_output_line(line) {
            let start = index.saturating_sub(1);
            let end = (index + 6).min(lines.len());
            selected.extend(start.max(selected.last().map_or(0, |last| last + 1))..end);
        }
    }
    if selected.is_empty() {
        selected.extend(lines.len().saturating_sub(GATE_FAILURE_TAIL_LINES)..lines.len());
    }
    selected.retain(|index| Some(*index) != verdict);
    let budget = GATE_FAILURE_TAIL_LINES - usize::from(verdict.is_some());
    selected.drain(..selected.len().saturating_sub(budget));
    if let Some(index) = verdict {
        selected.push(index);
        selected.sort_unstable();
    }
    selected
        .into_iter()
        .map(|index| {
            homeboy_engine_primitives::text::truncate_chars(
                lines[index],
                GATE_FAILURE_LINE_CHARS,
                "…",
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_failure_output_line(line: &str) -> bool {
    let line = line.trim_start();
    let lower = line.to_ascii_lowercase();
    // PHPUnit's numbered failures, cargo's test headers, Jest's FAIL and
    // Playwright's failed-test banners all carry names near the assertion.
    line.split_once(") ")
        .is_some_and(|(number, _)| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        || line.starts_with("FAIL")
        || line.starts_with('●')
        || line.starts_with('✘')
        || line.starts_with('×')
        || line.starts_with("---- ") && line.ends_with(" stdout ----")
        || line.starts_with("test ") && line.ends_with(" ... FAILED")
        || lower.starts_with("error:")
        || lower.starts_with("fatal:")
        || lower.starts_with("assertion failed")
}

/// Characters of a gate's [`last_error_line`] kept for a one-line summary.
const GATE_ERROR_LINE_MAX_CHARS: usize = 240;

/// The line of a gate's output tail that names its failure: the last line
/// reading as an error, else the last non-empty line.
fn last_error_line(tail: &str) -> Option<String> {
    let lines = tail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let line = lines
        .iter()
        .rev()
        .find(|line| reads_as_error(line))
        .or_else(|| lines.last())?;
    Some(line.chars().take(GATE_ERROR_LINE_MAX_CHARS).collect())
}

fn reads_as_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["fatal", "error", "fail", "panicked"]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Maximum failing test ids surfaced on the failure projection.
const MAX_FAILED_TESTS: usize = 20;

fn stream_text<'a>(gate: &'a Value, name: &str) -> &'a str {
    [
        format!("/{name}"),
        format!("/lab_receipt/{name}"),
        format!("/failure_evidence/{name}_tail"),
    ]
    .iter()
    .find_map(|path| {
        gate.pointer(path)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    })
    .unwrap_or("")
}

/// The structured result of a nested `homeboy review test` (or `test`) whose
/// command-result envelope is the gate's stdout.
struct NestedReview {
    summary: Option<String>,
    counts: Option<Value>,
    failed_test_ids: Vec<String>,
    stdout_tail: String,
    stderr_tail: String,
}

impl NestedReview {
    /// The nested review's own failure excerpt: summary, counts, failing
    /// tests, then its runner stderr (and stdout only when nothing else names
    /// the failure).
    fn excerpt(&self, failed_tests: &[String], outer_stderr: &str) -> String {
        let mut lines = Vec::new();
        if let Some(summary) = &self.summary {
            lines.push(summary.clone());
        }
        if let Some(counts) = &self.counts {
            let count = |key: &str| counts[key].as_u64().unwrap_or(0);
            lines.push(format!(
                "Tests: {} failed | {} passed | {} skipped ({} total)",
                count("failed"),
                count("passed"),
                count("skipped"),
                count("total")
            ));
        }
        lines.extend(failed_tests.iter().map(|id| format!("FAILED {id}")));
        for tail in [self.stderr_tail.as_str(), outer_stderr] {
            if !tail.trim().is_empty() {
                lines.push(tail.trim_end().to_string());
            }
        }
        if failed_tests.is_empty()
            && self.stderr_tail.trim().is_empty()
            && !self.stdout_tail.trim().is_empty()
        {
            lines.push(self.stdout_tail.trim_end().to_string());
        }
        lines.join("\n")
    }
}

fn nested_review_result(stdout: &str) -> Option<NestedReview> {
    let value = serde_json::from_str::<Value>(stdout.trim()).ok()?;
    let data = value
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(&value);
    let is_test_result = ["test_counts", "test_runtime_evidence", "raw_output"]
        .iter()
        .any(|key| data.get(*key).is_some_and(|field| !field.is_null()));
    if !is_test_result {
        return None;
    }
    let str_at = |path: &str| {
        data.pointer(path)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    Some(NestedReview {
        summary: str_at("/failure/summary"),
        counts: data.get("test_counts").filter(|c| c.is_object()).cloned(),
        failed_test_ids: data
            .pointer("/test_runtime_evidence/failed_test_ids")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        stdout_tail: str_at("/raw_output/stdout_tail").unwrap_or_default(),
        stderr_tail: str_at("/raw_output/stderr_tail").unwrap_or_default(),
    })
}

/// Failing test ids from the gate's own failure evidence (parsed from the full
/// output before tails were cut) and any nested review result.
fn failed_test_ids(gate: &Value, nested: Option<&NestedReview>) -> Vec<String> {
    let evidence = gate
        .pointer("/failure_evidence/failed_tests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|test| test["id"].as_str().map(str::trim));
    let nested = nested
        .into_iter()
        .flat_map(|nested| nested.failed_test_ids.iter().map(String::as_str));
    let mut ids: Vec<String> = Vec::new();
    for id in evidence.chain(nested) {
        if !id.is_empty() && !ids.iter().any(|known| known == id) {
            ids.push(homeboy_core::redaction::redact_string(id));
        }
        if ids.len() == MAX_FAILED_TESTS {
            break;
        }
    }
    ids
}

/// Remove ANSI color sequences that survived as escaped text inside a JSON
/// string (`\u001b[32m`) or a caret rendering (`^[[32m`).
fn strip_escaped_ansi(text: &str) -> String {
    let pattern = regex::Regex::new(r"(?:\\u001[bB]|\\\^\[|\^\[|\\e|\\x1[bB])\[[0-9;?]*[@-~]")
        .expect("valid escaped ANSI pattern");
    pattern.replace_all(text, "").replace("\\^[", "")
}

// Follow only diagnostic wrappers, never arbitrary output or user data.
fn transport_diagnostic(value: &Value) -> Option<&Value> {
    if value["code"] == "runner.lab_transport_failure" {
        return Some(value);
    }
    ["diagnostic", "details"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(transport_diagnostic))
}

fn transport_next_action(value: &Value) -> Option<&str> {
    value["next_action"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["details", "diagnostic"]
                .into_iter()
                .find_map(|key| value.get(key).and_then(transport_next_action))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_lab_retains_transport_cause_and_connect_action() {
        let report = json!({"deterministic_gates": [{
            "id": "gate-1", "status": "unavailable", "exit_code": 0,
            "lab_receipt": {"diagnostic": {
                "code": "runner.lab_transport_failure",
                "message": "Lab gate runner `homeboy-lab` cannot accept jobs (not_connected)",
                "details": {"reasons": ["not_connected"], "next_action": "homeboy runner connect homeboy-lab"}
            }}
        }]});
        let failure = gate_failure_projection(&report, None).unwrap();
        assert_eq!(failure["error_code"], "runner.lab_transport_failure");
        assert_eq!(failure["next_action"], "homeboy runner connect homeboy-lab");
        assert!(failure["message"]
            .as_str()
            .unwrap()
            .contains("not_connected"));
        assert_eq!(failure["reason"], "gate_environment_unavailable");
        assert!(failure.get("exit_code").is_none());
    }

    /// Raw output that is not a parseable envelope still loses escaped and
    /// literal ANSI color sequences.
    #[test]
    fn output_tail_strips_escaped_and_literal_ansi() {
        let report = json!({"deterministic_gates": [{
            "id": "gate-1", "status": "failed", "exit_code": 1,
            "stdout": "\"stdout_tail\": \" \\u001b[32m✓\\u001b[39m a.test.ts\n\\^[[31m✗\\^[[39m b.test.ts\n\u{1b}[1mdone\u{1b}[0m",
        }]});
        let failure = gate_failure_projection(&report, None).unwrap();
        let tail = failure["output_tail"].as_str().unwrap();
        assert!(!tail.contains("\\^[") && !tail.contains("\\u001b") && !tail.contains('\u{1b}'));
        assert!(
            tail.contains("✗ b.test.ts") && tail.contains("done"),
            "{tail}"
        );
        assert_eq!(failure["gate"], "gate-1#1");
        assert!(is_materialized_label(&format!(
            "1-verify-{}.txt",
            "ab".repeat(32)
        )));
        assert!(!is_materialized_label("verify-tests.sh"));
    }

    /// A gate whose setup failed before a verdict projects as infrastructure
    /// and keeps the setup error in its output.
    #[test]
    fn environment_gate_failure_projects_as_unavailable_infrastructure() {
        let setup_error = "review test cannot wait for a Lab runner";
        let report = json!({"deterministic_gates": [{
            "id": "gate-2", "status": "failed", "exit_code": 2,
            "command": "homeboy review test homeboy",
            "failure_evidence": {
                "classification": "environment",
                "stdout_tail": format!("{{\"success\":false,\"diagnostics\":{{\"message\":\"{setup_error}\"}}}}"),
            }
        }]});
        let failure = gate_failure_projection(&report, None).expect("failed gate");
        assert_eq!(failure["reason"], "gate_environment_unavailable");
        assert!(failure["output_tail"]
            .as_str()
            .unwrap()
            .contains(setup_error));
        let mut candidate = report.clone();
        candidate["deterministic_gates"][0]["failure_evidence"]["classification"] =
            json!("candidate_code");
        let failure = gate_failure_projection(&candidate, None).expect("failed gate");
        assert_eq!(failure["reason"], "gate_failed");
    }
}
