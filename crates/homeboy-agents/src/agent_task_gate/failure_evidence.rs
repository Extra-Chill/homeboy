use super::*;

/// When and where a supervised gate ran: its execution time since spawn, the
/// time it waited before spawn (queue, admission, locks, setup), and the host
/// pressure sampled when supervision stopped it.
pub(super) struct GateBudgetTiming<'a> {
    pub executed: Duration,
    pub queued: Duration,
    pub host_pressure: &'a serde_json::Value,
}

#[expect(
    clippy::too_many_arguments,
    reason = "supervision evidence names the command, its output, and its timing"
)]
pub(super) fn gate_budget_failure_evidence(
    command: &str,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    termination: AgentTaskGateTermination,
    progress_instrumented: bool,
    budget: Option<Duration>,
    timing: &GateBudgetTiming<'_>,
) -> Option<AgentTaskGateFailureEvidence> {
    let cause = match termination {
        AgentTaskGateTermination::TimedOut => format!(
            "wall-clock limit of {} ms exceeded; killed (timed_out); executed {} ms after {} ms queued before spawn (not charged to the budget); host at kill: {}{}",
            budget.unwrap_or_default().as_millis(),
            timing.executed.as_millis(),
            timing.queued.as_millis(),
            telemetry::host_pressure_summary(timing.host_pressure),
            if telemetry::host_contended(timing.host_pressure) {
                "; infrastructure contention, not a hang"
            } else {
                ""
            }
        ),
        AgentTaskGateTermination::NoProgress => format!(
            "{} for {} ms; killed (no_progress)",
            if progress_instrumented {
                "no HOMEBOY_PROGRESS marker"
            } else {
                "no output"
            },
            budget.unwrap_or_default().as_millis()
        ),
        _ => return None,
    };
    Some(AgentTaskGateFailureEvidence {
        classification: AgentTaskGateFailureClassification::ExecutionBudget,
        summary: format!("deterministic gate supervision: {cause}: {command}"),
        command: command.to_string(),
        exit_code,
        stdout_tail: text_tail(stdout, 20),
        stderr_tail: text_tail(stderr, 20),
        failed_tests: Vec::new(),
        agent_feedback: "The supervisor stopped verification before a candidate verdict. Inspect the gate runtime and its declared time/progress budget, then resume verification. Do not rewrite candidate code based on this supervisor termination.".to_string(),
        diagnostics: Vec::new(),
    })
}

