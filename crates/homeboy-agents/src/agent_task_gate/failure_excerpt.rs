//! A bounded, human- and agent-readable excerpt of a failed deterministic
//! gate (#16218).
//!
//! Gate reports already carry the command's stdout/stderr and failure
//! evidence tails. Consumers that only echoed the command and exit code left
//! the gate-fix agent and the operator guessing. This builds one excerpt —
//! gate id, command, exit code, working directory, environment mode and the
//! relevant output lines — that the gate-fix prompt, `status` and `diagnose`
//! share.

use serde_json::Value;

use super::{text_tail, AgentTaskGateReport};

/// Maximum output lines included in an excerpt.
pub const GATE_FAILURE_EXCERPT_MAX_LINES: usize = 60;
/// Maximum bytes of output included in an excerpt.
pub const GATE_FAILURE_EXCERPT_MAX_BYTES: usize = 4 * 1024;

/// The failure excerpt for a gate report, or `None` when the gate did not
/// fail or its policy withholds detailed evidence.
pub fn gate_failure_excerpt(report: &AgentTaskGateReport) -> Option<String> {
    serde_json::to_value(report)
        .ok()
        .and_then(|value| gate_failure_excerpt_from_value(&value))
}

/// The failure excerpt for a serialized gate report (as persisted in a
/// promotion report's `deterministic_gates`).
pub fn gate_failure_excerpt_from_value(gate: &Value) -> Option<String> {
    let status = str_at(gate, "/status").or_else(|| str_at(gate, "/state"))?;
    let unavailable = matches!(status, "unavailable" | "deferred");
    if !unavailable && !matches!(status, "failed" | "failure") {
        return None;
    }
    let private = str_at(gate, "/visibility") == Some("private");
    let reveal = str_at(gate, "/reveal_policy").unwrap_or("full_evidence");
    if private && reveal != "full_evidence" {
        return None;
    }

    let id = str_at(gate, "/id").or_else(|| str_at(gate, "/name"));
    let command = str_at(gate, "/failure_evidence/command")
        .map(str::to_string)
        .or_else(|| match gate.get("command")? {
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
        .filter(|command| !command.is_empty());
    let exit_code = gate
        .get("exit_code")
        .and_then(Value::as_i64)
        .or_else(|| gate.pointer("/failure_evidence/exit_code")?.as_i64())
        .or_else(|| gate.pointer("/evidence/exit_code")?.as_i64());

    let mut lines = Vec::new();
    if let Some(id) = id {
        lines.push(format!("gate: {id}"));
    }
    if let Some(command) = command {
        lines.push(format!("command: {command}"));
    }
    if unavailable {
        let receipt = gate.get("lab_receipt").unwrap_or(&Value::Null);
        let diagnostic = receipt.get("diagnostic").unwrap_or(&Value::Null);
        // Transport errors wrap the original runner diagnostic. Read that
        // existing evidence rather than trying to infer setup from gate output.
        let diagnostic = diagnostic
            .pointer("/details/diagnostic")
            .unwrap_or(diagnostic);
        let setup = gate
            .get("setup")
            .and_then(Value::as_array)
            .and_then(|steps| {
                steps
                    .iter()
                    .find(|step| str_at(step, "/status") == Some("failed"))
            });
        let step = str_at(diagnostic, "/details/step_id")
            .or_else(|| setup.map(|_| "promotion.gate_setup"))
            .or_else(|| str_at(receipt, "/stage"))
            .unwrap_or("gate environment");
        lines.push(format!("failed step: {step}"));
        let stderr = setup
            .and_then(|step| str_at(step, "/stderr"))
            .or_else(|| str_at(diagnostic, "/details/stderr"))
            .or_else(|| str_at(diagnostic, "/message"));
        if let Some(first) =
            stderr.and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
        {
            lines.push(format!("error: {first}"));
        }
        if let Some(reference) = str_at(receipt, "/artifact_ref") {
            lines.push(format!("artifact: {reference}"));
        }
        return Some(homeboy_core::redaction::redact_string(&lines.join("\n")));
    }
    if let Some(signal) = gate.get("signal").and_then(Value::as_i64) {
        lines.push(format!("signal: {signal}"));
    } else if let Some(exit_code) = exit_code {
        lines.push(format!("exit code: {exit_code}"));
    }
    if matches!(
        str_at(gate, "/termination"),
        Some("timed_out" | "no_progress")
    ) {
        if let Some(summary) = str_at(gate, "/failure_evidence/summary") {
            lines.push(summary.to_string());
        }
    }
    if let Some(effective) = str_at(gate, "/cwd/effective") {
        match str_at(gate, "/cwd/requested").filter(|requested| *requested != effective) {
            Some(requested) => lines.push(format!("cwd: {effective} (requested {requested})")),
            None => lines.push(format!("cwd: {effective}")),
        }
    }
    let mode = str_at(gate, "/environment/mode");
    let lab_runner = str_at(gate, "/environment/lab_runner");
    match (mode, lab_runner) {
        (Some(mode), Some(runner)) => {
            lines.push(format!("environment: {mode} (lab runner {runner})"))
        }
        (Some(mode), None) => lines.push(format!("environment: {mode}")),
        (None, Some(runner)) => lines.push(format!("environment: lab runner {runner}")),
        (None, None) => {}
    }

    // A receipt whose runner did not parse its lint findings still carries
    // the runner's stdout; read them from there (#20313).
    let recovered = || {
        let stdout = str_at(gate, "/stdout").or_else(|| str_at(gate, "/evidence/stdout"))?;
        let findings = super::failure_evidence::gate_lint_findings(stdout);
        (!findings.is_empty()).then(|| serde_json::to_value(findings).ok())?
    };
    let recovered_tests;
    let failed_tests = match gate
        .pointer("/failure_evidence/failed_tests")
        .or_else(|| gate.pointer("/evidence/failure_evidence/failed_tests"))
        .and_then(Value::as_array)
        .filter(|tests| !tests.is_empty())
    {
        Some(tests) => Some(tests),
        None => {
            recovered_tests = recovered();
            recovered_tests.as_ref().and_then(Value::as_array)
        }
    };
    if let Some(tests) = failed_tests {
        lines.push(format!("failed tests ({}):", tests.len()));
        lines.push(bound_bytes(
            &failed_tests_excerpt(tests),
            FAILED_TESTS_MAX_BYTES,
        ));
    }

    let stdout = str_at(gate, "/stdout")
        .or_else(|| str_at(gate, "/evidence/stdout"))
        .filter(|text| !text.trim().is_empty())
        .or_else(|| str_at(gate, "/failure_evidence/stdout_tail"))
        .or_else(|| str_at(gate, "/evidence/failure_evidence/stdout_tail"))
        .unwrap_or_default();
    let stderr = str_at(gate, "/stderr")
        .or_else(|| str_at(gate, "/evidence/stderr"))
        .filter(|text| !text.trim().is_empty())
        .or_else(|| str_at(gate, "/failure_evidence/stderr_tail"))
        .or_else(|| str_at(gate, "/evidence/failure_evidence/stderr_tail"))
        .unwrap_or_default();
    if let Some(summary) = homeboy_engine_primitives::text::failure_output_summary(stdout, stderr) {
        lines.push(format!("output summary: {summary}"));
    }
    let output = failure_output_excerpt(stdout, stderr);
    if output.is_empty() {
        lines.push("output: (none captured)".to_string());
    } else {
        lines.push("output:".to_string());
        lines.push(output);
    }
    let tail = short_output_tail(stdout, stderr);
    if !tail.trim().is_empty() {
        lines.push(format!("output tail:\n{tail}"));
    }
    if let Some(reference) = str_at(gate, "/log_artifact_ref") {
        lines.push(format!("full output: {reference}"));
    }
    if let Some(reference) = str_at(gate, "/lab_receipt/artifact_ref") {
        lines.push(format!("artifact: {reference}"));
        if let Some((_, handle)) = reference.rsplit_once("/artifact/") {
            lines.push(format!(
                "full output: homeboy runs artifact get-handle {handle}"
            ));
        }
    }
    Some(homeboy_core::redaction::redact_string(&lines.join("\n")))
}

/// Maximum bytes of the failed-test section of an excerpt (#18130).
const FAILED_TESTS_MAX_BYTES: usize = 4 * 1024;

/// One block per structured failed test: id, then indented message/output.
fn failed_tests_excerpt(tests: &[Value]) -> String {
    let mut out = Vec::new();
    for test in tests {
        let Some(id) = str_at(test, "/id").filter(|id| !id.is_empty()) else {
            continue;
        };
        out.push(format!("- {id}"));
        for key in ["message", "output"] {
            if let Some(text) = str_at(test, &format!("/{key}")).filter(|text| !text.is_empty()) {
                out.push(format!("  {key}: {}", text.replace('\n', "\n    ")));
            }
        }
    }
    out.join("\n")
}

/// The final lines of a failed command's combined stderr/stdout, bounded to
/// [`GATE_FAILURE_EXCERPT_MAX_LINES`] lines and
/// [`GATE_FAILURE_EXCERPT_MAX_BYTES`] bytes.
pub fn failure_output_excerpt(stdout: &str, stderr: &str) -> String {
    let combined = [stderr.trim_end(), stdout.trim_end()]
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if combined.is_empty() {
        return String::new();
    }
    bound_tail_bytes(
        &text_tail(&combined, GATE_FAILURE_EXCERPT_MAX_LINES),
        GATE_FAILURE_EXCERPT_MAX_BYTES,
    )
}

pub(crate) fn short_output_tail(stdout: &str, stderr: &str) -> String {
    let output = homeboy_core::redaction::redact_string(&format!("{stdout}\n{stderr}"));
    bound_tail_bytes(&text_tail(output.trim(), 12), 1024)
}

fn bound_tail_bytes(text: &str, max: usize) -> String {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

fn bound_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... (truncated)", &text[..end])
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn cargo_failure_gate() -> Value {
        json!({
            "id": "gate-1",
            "status": "failed",
            "command": ["sh", "-c", "cargo test -p demo"],
            "exit_code": 101,
            "cwd": {"requested": "/work", "effective": "/work/crates/demo"},
            "environment": {"mode": "replace", "lab_runner": "lab-1"},
            "stdout": "running 3 tests\ntest ok_one ... ok\ntest parser::rejects_empty ... FAILED\ntest ok_two ... ok\n\nfailures:\n\n---- parser::rejects_empty stdout ----\nthread 'parser::rejects_empty' panicked at src/parser.rs:42:5:\nassertion failed: result.is_err()\n\nfailures:\n    parser::rejects_empty\n\ntest result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "stderr": "   Compiling demo v0.1.0\n    Finished test profile\n     Running unittests src/lib.rs\nerror: test failed, to rerun pass `--lib`\n",
        })
    }

    #[test]
    fn gate_failure_excerpt_names_failing_test_and_exit_code() {
        // The typed report renders through the same persisted-value path.
        let report: AgentTaskGateReport =
            serde_json::from_value(cargo_failure_gate()).expect("gate report");
        let excerpt = gate_failure_excerpt(&report).expect("excerpt");
        assert!(excerpt.contains("gate: gate-1"), "{excerpt}");
        assert!(excerpt.contains("exit code: 101"), "{excerpt}");
        assert!(excerpt.contains("command: sh -c cargo test -p demo"));
        assert!(excerpt.contains("cwd: /work/crates/demo (requested /work)"));
        assert!(excerpt.contains("environment: replace (lab runner lab-1)"));
        assert!(excerpt.contains("test parser::rejects_empty ... FAILED"));
        assert!(excerpt.contains("panicked at src/parser.rs:42:5"));
    }

    #[test]
    fn gate_failure_excerpt_is_bounded_and_falls_back_to_tail() {
        let stdout = (0..500)
            .map(|line| format!("line {line} {}", "x".repeat(40)))
            .collect::<Vec<_>>()
            .join("\n");
        let excerpt = failure_output_excerpt(&stdout, "");
        assert!(excerpt.len() <= GATE_FAILURE_EXCERPT_MAX_BYTES + 32);
        assert!(excerpt.contains("line 499"));
        assert!(!excerpt.contains("line 10 "));
    }

    #[test]
    fn gate_failure_excerpt_skips_passing_and_withheld_private_gates() {
        let mut gate = cargo_failure_gate();
        gate["status"] = json!("succeeded");
        assert!(gate_failure_excerpt_from_value(&gate).is_none());
        let mut gate = cargo_failure_gate();
        gate["visibility"] = json!("private");
        gate["reveal_policy"] = json!("summary_only");
        assert!(gate_failure_excerpt_from_value(&gate).is_none());
    }
}