pub(crate) fn gate_failure_evidence(
    command: &str,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    cargo_selection: Option<&AgentTaskGateCargoSelection>,
) -> AgentTaskGateFailureEvidence {
    let stdout_tail = text_tail(stdout, 20);
    let stderr_tail = text_tail(stderr, 20);
    let failed_tests = gate_failed_tests(stdout, stderr);
    // A lint gate names no tests; its structured findings are its failures.
    let (failed_tests, failure_noun) = if failed_tests.is_empty() {
        (gate_lint_findings(stdout), "findings")
    } else {
        (failed_tests, "tests")
    };
    let missing_script = npm_run_script(command).filter(|script| {
        stderr.contains(&format!("Missing script: \"{script}\""))
            || stderr.contains(&format!("Missing script: {script}"))
    });
    let selection_problem = cargo_selection.and_then(|selection| {
        selection
            .focused_problem()
            .map(|problem| (selection, problem))
    });
    let missing_executable = gate_missing_executable(command, exit_code, stdout, stderr);
    let shell_rejection = gate_shell_rejection(exit_code, stderr);
    let usage_error = (exit_code == 2)
        .then(|| {
            stderr.lines().map(str::trim).find(|line| {
                [
                    "error: unrecognized subcommand",
                    "error: unknown subcommand",
                    "error: unexpected argument",
                ]
                .iter()
                .any(|prefix| line.starts_with(prefix))
            })
        })
        .flatten();
    let target_unresolved = homeboy_gate_target_unresolved(stdout, stderr);
    // An unresolved target is a broken declaration; any other structured
    // Homeboy setup error is the gate environment failing before a verdict.
    let setup_failure = if target_unresolved {
        None
    } else {
        homeboy_gate_setup_failure(exit_code, stdout, stderr)
            .or_else(|| homeboy_gate_comparison_ref_unresolved(stdout, stderr))
    };
    let environment_error = gate_environment_error(stdout, stderr);
    let classification = match selection_problem {
        _ if environment_error.is_some()
            || missing_executable.is_some()
            || setup_failure.is_some() =>
        {
            AgentTaskGateFailureClassification::Environment
        }
        Some((_, FocusedCargoSelectionProblem::NoTests)) => {
            AgentTaskGateFailureClassification::ZeroTestsSelected
        }
        None if missing_script.is_some()
            || shell_rejection.is_some()
            || usage_error.is_some()
            || target_unresolved =>
        {
            AgentTaskGateFailureClassification::GateDeclaration
        }
        None => AgentTaskGateFailureClassification::CandidateCode,
    };
    let suite_timeout = review_test_timeout_summary(exit_code, stdout, stderr);
    let summary = if let Some(summary) = &suite_timeout {
        summary.clone()
    } else if let Some(line) = environment_error {
        match environment_repair_command(line) {
            Some(command) => format!(
                "gate environment failed: {line}; repair with `{command}` in the gate environment"
            ),
            None => format!("gate environment failed: {line}"),
        }
    } else if let Some(setup_error) = setup_failure.as_deref() {
        format!(
            "gate environment unavailable: Homeboy gate setup failed before a candidate verdict: {setup_error}"
        )
    } else if let Some((selection, FocusedCargoSelectionProblem::NoTests)) = selection_problem {
        let filter = selection.filter.as_deref().unwrap_or_default();
        format!("invalid_focused_cargo_selection: filter {filter:?} selected no tests")
    } else if let Some(bin) = missing_executable.as_deref() {
        format!("gate environment cannot run `{bin}`: executable not found")
    } else if let Some(line) = usage_error {
        format!("invalid gate declaration: {line}")
    } else {
        match (missing_script, shell_rejection.as_deref()) {
            (Some(script), _) => {
                format!("declared npm gate is missing script `{script}`: {command}")
            }
            (None, Some(line)) => {
                format!("gate shell `sh -c` rejected the gate program itself: {line}")
            }
            (None, None) if target_unresolved => format!(
                "gate environment cannot run `{command}`: {}",
                homeboy_gate_diagnostic(stdout, stderr).unwrap_or_else(|| {
                    "Homeboy could not resolve the gate's target before checking the candidate"
                        .to_string()
                })
            ),
            (None, None) if !failed_tests.is_empty() => format!(
                "deterministic gate failed with exit code {exit_code}: {command}\n{}",
                failed_tests_feedback(&failed_tests)
            ),
            (None, None) => {
                format!("deterministic gate failed with exit code {exit_code}: {command}")
            }
        }
    };
    let agent_feedback = if let Some(summary) = suite_timeout {
        format!("{summary}. Inspect or raise the test suite budget before re-gating.")
    } else if setup_failure.is_some() {
        "Homeboy reported an infrastructure/setup error (exit 2), not a candidate verdict. Inspect the captured failure digest and repair the gate environment before resuming verification. Do not rewrite candidate code based on this failure.".to_string()
    } else if environment_error.is_some() {
        "Environment failure, not candidate-code feedback. Preserve the candidate and re-gate after repairing the environment, or adopt locally.".to_string()
    } else if selection_problem.is_some() {
        cargo_selection
            .and_then(|selection| selection.recovery.as_ref())
            .map(|recovery| match recovery.action.as_str() {
                "rerun_exact" => format!(
                    "The Cargo test gate filter selected no tests. Rerun the structured exact recovery command `{}` before rerunning Cook.",
                    recovery.command
                ),
                _ => format!(
                    "The Cargo test gate filter selected no tests. Run the structured discovery command `{}` and choose a filter that selects at least one test before rerunning Cook.",
                    recovery.command
                ),
            })
            .unwrap_or_else(|| {
                "The Cargo test gate filter selected no tests. Choose a filter that selects at least one test before rerunning Cook.".to_string()
            })
    } else if let Some(bin) = missing_executable.as_deref() {
        format!("Environment failure, not candidate-code feedback. The gate environment cannot run `{bin}`: executable not found. Repair the environment and re-gate the preserved candidate, or adopt locally. Check dependency hydration at the gate's component path, including Composer dev dependencies in subdirectories. Do not change candidate code to satisfy this gate.")
    } else if let Some(line) = usage_error {
        format!("Correct the gate command before retrying verification: {line}")
    } else {
        match (missing_script, shell_rejection.as_deref()) {
            (Some(script), _) => format!(
                "The declared gate is invalid, not candidate-code feedback. Add `scripts.{script}` to the relevant package.json or change/remove `{command}` before rerunning Cook."
            ),
            (None, Some(line)) => format!(
                "The declared gate is invalid, not candidate-code feedback. Gates run under POSIX `sh -c`, which rejected the gate program before it checked anything (`{line}`). Rewrite it for POSIX sh (for example drop `set -o pipefail` and other bash-only syntax) or invoke bash explicitly, e.g. `bash ./verify.sh`, before rerunning Cook."
            ),
            (None, None) if target_unresolved => format!(
                "The gate is invalid, not candidate-code feedback. `{command}` could not resolve its target in the gate environment before it checked the candidate (for example the component is registered only in operator config that isolated gate XDG hides, no extension provides the capability, or an extension manifest could not be read). Declare a gate that runs from the repository itself (such as its own test script), or give the component a portable homeboy.json with the needed extension, then rerun Cook. Do not change repository code to satisfy this gate."
            ),
            (None, None) if !failed_tests.is_empty() => format!(
                "A deterministic verification gate failed after the candidate patch was applied. Fix the code so `{command}` passes. These {failure_noun} failed; use their messages and output as the primary failure evidence, then the captured stdout/stderr tails.\n{}",
                failed_tests_feedback(&failed_tests)
            ),
            (None, None) => format!(
                "A deterministic verification gate failed after the candidate patch was applied. Fix the code so `{command}` passes, using the captured stdout/stderr tails as the primary failure evidence."
            ),
        }
    };

    // The setup diagnostic may precede the retained tails; keep it as context.
    let agent_feedback = match outranked_setup_error(stdout, stderr) {
        Some(line) if classification == AgentTaskGateFailureClassification::CandidateCode => {
            format!("{agent_feedback}\nThe gate also reported a setup error, which did not stop these tests from running: {line}")
        }
        _ => agent_feedback,
    };

    AgentTaskGateFailureEvidence {
        classification,
        summary,
        command: command.to_string(),
        exit_code,
        stdout_tail,
        stderr_tail,
        failed_tests,
        agent_feedback,
        diagnostics: Vec::new(),
    }
}

/// Use the review result's measured timeout rather than guessing from the
/// outer gate budget (which may differ from the suite's environment override).
fn review_test_timeout_summary(exit_code: i32, stdout: &str, stderr: &str) -> Option<String> {
    if exit_code != 124 {
        return None;
    }
    // A large test result can exceed the gate's capture budget. Review also
    // emits the short summary on stderr for the gate owner.
    use homeboy_engine_primitives::test_execution::REVIEW_TEST_TIMEOUT_PREFIX;
    if let Some(summary) = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(REVIEW_TEST_TIMEOUT_PREFIX))
    {
        return Some(summary.to_owned());
    }
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let data = value.get("data").unwrap_or(&value);
    if data["failure"]["phase"] != "test" {
        return None;
    }
    data["failure"]["summary"].as_str().map(str::to_owned)
}

/// Failing tests named by the full captured gate output, read before the
/// 20-line tails are cut (#18130). The test command prints a failure digest
/// to stderr after the run, which survives the byte cap that a huge JSON
/// result (every executed test id) would otherwise fill; a complete JSON
/// result that still parses contributes its `failed_test_ids` as a fallback.
pub(super) fn gate_failed_tests(stdout: &str, stderr: &str) -> Vec<AgentTaskGateFailedTest> {
    use homeboy_core::extension::test::failure_digest::{
        parse_test_failure_digest, TEST_FAILURE_DIGEST_MAX_TESTS,
    };
    let digest = parse_test_failure_digest(&format!("{stderr}\n{stdout}"));
    if !digest.is_empty() {
        return digest;
    }
    let mut runner_failures = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let Some(id) = test_status_line(line).and_then(|status| status.failed_test) else {
            continue;
        };
        if runner_failures
            .iter()
            .any(|test: &AgentTaskGateFailedTest| test.id == id)
        {
            continue;
        }
        runner_failures.push(AgentTaskGateFailedTest {
            id: id.to_string(),
            file: String::new(),
            message: String::new(),
            output: String::new(),
        });
        if runner_failures.len() == TEST_FAILURE_DIGEST_MAX_TESTS {
            break;
        }
    }
    if !runner_failures.is_empty() {
        return runner_failures;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(stdout.trim()) else {
        return Vec::new();
    };
    let evidence = value
        .pointer("/data/test_runtime_evidence")
        .or_else(|| value.get("test_runtime_evidence"));
    evidence
        .and_then(|evidence| evidence.get("failed_test_ids"))
        .and_then(serde_json::Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .take(TEST_FAILURE_DIGEST_MAX_TESTS)
                .map(|id| AgentTaskGateFailedTest {
                    id: id.trim().to_string(),
                    file: String::new(),
                    message: String::new(),
                    output: String::new(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Findings of a failed nested Homeboy lint (`homeboy review lint`, single or
/// multi-component, or the lint stage of `homeboy review`), read from the
/// gate's full structured stdout before tails are cut (#20313). Each finding
/// becomes one failure entry: `file:line [tool] rule` with the tool's
/// message. Only lint results that did not pass contribute, and when the
/// result carries a baseline comparison only its new findings do.
pub(crate) fn gate_lint_findings(stdout: &str) -> Vec<AgentTaskGateFailedTest> {
    use homeboy_core::extension::test::failure_digest::{
        TEST_FAILURE_DIGEST_MAX_TESTS, TEST_FAILURE_MESSAGE_MAX_BYTES,
    };
    // One envelope per component when a gate chains several lints.
    let envelopes = serde_json::Deserializer::from_str(stdout.trim())
        .into_iter::<serde_json::Value>()
        .collect::<std::result::Result<Vec<_>, _>>();
    let fragments = match &envelopes {
        Ok(_) => Vec::new(),
        Err(_) => tail_capped_findings(stdout),
    };
    let mut findings = Vec::new();
    match &envelopes {
        Ok(envelopes) => {
            for envelope in envelopes {
                collect_failed_lint_findings(envelope, 0, &mut findings);
            }
        }
        Err(_) => findings.extend(fragments.iter()),
    }
    let mut out: Vec<AgentTaskGateFailedTest> = Vec::new();
    for finding in findings {
        let text = |key: &str| {
            finding
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        let Some(message) = text("message") else {
            continue;
        };
        let location = match (text("file"), finding.get("line").and_then(|l| l.as_i64())) {
            (Some(file), Some(line)) => Some(format!("{file}:{line}")),
            (Some(file), None) => Some(file.to_string()),
            _ => None,
        };
        let label = [
            location.clone(),
            text("tool").map(|tool| format!("[{tool}]")),
            text("rule").map(str::to_string),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        let id =
            homeboy_core::redaction::redact_string(if label.is_empty() { message } else { &label });
        let message = homeboy_core::redaction::redact_string(message);
        let message = match message.char_indices().nth(TEST_FAILURE_MESSAGE_MAX_BYTES) {
            Some((end, _)) => format!("{}…", &message[..end]),
            None => message,
        };
        if out
            .iter()
            .any(|known| known.id == id && known.message == message)
        {
            continue;
        }
        out.push(AgentTaskGateFailedTest {
            id,
            file: location.unwrap_or_default(),
            message,
            output: String::new(),
        });
        if out.len() == TEST_FAILURE_DIGEST_MAX_TESTS {
            break;
        }
    }
    out
}

/// Retain a failed gate's lint findings on evidence produced elsewhere (a Lab
/// runner's receipt, possibly from an older runner) from the full stdout the
/// receipt carried back, so the controller-side record never depends on the
/// runner having parsed them (#20313).
pub(crate) fn backfill_lint_findings(evidence: &mut AgentTaskGateFailureEvidence, stdout: &str) {
    if !evidence.failed_tests.is_empty()
        || evidence.classification != AgentTaskGateFailureClassification::CandidateCode
    {
        return;
    }
    let findings = gate_lint_findings(stdout);
    if findings.is_empty() {
        return;
    }
    let listing = failed_tests_feedback(&findings);
    evidence.summary = format!("{}\n{listing}", evidence.summary);
    evidence.agent_feedback = format!(
        "{} These findings failed; use their messages as the primary failure evidence.\n{listing}",
        evidence.agent_feedback
    );
    evidence.failed_tests = findings;
}

/// Read only whole JSON objects, allowing producer progress text between them.
/// The visitor may descend into a parsed object when looking for fragments.
pub(crate) fn visit_lint_stdout_objects(
    mut stdout: &str,
    mut visit: impl FnMut(serde_json::Value) -> std::ops::ControlFlow<(), bool>,
) {
    while let Some(start) = stdout.find('{') {
        stdout = &stdout[start..];
        let mut stream =
            serde_json::Deserializer::from_str(stdout).into_iter::<serde_json::Value>();
        let skip = match stream.next() {
            Some(Ok(value)) => match visit(value) {
                std::ops::ControlFlow::Continue(true) => stream.byte_offset(),
                std::ops::ControlFlow::Continue(false) => 1,
                std::ops::ControlFlow::Break(()) => break,
            },
            _ => 1,
        };
        stdout = &stdout[skip..];
    }
}

/// Finding objects (`tool` + `message`) still whole inside a stdout whose
/// head the gate capture cut, so the envelope no longer parses.
fn tail_capped_findings(stdout: &str) -> Vec<serde_json::Value> {
    use std::ops::ControlFlow::{Break, Continue};

    let mut found = Vec::new();
    visit_lint_stdout_objects(stdout, |value| {
        if value.get("findings").is_some() {
            let mut nested = Vec::new();
            collect_failed_lint_findings(&value, 0, &mut nested);
            found.extend(nested.into_iter().cloned());
        } else if value.get("tool").is_some_and(serde_json::Value::is_string)
            && value
                .get("message")
                .is_some_and(serde_json::Value::is_string)
        {
            found.push(value);
        } else {
            return Continue(false);
        }
        if found.len() >= 64 {
            Break(())
        } else {
            Continue(true)
        }
    });
    found
}

/// Walk a Homeboy result for lint outputs (`findings` arrays beside a
/// non-passing verdict), bounded in depth.
fn collect_failed_lint_findings<'a>(
    value: &'a serde_json::Value,
    depth: usize,
    out: &mut Vec<&'a serde_json::Value>,
) {
    if depth > 8 {
        return;
    }
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_failed_lint_findings(item, depth + 1, out);
            }
        }
        serde_json::Value::Object(object) => {
            if let Some(findings) = object
                .get("findings")
                .and_then(serde_json::Value::as_array)
                .filter(|_| object.get("passed") != Some(&serde_json::Value::Bool(true)))
            {
                let new_fingerprints = object
                    .get("baseline_comparison")
                    .and_then(|comparison| comparison.get("new_items"))
                    .and_then(serde_json::Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.get("fingerprint")?.as_str())
                            .collect::<Vec<_>>()
                    })
                    .filter(|fingerprints| !fingerprints.is_empty());
                out.extend(
                    findings
                        .iter()
                        .filter(|finding| finding.get("message").is_some_and(|m| m.is_string()))
                        .filter(
                            |finding| match (&new_fingerprints, finding.get("fingerprint")) {
                                (Some(new), Some(serde_json::Value::String(fingerprint))) => {
                                    new.contains(&fingerprint.as_str())
                                }
                                _ => true,
                            },
                        ),
                );
                return;
            }
            for child in object.values() {
                collect_failed_lint_findings(child, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Bounded agent-facing listing of failed tests.
pub(super) fn failed_tests_feedback(failed_tests: &[AgentTaskGateFailedTest]) -> String {
    const MAX_BYTES: usize = 6 * 1024;
    let mut out = String::new();
    for test in failed_tests {
        let mut entry = format!("- `{}`", test.id);
        if !test.file.is_empty() {
            entry.push_str(&format!(" ({})", test.file));
        }
        if !test.message.is_empty() {
            entry.push_str(&format!(
                "\n  message: {}",
                test.message.replace('\n', "\n  ")
            ));
        }
        if !test.output.is_empty() {
            entry.push_str(&format!(
                "\n  output: {}",
                test.output.replace('\n', "\n  ")
            ));
        }
        if out.len() + entry.len() + 1 > MAX_BYTES {
            out.push_str("\n- … (more failed tests omitted)");
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&entry);
    }
    out
}

/// Recognize infrastructure diagnostics conservatively: a plain missing file
/// may be a candidate bug, but spawn failures and toolchain/setup errors are not.
/// Shared with feedback evaluation so older persisted candidate-code labels
/// cannot authorize another provider attempt for a broken environment.
///
/// Concrete failures outrank bare signature mentions, but not diagnostics.
/// Failing tests also outrank a setup-phase diagnostic: the suite executed, so
/// that setup error did not prevent a verdict (#21044).
pub(crate) fn gate_environment_error<'a>(stdout: &'a str, stderr: &'a str) -> Option<&'a str> {
    let tests_failed = !gate_failed_tests(stdout, stderr).is_empty();
    let require_diagnostic = tests_failed || !gate_lint_findings(stdout).is_empty();
    environment_error_line(stdout, stderr, require_diagnostic, !tests_failed)
}

/// The setup-phase error that failing tests outranked, if any.
fn outranked_setup_error<'a>(stdout: &'a str, stderr: &'a str) -> Option<&'a str> {
    if gate_failed_tests(stdout, stderr).is_empty() {
        return None;
    }
    stderr.lines().chain(stdout.lines()).find(|line| {
        test_status_line(line).is_none()
            && explicit_environment_diagnostic(line)
            && setup_phase_error(&line.to_ascii_lowercase())
    })
}

/// A failure of a phase that runs before the gate's own command or suite.
fn setup_phase_error(text: &str) -> bool {
    text.contains("lab_workspace_dependency_hydration")
        || ((text.contains("dependency hydration")
            || text.contains("workspace staging")
            || text.contains("runner handoff")
            || text.contains("candidate materialization"))
            && (text.contains("failed") || text.contains("error")))
}

/// A non-executed gate only blocks on environment when there is a concrete
/// setup cause. Generic transport outages retain the unavailable verdict.
pub(crate) fn gate_materialization_block(receipt: &serde_json::Value) -> bool {
    ["/stage", "/diagnostic/details/stage"].iter().any(|path| {
        receipt
            .pointer(path)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|stage| {
                matches!(
                    stage,
                    "candidate_materialization"
                        | "workspace_materialization"
                        | "pre_handoff_failed"
                ) || stage.starts_with("workspace_materialization.")
            })
    })
}

pub(super) fn gate_storage_failure(stdout: &str, stderr: &str) -> bool {
    stderr.lines().chain(stdout.lines()).any(|line| {
        test_status_line(line).is_none()
            && homeboy_core::error::message_reports_storage_exhaustion(line)
    })
}

fn environment_error_line<'a>(
    stdout: &'a str,
    stderr: &'a str,
    require_diagnostic: bool,
    include_setup_phase: bool,
) -> Option<&'a str> {
    stderr.lines().chain(stdout.lines()).find(|line| {
        if test_status_line(line).is_some()
            || (require_diagnostic && !explicit_environment_diagnostic(line))
        {
            return false;
        }
        let text = line.to_ascii_lowercase();
        (text.contains("spawn")
            && (text.contains("enoent") || text.contains("no such file or directory")))
            || environment_repair_command(&text).is_some()
            || text.contains("no space left on device")
            || text.contains("enospc")
            || text.contains("inode exhaustion")
            || text.contains("disk quota exceeded")
            || (text.contains("toolchain")
                && (text.contains("not installed")
                    || text.contains("not found")
                    || text.contains("no default toolchain")))
            || gate_transport_diagnostic(&text)
            || (include_setup_phase && setup_phase_error(&text))
    })
}

pub(crate) fn gate_transport_diagnostic(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("runner.lab_transport_failure")
        || text.contains("terminal runner gate has no result event")
        || (text.contains("gate transport") && (text.contains("failed") || text.contains("error")))
}

/// Known operator repairs. Only match diagnostic signatures, not bare HTTP
/// numbers or a test assertion about a missing application file.
pub(crate) fn environment_repair_command(message: &str) -> Option<&'static str> {
    let text = message.to_ascii_lowercase();
    if text.contains("executable doesn't exist")
        && (text.contains("browser") || text.contains("playwright"))
    {
        Some("npx playwright install")
    } else if text.contains("gh: http 401")
        || text.contains("gh: http 403")
        || text.contains("bad credentials")
    {
        Some("gh auth login")
    } else {
        None
    }
}

/// One test-runner status line: a libtest outcome (`test x ... ok`), slow-test
/// warning or `test result:` summary, after any quiet-mode progress marks, or
/// a nextest status (`PASS [ 0.169s] (1/9) crate x`) or `Summary [` line. Its
/// test names are metadata, never environment diagnostics. `failed_test`
/// names the test when the line reports that test failing.
struct TestStatusLine<'a> {
    failed_test: Option<&'a str>,
}

fn test_status_line(line: &str) -> Option<TestStatusLine<'_>> {
    libtest_status_line(line).or_else(|| nextest_status_line(line))
}

fn libtest_status_line(line: &str) -> Option<TestStatusLine<'_>> {
    let rest = line
        .trim()
        .trim_start_matches(['.', 'i', 'F'])
        .strip_prefix("test ")?;
    if rest.starts_with("result:") || rest.contains(" has been running for over ") {
        return Some(TestStatusLine { failed_test: None });
    }
    let (id, outcome) = rest.split_once(" ... ")?;
    let status = outcome.split_whitespace().next()?.trim_end_matches(',');
    (!id.is_empty() && matches!(status, "ok" | "ignored" | "FAILED")).then_some(TestStatusLine {
        failed_test: (status == "FAILED").then_some(id),
    })
}

fn nextest_status_line(line: &str) -> Option<TestStatusLine<'_>> {
    let (status, rest) = line.trim().split_once(' ')?;
    let failed = match status {
        "FAIL" | "TIMEOUT" | "ABORT" | "LEAK-FAIL" => true,
        _ if status.len() > 3
            && status.starts_with("SIG")
            && status[3..].bytes().all(|byte| byte.is_ascii_uppercase()) =>
        {
            true
        }
        "PASS" | "LEAK" | "SLOW" | "Summary" => false,
        _ => return None,
    };
    let (_, rest) = rest.trim_start().strip_prefix('[')?.split_once(']')?;
    if status == "Summary" {
        return Some(TestStatusLine { failed_test: None });
    }
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix('(') {
        Some(counted) => counted.split_once(')')?.1,
        None => rest,
    };
    // `<binary-id> <test-name>`: the test name is the last field.
    let mut fields = rest.split_whitespace();
    let (_binary, name) = (fields.next()?, fields.next_back()?);
    Some(TestStatusLine {
        failed_test: failed.then_some(name),
    })
}

fn explicit_environment_diagnostic(line: &str) -> bool {
    let text = line.trim().to_ascii_lowercase();
    text.starts_with("error:")
        || text.starts_with("error[")
        || text.starts_with("error ")
        || text.contains("no space left on device")
        || text.contains("disk quota exceeded")
        || text.contains("inode exhaustion")
        || environment_repair_command(&text).is_some()
        || (text.contains("spawn")
            && (text.contains("enoent") || text.contains("no such file or directory")))
}

/// Missing PATH executables are environment failures, not candidate
/// failures. A missing path (`./bin/check`) stays candidate feedback: the
/// candidate may be the change that creates it.
pub(crate) fn gate_missing_executable(
    command: &str,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> Option<String> {
    // Composer wraps a script's 127 in its own exit status (usually 1).
    // Require its explicit script diagnostic, not an arbitrary test's text.
    let composer_missing_command = exit_code != 0
        && stderr.lines().any(|line| {
            line.starts_with("Script ")
                && line.contains(" handling the ")
                && line.ends_with(" returned with error code 127")
        });
    if exit_code != 0 {
        for line in stderr.lines().chain(stdout.lines()) {
            for suffix in [": command not found", ": not found"] {
                if suffix == ": not found" && exit_code != 127 && !composer_missing_command {
                    continue;
                }
                if let Some(prefix) = line.trim().strip_suffix(suffix) {
                    let bin = prefix
                        .rsplit(": ")
                        .next()
                        .unwrap_or_default()
                        .trim_matches(['\'', '"']);
                    if !bin.is_empty() && !bin.contains('/') {
                        return Some(bin.to_string());
                    }
                }
            }
        }
    }
    let pnpm_missing_command = exit_code == 254
        && [stdout, stderr]
            .iter()
            .any(|stream| stream.contains("ERR_PNPM_RECURSIVE_EXEC_FIRST_FAIL"));
    for stream in [stdout, stderr] {
        if pnpm_missing_command {
            if let Some(rest) = stream.split("Command \"").nth(1) {
                if let Some((bin, _)) = rest.split_once("\" not found") {
                    return Some(bin.to_string());
                }
            }
        }
        if stream.contains("could not determine executable to run") {
            let mut words = command.split_whitespace();
            let bin = words
                .find(|word| *word == "npx")
                .and_then(|_| words.find(|word| !word.starts_with('-')))
                .unwrap_or(command);
            return Some(bin.to_string());
        }
    }
    None
}

/// Detects a nested Homeboy gate (for example `homeboy review test
/// <component>`) that failed before checking the candidate.
///
/// The gate's stdout is a Homeboy command result. Two structured signals mean
/// the gate never reached the candidate: the `review_capability_preflight`
/// detail (an extension manifest unreadable in the gate environment,
/// Extra-Chill/homeboy#15381), or an error code for a target the gate
/// environment cannot resolve (`component.not_found` when the component is
/// registered only in the operator config that isolated gate XDG hides,
/// `extension.unsupported` when no extension provides the capability;
/// Extra-Chill/homeboy#16157). Either failure is identical on any candidate
/// and on the baseline, so it is a broken gate, never an inherited failure or
/// gate-fix feedback.
pub(super) fn homeboy_gate_target_unresolved(stdout: &str, stderr: &str) -> bool {
    [stdout, stderr].into_iter().any(|stream| {
        let Ok(result) = serde_json::from_str::<serde_json::Value>(stream.trim()) else {
            return false;
        };
        if result.get("success") != Some(&serde_json::Value::Bool(false)) {
            return false;
        }
        // Current results carry `diagnostics`; older ones carry `error`.
        let Some(error) = result.get("diagnostics").or_else(|| result.get("error")) else {
            return false;
        };
        error
            .get("details")
            .is_some_and(|details| details.get("review_capability_preflight").is_some())
            || error
                .get("code")
                .and_then(serde_json::Value::as_str)
                .and_then(homeboy_error::ErrorCode::from_str)
                .is_some_and(|code| code.is_unresolved_target())
    })
}

/// Preserve the actual diagnostic and effective path rather than describing a
/// resolved target with a missing capability as an unresolved component.
pub(super) fn homeboy_gate_diagnostic(stdout: &str, stderr: &str) -> Option<String> {
    [stdout, stderr].into_iter().find_map(|stream| {
        let result: serde_json::Value = serde_json::from_str(stream.trim()).ok()?;
        if result.get("success")?.as_bool()? {
            return None;
        }
        let error = result.get("diagnostics").or_else(|| result.get("error"))?;
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .or_else(|| result.get("summary").and_then(serde_json::Value::as_str))?;
        let code = error
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Homeboy");
        let path = error
            .pointer("/details/review_capability_preflight/effective_component/source_path")
            .and_then(serde_json::Value::as_str);
        Some(match path {
            Some(path) => format!("{code}: {message} (resolved source_path: {path})"),
            None => format!("{code}: {message}"),
        })
    })
}

/// Exit 2 alone is not portable evidence of infrastructure failure (for
/// example, test runners use it too). Require Homeboy's structured error
/// envelope, or a Homeboy runner result whose own verdict is an
/// infrastructure failure (`failure.category: infrastructure` or
/// `harness_error`) or a `--changed-since` base that could not be measured
/// (`failure.category: baseline_invalid`), so an ordinary tool failure remains candidate
/// feedback.
///
/// Returns the setup error itself (the envelope's message, else its summary,
/// else its failure digest, else its code) so the gate failure names what
/// broke instead of pointing at a digest the operator has to dig out.
pub(crate) fn homeboy_gate_setup_failure(
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> Option<String> {
    if exit_code != 2 {
        return None;
    }
    [stdout, stderr].into_iter().find_map(|stream| {
        let result = serde_json::from_str::<serde_json::Value>(stream.trim()).ok()?;
        let text = |value: Option<&serde_json::Value>| {
            value
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        let data = result
            .get("data")
            .filter(|data| data.is_object())
            .unwrap_or(&result);
        if matches!(
            data.pointer("/failure/category")
                .and_then(serde_json::Value::as_str),
            Some("infrastructure" | "baseline_invalid")
        ) || data.get("harness_error") == Some(&serde_json::Value::Bool(true))
        {
            let summary = text(data.pointer("/failure/summary"))
                .or_else(|| text(data.pointer("/phase/summary")))
                .unwrap_or_else(|| "Homeboy runner infrastructure failure".to_string());
            // The typed verdict classifies the failure. The runner's retained
            // stderr can name the cause when the summary only names the phase.
            let cause = data.pointer("/raw_output/stderr_tail").and_then(|tail| {
                tail.as_str()?
                    .lines()
                    .map(str::trim)
                    .find(|line| explicit_environment_diagnostic(line))
            });
            return Some(match cause {
                Some(cause) if !summary.contains(cause) => format!("{summary}: {cause}"),
                _ => summary,
            });
        }
        if result.get("success") != Some(&serde_json::Value::Bool(false)) {
            return None;
        }
        let error = result.get("diagnostics").or_else(|| result.get("error"))?;
        let code = error.get("code").and_then(serde_json::Value::as_str)?;
        Some(
            text(error.get("message"))
                .or_else(|| text(result.get("summary")))
                .or_else(|| text(error.pointer("/failure_digest/summary")))
                .unwrap_or_else(|| code.to_string()),
        )
    })
}

/// A nested Homeboy gate whose comparison ref (`--changed-since origin/main`)
/// does not resolve in the gate checkout failed on the checkout's refs and
/// remote, before it judged any changed file. The same candidate passes where
/// the ref exists, so this is the gate environment, never candidate feedback
/// (#19797). Returns the Homeboy error message.
fn homeboy_gate_comparison_ref_unresolved(stdout: &str, stderr: &str) -> Option<String> {
    [stdout, stderr].into_iter().find_map(|stream| {
        let result = serde_json::from_str::<serde_json::Value>(stream.trim()).ok()?;
        if result.get("success") != Some(&serde_json::Value::Bool(false)) {
            return None;
        }
        let error = result.get("diagnostics").or_else(|| result.get("error"))?;
        error
            .get("details")?
            .get(homeboy_core::git::CHANGED_SINCE_REF_UNRESOLVED)?;
        Some(
            error
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Homeboy could not resolve the gate's comparison ref")
                .to_string(),
        )
    })
}

/// Detects a gate program rejected by the POSIX sh interpreter itself.
///
/// Gates run under POSIX `sh` (dash on Debian/Ubuntu). A program using
/// bash-only syntax such as `set -o pipefail` dies before checking anything,
/// identically on the candidate and the immutable baseline. Without this,
/// the matching failures read as an inherited `baseline_red` environment
/// fault instead of a broken gate declaration (Extra-Chill/homeboy#15305).
///
/// Only interpreter-level diagnostics on exit status 2 qualify, the status
/// POSIX shells reserve for syntax and option errors. A plain `not found` is
/// handled separately by `gate_missing_executable`.
pub(super) fn gate_shell_rejection(exit_code: i32, stderr: &str) -> Option<String> {
    const MARKERS: [&str; 4] = [
        "Illegal option",
        "Syntax error",
        "syntax error",
        "Bad substitution",
    ];
    if exit_code != 2 {
        return None;
    }
    stderr
        .lines()
        .map(str::trim)
        .find(|line| {
            (line.starts_with("sh: ") || line.starts_with("/bin/sh: "))
                && MARKERS.iter().any(|marker| line.contains(marker))
        })
        .map(str::to_string)
}

/// A focused gate that selected no tests proves nothing, so it fails closed
/// even when cargo itself exits 0. Every other selection keeps cargo's real
/// exit code.
pub(super) fn effective_gate_exit_code(
    runner_exit_code: i32,
    cargo_selection: Option<&AgentTaskGateCargoSelection>,
) -> i32 {
    if cargo_selection.is_some_and(|selection| selection.focused_problem().is_some()) {
        1
    } else {
        runner_exit_code
    }
}

pub(super) fn cargo_selection(
    command: &str,
    effective_argv: &[String],
    stdout: &str,
    stderr: &str,
    test_result: Option<&AgentTaskGateTestResult>,
) -> Option<AgentTaskGateCargoSelection> {
    let tokens = crate::agent_task::tokenize_command(command);
    let cargo_index = cargo_test_index(&tokens)?;
    let args = &tokens[cargo_index + 1..];
    let test_index = args.iter().position(|token| token == "test")?;
    let harness = args.iter().position(|token| token == "--");
    let filter = cargo_test_filter(&args[test_index + 1..harness.unwrap_or(args.len())]);
    let exact =
        harness.is_some_and(|index| args[index + 1..].iter().any(|token| token == "--exact"));
    let mode = if filter.is_some() { "focused" } else { "broad" };
    let mut selected_ids = cargo_test_ids(stdout, stderr);
    if selected_ids.is_empty() && exact && test_result.is_some_and(|result| result.total == 1) {
        if let Some(filter) = &filter {
            selected_ids.push(filter.clone());
        }
    }
    let discovered_ids = {
        let listed = cargo_test_list_ids(stdout, stderr);
        if listed.is_empty() {
            selected_ids.clone()
        } else {
            listed
        }
    };
    // `cargo test -q` prints no per-test lines; its summaries still count
    // what the filter selected, and each harness announces its population
    // before running it (which survives a harness that dies before its
    // summary). A failing quiet run is a selection, never an empty one.
    let selected_count = match selected_ids.len() {
        0 => test_result
            .map(|result| result.total as usize)
            .filter(|total| *total > 0)
            .unwrap_or_else(|| cargo_harness_population(stdout, stderr)),
        count => count,
    };
    let recovery = cargo_selection_recovery(
        &tokens,
        cargo_index,
        &discovered_ids,
        selected_count,
        exact,
        has_shell_control_operator(command),
    );
    Some(AgentTaskGateCargoSelection {
        effective_argv: effective_argv.to_vec(),
        mode: mode.to_string(),
        filter: filter.clone(),
        filter_interpretation: match (filter.is_some(), exact) {
            (false, _) => "broad_explicit".to_string(),
            (true, true) => "exact".to_string(),
            (true, false)
                if selected_count > 0
                    && filter.as_ref().is_some_and(|filter| {
                        selected_ids
                            .iter()
                            .all(|id| id.starts_with(&format!("{filter}::")))
                    }) =>
            {
                "module_prefix".to_string()
            }
            (true, false) => "substring_ambiguous".to_string(),
        },
        discovered_ids,
        selected_count,
        selected_ids,
        recovery,
    })
}

pub(super) fn cargo_selection_recovery(
    tokens: &[String],
    cargo_index: usize,
    discovered_ids: &[String],
    selected_count: usize,
    exact: bool,
    has_shell_control: bool,
) -> Option<AgentTaskGateCargoSelectionRecovery> {
    let test_index = tokens[cargo_index + 1..]
        .iter()
        .position(|token| token == "test")?
        + cargo_index
        + 1;
    let harness = tokens[test_index + 1..]
        .iter()
        .position(|token| token == "--")
        .map(|index| index + test_index + 1);
    let filter_index =
        cargo_test_filter_index(&tokens[test_index + 1..harness.unwrap_or(tokens.len())])
            .map(|index| index + test_index + 1);
    let focused = filter_index.is_some();
    let valid = focused && exact && selected_count == 1;
    if !focused || valid {
        return None;
    }

    let filter_index = filter_index?;
    let mut argv = tokens[..filter_index].to_vec();
    let action = if discovered_ids.len() == 1 && !has_shell_control {
        argv.push(discovered_ids[0].clone());
        "rerun_exact"
    } else {
        "discover_and_choose"
    };
    let before_harness_end = harness.unwrap_or(tokens.len());
    argv.extend_from_slice(&tokens[filter_index + 1..before_harness_end]);
    if let Some(harness) = harness {
        argv.push("--".to_string());
        argv.extend(
            tokens[harness + 1..]
                .iter()
                .filter(|argument| argument.as_str() != "--exact")
                .cloned(),
        );
    } else {
        argv.push("--".to_string());
    }
    argv.push(if action == "rerun_exact" {
        "--exact".to_string()
    } else {
        "--list".to_string()
    });
    let argv = redact_cargo_recovery_argv(argv);
    Some(AgentTaskGateCargoSelectionRecovery {
        action: action.to_string(),
        command: render_cargo_recovery_command(&argv),
        argv,
        candidate_ids: discovered_ids
            .iter()
            .take(MAX_CARGO_SELECTION_RECOVERY_CANDIDATES)
            .map(|id| homeboy_core::redaction::redact_string(id))
            .collect(),
    })
}

/// A tokenized shell command cannot faithfully retain control-flow syntax.
/// Recovery therefore declines an exact rerun whenever the declaration uses a
/// shell operator, while still exposing bounded discovery metadata.
pub(super) fn has_shell_control_operator(command: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for character in command.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if matches!(character, '\'' | '"') {
            if quote == Some(character) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(character);
            }
            continue;
        }
        if quote.is_none()
            && matches!(
                character,
                ';' | '|' | '&' | '(' | ')' | '{' | '}' | '<' | '>'
            )
        {
            return true;
        }
    }
    false
}

pub(super) fn render_cargo_recovery_command(argv: &[String]) -> String {
    let assignment_count = argv
        .iter()
        .take_while(|argument| is_environment_assignment(argument))
        .count();
    let mut rendered = argv[..assignment_count]
        .iter()
        .filter_map(|assignment| {
            let (name, value) = assignment.split_once('=')?;
            Some(format!(
                "{name}={}",
                homeboy_core::error::posix_quote_arg(value)
            ))
        })
        .collect::<Vec<_>>();
    rendered.extend(
        argv[assignment_count..]
            .iter()
            .map(|argument| homeboy_core::error::posix_quote_arg(argument)),
    );
    rendered.join(" ")
}

pub(super) fn redact_cargo_recovery_argv(argv: Vec<String>) -> Vec<String> {
    argv.into_iter()
        .map(|argument| homeboy_core::redaction::redact_string(&argument))
        .collect()
}

pub(super) fn cargo_test_filter(args: &[String]) -> Option<String> {
    cargo_test_filter_index(args).map(|index| args[index].clone())
}

pub(super) fn cargo_test_filter_index(args: &[String]) -> Option<usize> {
    let mut index = 0;
    while let Some(argument) = args.get(index) {
        if !argument.starts_with('-') {
            return Some(index);
        }
        let takes_value = matches!(
            argument.as_str(),
            "-p" | "--package"
                | "--exclude"
                | "--bin"
                | "--example"
                | "--test"
                | "--bench"
                | "--features"
                | "--target"
                | "--target-dir"
                | "--manifest-path"
                | "--profile"
                | "-j"
                | "--jobs"
                | "--config"
                | "--message-format"
                | "--timings"
        );
        index += 1 + usize::from(takes_value);
    }
    None
}

pub(super) fn cargo_test_ids(stdout: &str, stderr: &str) -> Vec<String> {
    let mut ids = stdout
        .lines()
        .chain(stderr.lines())
        .filter_map(|line| line.trim().strip_prefix("test "))
        .filter_map(|line| line.split_once(" ... "))
        .filter_map(|(id, outcome)| matches!(outcome, "ok" | "FAILED" | "ignored").then_some(id))
        .map(str::to_string)
        .collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    ids
}

/// Sum of libtest's `running N tests` announcements.
pub(super) fn cargo_harness_population(stdout: &str, stderr: &str) -> usize {
    stdout
        .lines()
        .chain(stderr.lines())
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("running ")?;
            let count = rest
                .strip_suffix(" tests")
                .or_else(|| rest.strip_suffix(" test"))?;
            count.parse::<usize>().ok()
        })
        .sum()
}

pub(super) fn cargo_test_list_ids(stdout: &str, stderr: &str) -> Vec<String> {
    let mut ids = stdout
        .lines()
        .chain(stderr.lines())
        .filter_map(|line| line.trim().strip_suffix(": test"))
        .map(str::to_string)
        .collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    ids
}

pub(super) fn cargo_test_result(
    command: &str,
    runner_exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> Option<AgentTaskGateTestResult> {
    if !is_cargo_test_declaration(command) {
        return None;
    }

    let mut passed = 0;
    let mut failed = 0;
    let mut filtered = 0;
    let mut found_summary = false;
    for line in stdout.lines().chain(stderr.lines()) {
        let Some(summary) = cargo_test_summary(line) else {
            continue;
        };
        found_summary = true;
        passed += summary.passed;
        failed += summary.failed;
        filtered += summary.filtered;
    }
    found_summary.then_some(AgentTaskGateTestResult {
        runner: "cargo".to_string(),
        total: passed + failed,
        passed,
        failed,
        filtered,
        runner_exit_code,
    })
}

pub(super) fn is_cargo_test_declaration(command: &str) -> bool {
    let tokens = crate::agent_task::tokenize_command(command);
    cargo_test_index(&tokens).is_some()
}

pub(super) fn cargo_test_index(tokens: &[String]) -> Option<usize> {
    let mut index = 0;
    while tokens
        .get(index)
        .is_some_and(|token| is_environment_assignment(token))
    {
        index += 1;
    }
    let Some(first_command) = tokens.get(index) else {
        return None;
    };
    let cargo_index = if first_command == "cargo" {
        index
    } else if first_command == "timeout" {
        let Some(cargo_index) = timeout_cargo_index(&tokens, index + 1) else {
            return None;
        };
        cargo_index
    } else {
        return None;
    };
    is_cargo_test_subcommand(&tokens[cargo_index + 1..]).then_some(cargo_index)
}

pub(super) fn timeout_cargo_index(tokens: &[String], mut index: usize) -> Option<usize> {
    while tokens
        .get(index)
        .is_some_and(|token| token.starts_with('-'))
    {
        let takes_value = matches!(
            tokens[index].as_str(),
            "-k" | "--kill-after" | "-s" | "--signal"
        );
        index += 1 + usize::from(takes_value);
    }
    // `timeout` requires a duration immediately before the wrapped program.
    index += 1;
    tokens
        .get(index)
        .is_some_and(|token| token == "cargo")
        .then_some(index)
}

pub(super) fn is_environment_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|character| character == '_' || character.is_ascii_alphanumeric())
}

pub(super) fn is_cargo_test_subcommand(tokens: &[String]) -> bool {
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if token == "test" {
            return true;
        }
        if token.starts_with('+') || token.starts_with('-') {
            let takes_value = matches!(token.as_str(), "--color" | "-C" | "--config" | "-Z");
            index += 1 + usize::from(takes_value);
            continue;
        }
        return false;
    }
    false
}

/// Counts from one libtest `test result:` summary line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CargoTestSummary {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
    pub filtered: u64,
}

pub(super) fn cargo_test_summary(line: &str) -> Option<CargoTestSummary> {
    let line = line.trim();
    // A failing run still reports how many tests the filter selected.
    let rest = line
        .strip_prefix("test result: ok. ")
        .or_else(|| line.strip_prefix("test result: FAILED. "))?;
    let (passed, rest) = cargo_summary_count(rest, " passed; ")?;
    let (failed, rest) = cargo_summary_count(rest, " failed; ")?;
    let (ignored, rest) = cargo_summary_count(rest, " ignored; ")?;
    let (_, rest) = cargo_summary_count(rest, " measured; ")?;
    let (filtered, duration) = cargo_summary_count(rest, " filtered out; finished in ")?;
    let duration = duration.strip_suffix('s')?;
    (!duration.is_empty()
        && duration
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.'))
    .then_some(CargoTestSummary {
        passed,
        failed,
        ignored,
        filtered,
    })
}

pub(super) fn cargo_summary_count<'a>(text: &'a str, suffix: &str) -> Option<(u64, &'a str)> {
    let (count, rest) = text.split_once(suffix)?;
    Some((count.parse().ok()?, rest))
}

pub(crate) fn text_tail(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}
