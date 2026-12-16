use super::*;

#[test]
fn gate_phase_slug_is_stable_and_bounded() {
    for (label, command, expected) in [
        (Some("Cargo TEST!"), "ignored", "gate.cargo-test"),
        (None, "set -eu\n\ncargo fmt --check", "gate.cargo-fmt-check"),
        (None, "set -e\n!!!", "gate.gate-7"),
        (Some("!!!"), "cargo test", "gate.gate-7"),
        (
            None,
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "gate.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
    ] {
        assert_eq!(super::super::gate_phase_name(label, command, 7), expected);
    }
}

#[test]
fn review_test_gate_evidence_names_failing_test_despite_stdout_cap() {
    let (stdout, stderr) = huge_review_test_failure_capture();
    let failing = "homeboy-agents::agent_task_gate::tests::needle_gate_regression";
    let evidence =
        gate_failure_evidence("homeboy review test homeboy", 100, &stdout, &stderr, None);
    assert_eq!(
        evidence.classification,
        AgentTaskGateFailureClassification::CandidateCode
    );
    assert_eq!(
        evidence.failed_tests.len(),
        1,
        "{:?}",
        evidence.failed_tests
    );
    assert_eq!(evidence.failed_tests[0].id, failing);
    assert!(evidence.failed_tests[0].message.contains("needle mismatch"));
    assert!(evidence.failed_tests[0]
        .output
        .contains("panicked at crates/homeboy-agents/src/agent_task_gate.rs:42:9"));
    assert!(
        evidence.agent_feedback.contains(failing),
        "{}",
        evidence.agent_feedback
    );
    assert!(evidence.agent_feedback.contains("needle mismatch"));
    assert!(evidence.agent_feedback.len() < 8 * 1024);

    // The persisted gate report carries the structured field, and the
    // shared excerpt (CLI status/diagnose and the gate-fix prompt) shows it.
    let report = AgentTaskGateReport::new(
        "homeboy-review-test",
        legacy_gate_argv("homeboy review test homeboy"),
        100,
        &stdout,
        &stderr,
        Some(evidence),
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
        AgentTaskGateEnvironment::default(),
    );
    let value = serde_json::to_value(&report).expect("report json");
    assert_eq!(value["failure_evidence"]["failed_tests"][0]["id"], failing);
    let excerpt = failure_excerpt::gate_failure_excerpt(&report).expect("excerpt");
    assert!(excerpt.contains("failed tests (1):"), "{excerpt}");
    assert!(excerpt.contains(failing), "{excerpt}");
    assert!(excerpt.contains("needle mismatch"), "{excerpt}");
}

#[test]
fn review_test_gate_evidence_falls_back_to_complete_json_failed_ids() {
    let stdout = r#"{"data":{"test_runtime_evidence":{"failed_test_ids":["a::fails"],"status":"complete","tests":[{"id":"a::fails"},{"id":"a::passes"}]}},"success":false}"#;
    let evidence = gate_failure_evidence("homeboy review test demo", 1, stdout, "", None);
    assert_eq!(evidence.failed_tests.len(), 1);
    assert_eq!(evidence.failed_tests[0].id, "a::fails");
    assert!(evidence.agent_feedback.contains("`a::fails`"));
    let plain = gate_failure_evidence("./verify", 1, "boom", "", None);
    assert!(plain.failed_tests.is_empty());
    assert!(plain.agent_feedback.contains("stdout/stderr tails"));
}

/// A gate whose dependency resolver refused a partial dependency graph never
/// judged the code, even when every test it did run passed (#20597).
#[test]
fn unresolved_declared_dependencies_are_environment_failures() {
    let resolver = "Error: Could not resolve WordPress validation dependency 'data-machine'\n\
Error: 1 declared WordPress validation dependency(ies) could not be resolved: data-machine\n\
Error: Refusing to continue with a partial dependency graph; results would not reflect the component under test.\n";
    let summary = "Resolved dependency 'data-machine' via final validation dependency path: /tmp/deps/data-machine\n\
[test-results] Total: 613, Passed: 613, Failed: 0, Skipped: 0\n";
    for (stdout, stderr) in [
        (format!("{resolver}{summary}"), String::new()),
        (summary.to_string(), resolver.to_string()),
    ] {
        let evidence = gate_failure_evidence(
            "homeboy review test extrachill-events",
            1,
            &stdout,
            &stderr,
            None,
        );
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::Environment,
            "{evidence:#?}"
        );
        assert!(
            evidence.summary.contains(
                "gate environment failed: Error: 1 declared WordPress validation dependency(ies) could not be resolved: data-machine"
            ),
            "{}",
            evidence.summary
        );
    }
    let graph = gate_failure_evidence(
        "./verify",
        1,
        "Refusing to continue with a partial dependency graph\n",
        "",
        None,
    );
    assert_eq!(
        graph.classification,
        AgentTaskGateFailureClassification::Environment
    );
}
#[test]
fn unresolved_component_lint_base_is_unavailable_without_verdict() {
    let workspace = tempfile::tempdir().unwrap();
    let report = super::super::run_gate_command_with_timeout(
        workspace.path(),
        1,
        "HOMEBOY_LINT_BASE=0000000000000000000000000000000000000000 false",
        super::super::AgentTaskGateVisibility::Visible,
        super::super::AgentTaskGateRevealPolicy::FullEvidence,
        workspace.path(),
        std::time::Duration::from_secs(10),
        &super::super::AgentTaskGateEnvironmentPolicy::default(),
        &[],
    )
    .unwrap();
    assert_eq!(
        report.status,
        super::super::AgentTaskGateStatus::Unavailable
    );
    assert!(report.failure_evidence.is_none());
    assert_eq!(report.exit_code, 0);
    let summary = HomeboyGateResult::from(report).summary;
    assert!(
        summary.contains(
            "Lab gate did not execute: [validation.invalid_argument] gate.base: recorded Cook base 0000000000000000000000000000000000000000 is unavailable"
        ),
        "{summary}"
    );
}

/// A lint base the shell computes at runtime is not a revision Homeboy can
/// pre-resolve from the program text; the gate runs and resolves it (#20111).
#[test]
fn shell_expanded_component_lint_base_executes_the_gate() {
    for command in [
        "B=$(git merge-base origin/main HEAD); HOMEBOY_LINT_BASE=$B homeboy review lint x",
        "HOMEBOY_LINT_BASE=`git merge-base origin/main HEAD` homeboy review lint x",
    ] {
        assert_eq!(
            super::super::component_lint_base(command),
            None,
            "{command}"
        );
    }
    assert_eq!(
        super::super::component_lint_base("HOMEBOY_LINT_BASE=abc123 homeboy review lint x"),
        Some("abc123")
    );
    let workspace = tempfile::tempdir().unwrap();
    let report = super::super::run_gate_command_with_timeout(
        workspace.path(),
        1,
        "B=unresolved; HOMEBOY_LINT_BASE=$B true",
        super::super::AgentTaskGateVisibility::Visible,
        super::super::AgentTaskGateRevealPolicy::FullEvidence,
        workspace.path(),
        std::time::Duration::from_secs(10),
        &super::super::AgentTaskGateEnvironmentPolicy::default(),
        &[],
    )
    .unwrap();
    assert_eq!(report.status, super::super::AgentTaskGateStatus::Succeeded);
}

/// A bash-only gate program under dash dies on line 1 with exit 2 on the
/// candidate and the baseline alike. That is a broken gate declaration,
/// not inherited infrastructure (Extra-Chill/homeboy#15305). Shell syntax
/// errors are the same declaration failure.
#[test]
fn shell_interpreter_rejections_are_gate_declaration_failures() {
    for stderr in [
        "sh: 3: Syntax error: \"(\" unexpected\n",
        "sh: 1: Bad substitution\n",
        "sh: line 4: syntax error near unexpected token `fi'\n",
    ] {
        let evidence = gate_failure_evidence("./verify", 2, "", stderr, None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::GateDeclaration,
            "stderr {stderr:?}"
        );
    }
    let evidence = gate_failure_evidence(
        "set -euo pipefail\necho VERIFY OK\n",
        2,
        "",
        "sh: 1: set: Illegal option -o pipefail\n",
        None,
    );
    assert_eq!(
        evidence.classification,
        AgentTaskGateFailureClassification::GateDeclaration
    );
    assert!(
        evidence.summary.contains("Illegal option -o pipefail"),
        "summary must name the interpreter rejection: {}",
        evidence.summary
    );
    assert!(
        evidence.agent_feedback.contains("POSIX `sh -c`"),
        "feedback must explain the gate shell: {}",
        evidence.agent_feedback
    );
}

/// A Homeboy setup/infrastructure error (structured envelope, exit 2)
/// never produced a candidate verdict, so it must not ask the provider to
/// rewrite code (Extra-Chill/homeboy#17585). It is the gate environment
/// failing, so it is classified as infrastructure and names the setup error.
#[test]
fn homeboy_setup_errors_are_not_candidate_failures() {
    let stdout = r#"{"success":false,"diagnostics":{"code":"extension.execution_failed","failure_digest":{"summary":"dependency install failed"}}}"#;
    let evidence = gate_failure_evidence("homeboy review lint demo", 2, stdout, "", None);
    assert_eq!(
        evidence.classification,
        AgentTaskGateFailureClassification::Environment
    );
    assert!(evidence.stdout_tail.contains("dependency install failed"));
    assert!(
        evidence
            .summary
            .contains("gate environment unavailable: Homeboy gate setup failed before a candidate verdict: dependency install failed"),
        "{}",
        evidence.summary
    );
    assert!(evidence
        .agent_feedback
        .contains("Do not rewrite candidate code"));
    for (exit_code, output) in [(1, stdout), (2, "lint failed")] {
        let evidence = gate_failure_evidence("verify", exit_code, output, "", None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::CandidateCode
        );
    }
}

/// #20251: a lint runner that failed on infrastructure (PHPStan's `No files
/// found to analyse.` exits 1) is rendered by `homeboy review lint` with the
/// documented infrastructure exit code, so the gate classifies it as the
/// environment and never as a candidate rejection.
#[test]
fn lint_infrastructure_failure_envelope_is_an_environment_gate_failure() {
    use homeboy_core::extension::lint::{report, LintRunWorkflowResult};
    use homeboy_core::finding::FindingProducerSummary;
    let (output, exit_code) = report::from_main_workflow(LintRunWorkflowResult {
        status: "error".to_string(),
        component: "fixture".to_string(),
        exit_code: 1,
        harness_error: false,
        infrastructure_failure: true,
        autofix: None,
        hints: None,
        baseline_comparison: None,
        baseline_provenance: None,
        formatting_findings: None,
        findings: Some(Vec::new()),
        producer_summaries: vec![FindingProducerSummary::new(
            "homeboy-extension-runner",
            "error",
        )],
        summary: None,
        self_check_capture: None,
        cargo_target: None,
        extension_phase_timings: Vec::new(),
    });
    assert_eq!(
        exit_code,
        homeboy_extension_contract::PHASE_INFRASTRUCTURE_EXIT_CODE
    );
    let stdout = serde_json::json!({ "success": false, "data": output }).to_string();
    let evidence = gate_failure_evidence(
        "homeboy review lint fixture --changed-since origin/main",
        exit_code,
        &stdout,
        "",
        None,
    );
    assert_eq!(
        evidence.classification,
        AgentTaskGateFailureClassification::Environment,
        "{}",
        evidence.summary
    );
    assert!(
        evidence
            .summary
            .contains("lint runner infrastructure failure"),
        "{}",
        evidence.summary
    );
}

/// A Homeboy gate that fails its own capability preflight never checked
/// the candidate, so it must stop the Cook instead of asking for code changes.
#[test]
fn homeboy_gate_with_unresolved_target_is_a_gate_declaration_failure() {
    let capability_preflight = r#"{
  "success": false,
  "error": {
    "code": "validation.invalid_argument",
    "message": "Invalid argument 'extension': Component 'extrachill' has no linked extensions that provide test support, and 1 manifest(s) could not be read: wordpress",
    "details": {
      "field": "extension",
      "review_capability_preflight": {
        "capability": "test",
        "effective_component": { "id": "extrachill" }
      }
    },
    "hints": [
      { "message": "Review capability preflight failed before resource admission or Lab routing; repair the component capability, then retry the same command." }
    ]
  }
}"#;
    let component_not_found = r#"{
  "schema": "homeboy/command-result/v3",
  "command": "review",
  "operation": "test",
  "success": false,
  "exit_code": 2,
  "status": "failed",
  "summary": "Component not found",
  "diagnostics": {
    "code": "component.not_found",
    "message": "Component not found",
    "details": { "id": "blocks-engine" },
    "hints": [ { "message": "Run 'homeboy component list' to see available components" } ],
    "failure_digest": { "summary": "Component not found" }
  }
}
"#;
    let extension_unsupported = r#"{
  "schema": "homeboy/command-result/v3",
  "success": false,
  "exit_code": 2,
  "diagnostics": {
    "code": "extension.unsupported",
    "message": "No extension provider configured for component 'blocks-engine'",
    "details": { "component_id": "blocks-engine" }
  }
}"#;
    for (component, stdout, diagnostic) in [
        (
            "extrachill",
            capability_preflight,
            "manifest(s) could not be read: wordpress",
        ),
        (
            "blocks-engine",
            component_not_found,
            "component.not_found: Component not found",
        ),
        (
            "blocks-engine",
            extension_unsupported,
            "extension.unsupported: No extension provider configured",
        ),
    ] {
        let evidence = gate_failure_evidence(
            &format!("homeboy review test {component}"),
            2,
            stdout,
            "",
            None,
        );
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::GateDeclaration,
            "{stdout}"
        );
        assert!(
            evidence.summary.contains(diagnostic),
            "{}",
            evidence.summary
        );
        assert!(
            !evidence.agent_feedback.contains("Fix the code"),
            "{}",
            evidence.agent_feedback
        );
    }
}

#[test]
fn homeboy_gate_capability_failure_summary_preserves_resolved_source_path() {
    let stdout = json!({
        "success": false,
        "diagnostics": {
            "code": "extension.unsupported",
            "message": "No extension provider configured for component 'data-machine-events'",
            "details": {"review_capability_preflight": {"effective_component": {
                "source_path": "/lab/worktree/plugins/data-machine-events"
            }}}
        }
    })
    .to_string();
    for (out, err) in [(stdout.as_str(), ""), ("", stdout.as_str())] {
        let evidence =
            gate_failure_evidence("homeboy review test data-machine-events", 2, out, err, None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::GateDeclaration
        );
        assert!(evidence.summary.contains("extension.unsupported: No extension provider configured for component 'data-machine-events'"));
        assert!(evidence
            .summary
            .contains("resolved source_path: /lab/worktree/plugins/data-machine-events"));
        assert!(!evidence.summary.contains("could not resolve"));
    }
}

/// A Homeboy result that resolved its target and then failed is ordinary
/// candidate feedback, as is a successful result.
#[test]
fn homeboy_gate_that_resolved_its_target_stays_candidate_code() {
    for stdout in [
        r#"{"success": false, "diagnostics": {"code": "validation.invalid_argument", "details": {}}}"#,
        r#"{"success": true, "diagnostics": {"code": "component.not_found"}}"#,
        "{\"success\": false}",
        "component.not_found\n",
    ] {
        let evidence = gate_failure_evidence("homeboy review test demo", 1, stdout, "", None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::CandidateCode,
            "{stdout}"
        );
    }
}

#[test]
fn libtest_environment_names_are_not_diagnostics() {
    for status in ["ok", "ignored", "ignored, needs space", "FAILED"] {
        for name in [
            "staging_enospc_is_retryable",
            "toolchain_not found",
            "workspace staging failed",
            "spawn_enoent",
            "no space left on device",
            "gate_environment_unavailable",
        ] {
            for output in [
                format!("test {name} ... {status}\n"),
                format!("..test {name} has been running for over 60 seconds\n"),
            ] {
                assert_eq!(gate_environment_error(&output, ""), None, "{output}");
                assert_eq!(gate_environment_error("", &output), None, "{output}");
            }
        }
    }
    assert_eq!(
        gate_environment_error("test result: FAILED. enospc", ""),
        None
    );
}

/// Nextest status lines are test metadata: a passing test named after an
/// environment signature is not a diagnostic, and FAIL/TIMEOUT/signal lines
/// are failed tests, while a real diagnostic line still reads as environment.
#[test]
fn nextest_status_lines_classify_as_test_metadata() {
    const PASS_ENV_NAME: &str = "        PASS [   0.169s] (1701/4416) homeboy-agents cook_delivery::tests::stored_gates_deferred_reads_as_gate_environment_unavailable";
    const TIMEOUT: &str = "     TIMEOUT [ 120.238s] (2075/4416) homeboy-agents agent_task_service::cook::tests::unavailable_gates_regate_the_same_candidate_before_settling";
    const FAIL: &str =
        "        FAIL [   0.004s] (12/4416) homeboy-cli commands::cook::tests::renders_summary";
    const SIGKILL: &str = "     SIGKILL [   3.100s] homeboy::cli_binary daemon_chaos::enospc_kill";
    const SLOW: &str =
        "        SLOW [>  60.000s] (───────) homeboy-agents workspace::staging_enospc_is_retryable";
    const SUMMARY: &str = "     Summary [ 121.004s] 2082 tests run: 2081 passed, 1 timed out, 0 skipped; gate_environment_unavailable";
    const ENOSPC: &str = "error: failed to write /tmp/out: No space left on device (os error 28)";
    let cases: [(&[&str], AgentTaskGateFailureClassification, &[&str]); 5] = [
        (
            &[PASS_ENV_NAME, SLOW, TIMEOUT, SUMMARY],
            AgentTaskGateFailureClassification::CandidateCode,
            &["agent_task_service::cook::tests::unavailable_gates_regate_the_same_candidate_before_settling"],
        ),
        (
            &[PASS_ENV_NAME, FAIL, SIGKILL, FAIL, SUMMARY],
            AgentTaskGateFailureClassification::CandidateCode,
            &[
                "commands::cook::tests::renders_summary",
                "daemon_chaos::enospc_kill",
            ],
        ),
        (
            &[PASS_ENV_NAME, SLOW, SUMMARY],
            AgentTaskGateFailureClassification::CandidateCode,
            &[],
        ),
        (
            &[PASS_ENV_NAME, ENOSPC],
            AgentTaskGateFailureClassification::Environment,
            &[],
        ),
        (
            &[PASS_ENV_NAME, TIMEOUT, ENOSPC],
            AgentTaskGateFailureClassification::Environment,
            &["agent_task_service::cook::tests::unavailable_gates_regate_the_same_candidate_before_settling"],
        ),
    ];
    for (lines, classification, failed) in cases {
        let stderr = lines.join("\n");
        let evidence = gate_failure_evidence("cargo nextest run --lib", 100, "", &stderr, None);
        assert_eq!(evidence.classification, classification, "{stderr}");
        let ids: Vec<&str> = evidence
            .failed_tests
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, failed, "{stderr}");
        assert!(!evidence.summary.contains("PASS"), "{}", evidence.summary);
        for id in failed {
            if classification == AgentTaskGateFailureClassification::CandidateCode {
                assert!(evidence.summary.contains(id), "{}", evidence.summary);
            }
        }
        if classification == AgentTaskGateFailureClassification::Environment {
            assert!(evidence.summary.contains(ENOSPC), "{}", evidence.summary);
        }
    }
}

#[test]
fn libtest_failed_tests_outrank_environment_signature_mentions() {
    let stdout = "test workspace::staging_enospc_is_retryable ... ok\ntest refresh_with_active_jobs ... FAILED\ntest result: FAILED. 1 passed; 1 failed\n";
    for stderr in ["", "checking enospc recovery"] {
        let evidence = gate_failure_evidence("cargo test --lib", 101, stdout, stderr, None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::CandidateCode
        );
        assert_eq!(evidence.failed_tests[0].id, "refresh_with_active_jobs");
        assert!(evidence.summary.contains("refresh_with_active_jobs"));
        assert!(!evidence.summary.contains("staging_enospc"));
        assert!(evidence.agent_feedback.contains("These tests failed"));
    }
    for diagnostic in [
        "error: failed to write /tmp/output: No space left on device (os error 28)",
        "Error: spawn cargo ENOENT",
    ] {
        // A bare signature must not hide a later genuine diagnostic either.
        let stderr = format!("checking enospc recovery\n{diagnostic}");
        let evidence = gate_failure_evidence("cargo test --lib", 101, stdout, &stderr, None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::Environment
        );
        assert!(evidence.summary.contains(diagnostic));
    }
}

#[test]
fn infrastructure_output_is_not_a_candidate_verdict() {
    for output in [
        "Error: spawn /gate-home/.studio/php-bin/8.4.27-studio-1/php ENOENT",
        "error: toolchain 'nightly' is not installed",
        "No space left on device",
        "lab_workspace_dependency_hydration failed",
        "runner.lab_transport_failure: connection reset",
        "workspace staging failed: connection closed",
    ] {
        let evidence = gate_failure_evidence("verify", 1, "", output, None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::Environment,
            "{output}"
        );
        assert!(evidence.summary.contains(output));
        assert!(evidence.agent_feedback.contains("Preserve the candidate"));
    }
    let evidence = gate_failure_evidence("verify", 1, "", "assertion failed: left == right", None);
    assert_eq!(
        evidence.classification,
        AgentTaskGateFailureClassification::CandidateCode
    );
}

#[test]
fn missing_gate_executables_are_environment_failures() {
    for (command, code, stdout, stderr, bin) in [
        ("nginx -t", 127, "", "sh: 1: nginx: not found\n", "nginx"),
        (
            "tsc",
            127,
            "",
            "sh: line 1: tsc: command not found\n",
            "tsc",
        ),
        (
            "pnpm exec tsc",
            254,
            "ERR_PNPM_RECURSIVE_EXEC_FIRST_FAIL Command \"tsc\" not found",
            "",
            "tsc",
        ),
        (
            "pnpm exec tsc",
            254,
            "",
            "ERR_PNPM_RECURSIVE_EXEC_FIRST_FAIL Command \"tsc\" not found",
            "tsc",
        ),
        (
            "pnpm exec tsc",
            254,
            "Command \"tsc\" not found",
            "ERR_PNPM_RECURSIVE_EXEC_FIRST_FAIL",
            "tsc",
        ),
        (
            "npx tsc",
            1,
            "",
            "npm error could not determine executable to run",
            "tsc",
        ),
    ] {
        let evidence = gate_failure_evidence(command, code, stdout, stderr, None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::Environment
        );
        assert_eq!(
            evidence.summary,
            format!("gate environment cannot run `{bin}`: executable not found")
        );
        assert!(evidence
            .agent_feedback
            .contains("Environment failure, not candidate-code feedback"));
        assert!(evidence.agent_feedback.contains("preserved candidate"));
        let mut report = AgentTaskGateReport::skipped(
            "gate-1",
            vec![command.to_string()],
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            "fixture",
        );
        report.status = AgentTaskGateStatus::Failed;
        report.failure_evidence = Some(evidence);
        report.accept_inherited_failure();
        assert_eq!(report.status, AgentTaskGateStatus::Failed, "{command}");
    }
}

#[test]
fn composer_missing_dev_tool_cannot_be_accepted_as_inherited() {
    let temp = tempfile::tempdir().unwrap();
    let command = "printf '%s\\n' 'sh: 1: phpcs: not found' 'Script phpcs --standard=phpcs.xml.dist handling the lint:php event returned with error code 127' >&2; exit 1";
    let mut report = run_gate_command(temp.path(), 1, command).unwrap();
    report.accept_inherited_failure();
    assert_eq!(report.status, AgentTaskGateStatus::Failed);
    let evidence = report.failure_evidence.unwrap();
    assert_eq!(
        evidence.classification,
        AgentTaskGateFailureClassification::Environment
    );
    assert!(evidence.summary.contains("`phpcs`"));
    assert!(evidence
        .agent_feedback
        .contains("Composer dev dependencies in subdirectories"));
}

/// Ordinary failures stay candidate feedback: a shell message on a
/// non-syntax exit status, a test's own "syntax error", or prose that
/// merely mentions the capability-preflight marker.
#[test]
fn ordinary_gate_failures_stay_candidate_code() {
    let prose = gate_failure_evidence(
        "./verify",
        1,
        "test review_capability_preflight_parser ... FAILED\n",
        "",
        None,
    );
    assert_eq!(
        prose.classification,
        AgentTaskGateFailureClassification::CandidateCode
    );
    for (exit_code, stderr) in [
        (1, "test fixture: not found\n"),
        (127, "sh: 1: ./bin/check: not found\n"),
        (1, "sh: 1: set: Illegal option -o pipefail\n"),
        (2, "VERIFY FAIL: README lacks target\n"),
        (2, "parser test: syntax error in fixture.conf\n"),
    ] {
        let evidence = gate_failure_evidence("./verify", exit_code, "", stderr, None);
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::CandidateCode,
            "exit {exit_code} stderr {stderr:?}"
        );
    }
}

/// An inconclusive comparison round-trips the reason it could not conclude;
/// a conclusive one omits the field, and reports persisted before the field
/// existed still decode.
#[test]
fn baseline_comparison_diagnostic_is_optional_on_the_wire() {
    let legacy: AgentTaskGateBaselineComparison = serde_json::from_value(serde_json::json!({
        "base_ref": "abc",
        "exit_code": 124,
        "failure_fingerprint": "",
        "matches_candidate_failure": false,
        "result": "inconclusive"
    }))
    .expect("deserialize legacy report");
    assert_eq!(legacy.diagnostic, None);
    assert!(serde_json::to_value(&legacy)
        .unwrap()
        .get("diagnostic")
        .is_none());

    let comparison = AgentTaskGateBaselineComparison {
        base_ref: "abc".to_string(),
        exit_code: 124,
        failure_fingerprint: String::new(),
        matches_candidate_failure: false,
        result: AgentTaskGateDifferentialResult::Inconclusive,
        diagnostic: Some("baseline replay failed: boom".to_string()),
        failure_attribution: None,
    };
    let json = serde_json::to_value(&comparison).expect("serialize");
    assert_eq!(json["diagnostic"], "baseline replay failed: boom");
    let back: AgentTaskGateBaselineComparison = serde_json::from_value(json).expect("deserialize");
    assert_eq!(back, comparison);
}

/// `--gate-no-progress-timeout-seconds` (and the wall-clock budget) must
/// reach a Lab runner even for gate runs that do not thread explicit
/// supervision, such as the verified-base differential replays. Those runs
/// execute inside the declared `with_gate_supervision` scope, and the request
/// builder must carry that scope's budgets instead of hardcoded 300s/1800s
/// defaults (Extra-Chill/homeboy#15856).
#[test]
fn lab_gate_request_budgets_inherit_the_declared_supervision_scope() {
    struct CapturingTransport {
        previous: Arc<dyn placement::LabGateTransport>,
        captured: Arc<Mutex<Vec<placement::LabGateRequest>>>,
    }
    impl placement::LabGateTransport for CapturingTransport {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &placement::LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<placement::LabGateReceipt> {
            if request.runner_id != "budget-capture-runner" {
                return self.previous.execute(cwd, request, supervision);
            }
            self.captured.lock().unwrap().push(request.clone());
            Err(Error::new(
                homeboy_core::ErrorCode::RunnerLabTransportFailure,
                "request captured; execution not required",
                serde_json::json!({"gate_disposition": "unavailable"}),
            ))
        }
    }
    let captured = Arc::new(Mutex::new(Vec::new()));
    placement::register_lab_gate_transport(Arc::new(CapturingTransport {
        previous: placement::active_transport(),
        captured: Arc::clone(&captured),
    }));
    let workspace = tempfile::tempdir().expect("gate workspace");
    let environment = AgentTaskGateEnvironmentPolicy {
        lab_runner: Some("budget-capture-runner".to_string()),
        ..Default::default()
    };
    let declared = VerifyGateOptions {
        gate_timeout_seconds: 2100,
        gate_no_progress_timeout_seconds: 1500,
        ..Default::default()
    };
    // The verified-base differential replay shape: an explicit wall-clock
    // deadline, no explicit supervision, inside the declared scope.
    crate::agent_task_promotion::with_gate_supervision(declared.declared_supervision(), || {
        run_gate_command_with_timeout(
            workspace.path(),
            1,
            "true",
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            workspace.path(),
            declared.gate_timeout(),
            &environment,
            &[],
        )
    })
    .expect("a refused transport yields a non-execution gate report");
    let requests = captured.lock().expect("captured requests");
    let request = requests.last().expect("captured Lab gate request");
    assert_eq!(
        (request.timeout_seconds, request.no_progress_timeout_seconds),
        (2100, 1500),
        "the Lab request must carry the declared budgets, not defaults"
    );
}

/// #16262: a verified-base (inherited-failure) replay of a Lab gate
/// rebuilds its request from the candidate report's environment. That
/// replay must still ask the runner to hydrate the baseline workspace, or
/// the baseline would replay without the dependencies the candidate had.
#[test]
fn lab_gate_replay_policy_requests_runner_side_hydration() {
    let mut environment = AgentTaskGateEnvironment::default();
    environment.lab_runner = Some("lab".to_string());
    let policy = environment.replay_policy();
    assert_eq!(policy.lab_runner.as_deref(), Some("lab"));
    assert!(policy.hydrate_dependencies);
}

/// #14731: `homeboy review test` and equivalent portable-Lab-route
/// commands exit `0` and print the runner-wait marker when they
/// could not execute under the resolved placement. Reading exit code
/// alone misread this as a passing gate; this pins the marker-based
/// classification as `Deferred`, distinct from both `Succeeded` and
/// `Failed`; ordinary stdout keeps the exit-code classification.
#[test]
fn a_runner_wait_marker_on_stdout_classifies_as_deferred_regardless_of_exit_code() {
    for (exit_code, stdout, expected) in [
        (0, "ok", AgentTaskGateStatus::Succeeded),
        (1, "", AgentTaskGateStatus::Failed),
    ] {
        let report = AgentTaskGateReport::new(
            "gate-1",
            legacy_gate_argv("true"),
            exit_code,
            stdout,
            String::new(),
            None,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            AgentTaskGateEnvironment::default(),
        );
        assert_eq!(report.status, expected, "exit_code={exit_code}");
    }
    for exit_code in [0, 1] {
        let report = AgentTaskGateReport::new(
            "gate-1",
            vec![
                "sh".to_string(),
                "-lc".to_string(),
                "homeboy review test homeboy".to_string(),
            ],
            exit_code,
            r#"{"schema":"homeboy/runner-wait-step/v1","status":"deferred","job_id":"step-fixture","command":"review test"}"#,
            String::new(),
            None,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            AgentTaskGateEnvironment::default(),
        );
        assert_eq!(
            report.status,
            AgentTaskGateStatus::Deferred,
            "exit_code={exit_code}"
        );
    }
}

/// Serializes tests that mutate process-global environment state.
///
/// This must be the lock core hands out, not a module-local one. Rust runs
/// a crate's tests as threads in a single process, so a `Mutex` scoped to
/// this module only orders `agent_task_gate`'s own tests against each
/// other, while every other module in the binary keeps running against the
/// same environment. That is how a `HOME` mutation here went unnoticed.
pub(super) fn env_mutex() -> std::sync::MutexGuard<'static, ()> {
    homeboy_core::test_support::env_lock()
}

/// Run tests that change cwd or replace `PATH` in a child process. An env
/// lock cannot protect unrelated tests that resolve paths or spawn commands
/// without taking the lock (#14832, #19618).
///
/// Returns `true` only inside the child selected for this test, where the
/// caller runs its body. Hold [`env_mutex`] when launching the child so it
/// doesn't inherit another test's temporary environment.
pub(super) fn rerun_alone_for_process_isolation(module: &str, test: &str) -> bool {
    const CHILD_ENV: &str = "HOMEBOY_TEST_GATE_ISOLATED_CHILD";
    let test_name = homeboy_core::test_support::harness_test_name(module, test);
    if std::env::var(CHILD_ENV).as_deref() == Ok(test_name.as_str()) {
        return true;
    }
    let output = homeboy_core::test_support::run_child_test(
        std::process::Command::new(std::env::current_exe().expect("current test executable"))
            .args(["--exact", &test_name, "--nocapture"])
            .env(CHILD_ENV, &test_name),
        &test_name,
    );
    assert!(
        output.status.success(),
        "{test_name} failed in its isolated child:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[test]
fn cargo_test_results_preserve_selected_counts_without_rejecting_broad_gates() {
    let summary = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 1675 filtered out; finished in 0.00s\n";
    let zero = cargo_test_result(
        "RUSTFLAGS=-Dwarnings timeout 30 cargo --quiet test selected_test -- --exact",
        0,
        summary,
        "",
    )
    .expect("Cargo summary is parsed");
    assert_eq!(zero.total, 0);
    assert_eq!(zero.filtered, 1675);

    let empty = cargo_test_result(
            "cargo test --locked -p empty-crate",
            0,
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
            "",
        )
        .expect("empty Cargo summary is parsed");
    assert_eq!(empty.total, 0);
    assert_eq!(empty.filtered, 0);

    let selected = cargo_test_result(
            "cargo test --locked selected_test",
            0,
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1674 filtered out; finished in 0.00s\n",
            "",
        )
        .expect("Cargo summary is parsed");
    assert_eq!(selected.total, 1);
    assert_eq!(selected.passed, 1);
    assert_eq!(effective_gate_exit_code(0, None), 0);

    assert!(cargo_test_result("echo cargo test", 0, summary, "").is_none());
    assert!(cargo_test_result("timeout 30 echo cargo test", 0, summary, "").is_none());
    assert!(cargo_test_result(
        "cargo test",
        0,
        "test result: ok. 0 passed; 0 failed; arbitrary output",
        "",
    )
    .is_none());
}

#[test]
fn a_quiet_focused_gate_counts_tests_from_cargo_summaries() {
    let command = "cargo test -q -p homeboy-lab-runner --lib workspace";
    for (stdout, exit) in [
            ("running 34 tests\n..................................\ntest result: ok. 34 passed; 0 failed; 0 ignored; 0 measured; 2018 filtered out; finished in 10.36s\n", 0),
            ("running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 2052 filtered out; finished in 0.00s\n", 1),
        ] {
            let result = cargo_test_result(command, 0, stdout, "");
            let selection = cargo_selection(command, &[], stdout, "", result.as_ref()).unwrap();
            assert_eq!(effective_gate_exit_code(0, Some(&selection)), exit, "{stdout}");
        }

    // A quiet substring filter whose selected tests fail is a candidate
    // failure, not `invalid_focused_cargo_selection`: a FAILED summary, or
    // a harness that died before its summary, still counts the selection.
    let command = "cargo test -q -p homeboy-cli --lib status";
    for stdout in [
        "running 241 tests\n....F.F\nfailures:\n    commands::status::tests::a\n    commands::status::tests::b\n\ntest result: FAILED. 239 passed; 2 failed; 0 ignored; 0 measured; 2683 filtered out; finished in 15.98s\n",
        "running 241 tests\n....\nthread 'main' has overflowed its stack\n",
    ] {
        let result = cargo_test_result(command, 101, stdout, "");
        let selection = cargo_selection(command, &[], stdout, "", result.as_ref()).unwrap();
        assert_eq!(selection.selected_count, 241, "{stdout}");
        assert_eq!(effective_gate_exit_code(101, Some(&selection)), 101);
        let evidence = gate_failure_evidence(command, 101, stdout, "", Some(&selection));
        assert_eq!(
            evidence.classification,
            AgentTaskGateFailureClassification::CandidateCode,
            "{}",
            evidence.summary
        );
    }
}

/// A focused Cargo filter is refused at admission, before any provider
/// runs, only when it cannot be part of any test path in the checkout.
#[test]
fn focused_cargo_filters_are_checked_against_the_checkout_at_admission() {
    let workspace = tempfile::tempdir().unwrap();
    let package = workspace.path().join("crates/demo");
    fs::create_dir_all(package.join("src/status")).unwrap();
    fs::write(
        workspace.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/demo\"]\n",
    )
    .unwrap();
    fs::write(package.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(
        package.join("src/lib.rs"),
        "mod status;\n/// Untested: `projection` names no test path.\npub mod projection {}\n",
    )
    .unwrap();
    fs::write(
        package.join("src/status/mod.rs"),
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn summary_bounds_hung_probe() {\n        let _ = \"#[test] fn projection_fixture\";\n    }\n}\n",
    )
    .unwrap();
    let admit = |command: &str| {
        super::super::cargo_selection_admission::reject_unmatched_focused_cargo_filters(
            workspace.path(),
            [&command.to_string()],
        )
    };

    for accepted in [
        "cargo test -q -p demo --lib status",
        "cargo test -p demo --lib hung_probe",
        "cargo test -p demo --lib status::tests::summary",
        "cargo test --workspace --lib tests::summary_bounds_hung_probe",
        // An exact name may be a test the provider is asked to add.
        "cargo test -p demo --lib projection::tests::renders -- --exact",
        // Unresolvable scope stays a runtime decision.
        "cargo test -p unknown --lib projection",
    ] {
        admit(accepted).unwrap_or_else(|error| panic!("{accepted}: {error}"));
    }

    // Neither a module without tests nor a string fixture is a test path.
    let gates = VerifyGateOptions {
        verify: vec!["cargo test -p demo --lib projection".to_string()],
        ..VerifyGateOptions::default()
    };
    let error = gates.preflight(workspace.path()).unwrap_err();
    assert!(error.to_string().contains("selects no tests"), "{error}");
    assert!(error.to_string().contains("-- --exact"), "{error}");
    assert_eq!(
        error.details["failure_classification"],
        "zero_tests_selected"
    );
    assert_eq!(error.details["filter"], "projection");
    assert_eq!(error.retryable, Some(false));
}

#[test]
fn cargo_selection_admits_exact_or_module_prefix_and_keeps_broad_gates_explicit() {
    let focused = cargo_selection(
        "cargo test selected_test -- --exact",
        &[
            "sh".to_string(),
            "-lc".to_string(),
            "cargo test selected_test -- --exact".to_string(),
        ],
        "selected_test: test\nselected_test_unrelated: test\ntest selected_test ... ok\n",
        "",
        None,
    )
    .expect("Cargo selection");
    assert_eq!(focused.mode, "focused");
    assert_eq!(focused.filter_interpretation, "exact");
    assert_eq!(
        focused.discovered_ids,
        vec!["selected_test", "selected_test_unrelated"]
    );
    assert_eq!(focused.selected_ids, vec!["selected_test"]);
    assert_eq!(focused.selected_count, 1);
    assert_eq!(effective_gate_exit_code(0, Some(&focused)), 0);

    let broad = cargo_selection(
            "cargo test --locked",
            &[
                "sh".to_string(),
                "-lc".to_string(),
                "cargo test --locked".to_string(),
            ],
            "selected_test: test\nselected_test_unrelated: test\ntest selected_test ... ok\ntest selected_test_unrelated ... ok\n",
            "",
            None,
        )
        .expect("Cargo selection");
    assert_eq!(broad.mode, "broad");
    assert_eq!(broad.filter_interpretation, "broad_explicit");
    assert_eq!(broad.selected_count, 2);
    assert_eq!(effective_gate_exit_code(0, Some(&broad)), 0);

    let ambiguous = cargo_selection(
            "cargo test selected_test",
            &[
                "sh".to_string(),
                "-lc".to_string(),
                "cargo test selected_test".to_string(),
            ],
            "selected_test: test\nselected_test_unrelated: test\ntest selected_test ... ok\ntest selected_test_unrelated ... ok\n",
            "",
            None,
        )
        .expect("Cargo selection");
    assert_eq!(ambiguous.filter_interpretation, "substring_ambiguous");
    assert_eq!(
        ambiguous.selected_ids,
        vec!["selected_test", "selected_test_unrelated"]
    );
    assert_eq!(ambiguous.selected_count, 2);
    assert_eq!(effective_gate_exit_code(0, Some(&ambiguous)), 0);
    let serialized = serde_json::to_value(&ambiguous).expect("selection evidence serializes");
    assert_eq!(serialized["filter_interpretation"], "substring_ambiguous");
    assert_eq!(serialized["selected_count"], 2);
    let multiple_recovery = ambiguous.recovery.expect("discovery recovery metadata");
    assert_eq!(multiple_recovery.action, "discover_and_choose");
    assert_eq!(multiple_recovery.command, "cargo test -- --list");
    assert_eq!(
        multiple_recovery.candidate_ids,
        vec!["selected_test", "selected_test_unrelated"]
    );

    let non_exact_single = cargo_selection(
        "cargo test selected_test",
        &[
            "sh".to_string(),
            "-lc".to_string(),
            "cargo test selected_test".to_string(),
        ],
        "test selected_test ... ok\n",
        "",
        None,
    )
    .expect("Cargo selection");
    assert_eq!(non_exact_single.selected_count, 1);
    assert_eq!(effective_gate_exit_code(0, Some(&non_exact_single)), 0);
    let serialized_recovery = serde_json::to_value(&non_exact_single)
        .expect("reviewer-facing recovery metadata serializes");
    assert_eq!(
        serialized_recovery["recovery"]["command"],
        "cargo test selected_test -- --exact"
    );
    let one_recovery = non_exact_single.recovery.expect("exact recovery metadata");
    assert_eq!(one_recovery.action, "rerun_exact");
    assert_eq!(
        one_recovery.argv,
        vec!["cargo", "test", "selected_test", "--", "--exact"]
    );
    assert_eq!(one_recovery.command, "cargo test selected_test -- --exact");

    let module = cargo_selection(
        "cargo test session_store",
        &[
            "sh".to_string(),
            "-lc".to_string(),
            "cargo test session_store".to_string(),
        ],
        "test session_store::tests::first ... ok\ntest session_store::tests::second ... ok\n",
        "",
        None,
    )
    .expect("module-prefix Cargo selection");
    assert_eq!(module.filter_interpretation, "module_prefix");
    assert_eq!(module.selected_count, 2);
    assert_eq!(effective_gate_exit_code(0, Some(&module)), 0);

    let prefixed = cargo_selection(
            "RUSTFLAGS=\"-D warnings\" timeout --signal TERM 30 cargo test --locked -p example --test integration --features feature-a selected --lib -- --ignored --nocapture",
            &[
                "sh".to_string(),
                "-lc".to_string(),
                "RUSTFLAGS=\"-D warnings\" timeout --signal TERM 30 cargo test --locked -p example --test integration --features feature-a selected --lib -- --ignored --nocapture".to_string(),
            ],
            "test crate::selected ... ok\n",
            "",
            None,
        )
        .expect("prefixed Cargo selection");
    let prefixed_recovery = prefixed.recovery.expect("prefix-preserving exact recovery");
    assert_eq!(prefixed_recovery.action, "rerun_exact");
    assert_eq!(
        prefixed_recovery.argv,
        vec![
            "RUSTFLAGS=-D warnings",
            "timeout",
            "--signal",
            "TERM",
            "30",
            "cargo",
            "test",
            "--locked",
            "-p",
            "example",
            "--test",
            "integration",
            "--features",
            "feature-a",
            "crate::selected",
            "--lib",
            "--",
            "--ignored",
            "--nocapture",
            "--exact",
        ]
    );
    assert_eq!(
            prefixed_recovery.command,
            "RUSTFLAGS='-D warnings' timeout --signal TERM 30 cargo test --locked -p example --test integration --features feature-a crate::selected --lib -- --ignored --nocapture --exact"
        );

    let zero_match = cargo_selection(
        "cargo test --test integration missing_test --lib -- --ignored --exact",
        &[
            "sh".to_string(),
            "-lc".to_string(),
            "cargo test --test integration missing_test --lib -- --ignored --exact".to_string(),
        ],
        "selected_test: test\nselected_test_unrelated: test\n",
        "",
        None,
    )
    .expect("Cargo selection");
    assert_eq!(zero_match.filter_interpretation, "exact");
    assert!(zero_match.selected_ids.is_empty());
    assert_eq!(zero_match.selected_count, 0);
    assert_eq!(effective_gate_exit_code(0, Some(&zero_match)), 1);
    let zero_evidence = gate_failure_evidence(
        "cargo test --test integration missing_test --lib -- --ignored --exact",
        1,
        "",
        "",
        Some(&zero_match),
    );
    assert_eq!(
        zero_evidence.classification,
        AgentTaskGateFailureClassification::ZeroTestsSelected
    );
    assert!(zero_evidence.summary.contains("selected no tests"));
    let zero_recovery = zero_match.recovery.expect("discovery recovery metadata");
    assert_eq!(zero_recovery.action, "discover_and_choose");
    assert_eq!(
        zero_recovery.argv,
        vec![
            "cargo",
            "test",
            "--test",
            "integration",
            "--lib",
            "--",
            "--ignored",
            "--list",
        ]
    );
    assert_eq!(
        zero_recovery.candidate_ids,
        vec!["selected_test", "selected_test_unrelated"]
    );

    let redacted = cargo_selection_recovery(
        &[
            "cargo".to_string(),
            "test".to_string(),
            "unsafe_filter".to_string(),
        ],
        0,
        &["token=secret".to_string()],
        1,
        false,
        false,
    )
    .expect("redacted exact recovery");
    assert!(redacted.command.contains("[REDACTED]"));
    assert!(!redacted.command.contains("secret"));

    let quoted = cargo_selection_recovery(
        &[
            "cargo".to_string(),
            "test".to_string(),
            "unsafe_filter".to_string(),
        ],
        0,
        &["module::id; touch /tmp/pwn".to_string()],
        1,
        false,
        false,
    )
    .expect("shell-quoted exact recovery");
    assert!(quoted.command.contains("'module::id; touch /tmp/pwn'"));

    let shell_control = cargo_selection(
        "cargo test selected_test && printf unexpected",
        &[
            "sh".to_string(),
            "-lc".to_string(),
            "cargo test selected_test && printf unexpected".to_string(),
        ],
        "test selected_test ... ok\n",
        "",
        None,
    )
    .expect("shell-controlled Cargo selection");
    assert_eq!(
        shell_control
            .recovery
            .expect("discovery recovery for shell control")
            .action,
        "discover_and_choose"
    );

    let package_only = cargo_selection(
        "cargo test --locked -p empty-crate",
        &[
            "sh".to_string(),
            "-lc".to_string(),
            "cargo test --locked -p empty-crate".to_string(),
        ],
        "",
        "",
        None,
    )
    .expect("Cargo selection");
    assert_eq!(package_only.mode, "broad");
    assert_eq!(effective_gate_exit_code(0, Some(&package_only)), 0);

    let quiet_exact = cargo_selection(
            "cargo --quiet test selected_test -- --exact",
            &[
                "sh".to_string(),
                "-lc".to_string(),
                "cargo --quiet test selected_test -- --exact".to_string(),
            ],
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s\n",
            "",
            Some(&AgentTaskGateTestResult {
                runner: "cargo".to_string(),
                total: 1,
                passed: 1,
                failed: 0,
                filtered: 1,
                runner_exit_code: 0,
            }),
        )
        .expect("quiet exact Cargo selection");
    assert_eq!(quiet_exact.selected_ids, vec!["selected_test"]);
    assert_eq!(quiet_exact.selected_count, 1);
    assert_eq!(effective_gate_exit_code(0, Some(&quiet_exact)), 0);

    let quiet_zero_match = cargo_selection(
            "cargo --quiet test missing_test -- --exact",
            &[
                "sh".to_string(),
                "-lc".to_string(),
                "cargo --quiet test missing_test -- --exact".to_string(),
            ],
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.00s\n",
            "",
            Some(&AgentTaskGateTestResult {
                runner: "cargo".to_string(),
                total: 0,
                passed: 0,
                failed: 0,
                filtered: 2,
                runner_exit_code: 0,
            }),
        )
        .expect("quiet zero-match Cargo selection");
    assert!(quiet_zero_match.selected_ids.is_empty());
    assert_eq!(quiet_zero_match.selected_count, 0);
    assert_eq!(effective_gate_exit_code(0, Some(&quiet_zero_match)), 1);
}

#[cfg(unix)]
#[test]
fn cargo_gate_rejects_zero_match_and_accepts_one_match_through_supported_declarations() {
    let _guard = env_mutex();
    let temp = tempfile::tempdir().expect("temporary Cargo fixture");
    std::fs::create_dir(temp.path().join("src")).expect("fixture source directory");
    std::fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname = \"gate-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("fixture manifest");
    std::fs::write(
            temp.path().join("src/lib.rs"),
            "#[cfg(test)]\nmod tests { #[test] fn selected_test() {} #[test] fn other_test() { panic!(\"intentional substring failure\"); } }\n",
        )
        .expect("fixture test");
    let bin = temp.path().join("bin");
    std::fs::create_dir(&bin).expect("wrapper directory");
    let timeout = bin.join("timeout");
    homeboy_test_support::write_executable(&timeout, "#!/bin/sh\nwhile [ \"$1\" = -s ] || [ \"$1\" = --signal ]; do shift; shift; done\nshift\nshift\nHOME=\"$HOMEBOY_ORIGINAL_HOME\"\nPATH=\"$HOMEBOY_ORIGINAL_PATH\"\nexport HOME PATH\nexec cargo \"$@\"\n", 0o755)
        .expect("timeout wrapper");

    let target = temp.path().join("target");
    let command = |timeout_options: &str, cargo_invocation: &str| {
        format!(
                "RUSTFLAGS=\"-D warnings\" HOMEBOY_ORIGINAL_HOME='{}' HOMEBOY_ORIGINAL_PATH='{}' CARGO_TARGET_DIR='{}' PATH='{}' timeout {timeout_options} 30 cargo {cargo_invocation}",
                std::env::var("HOME").expect("host HOME"),
                std::env::var("PATH").expect("host PATH"),
                target.display(),
                bin.display(),
            )
    };

    let zero = run_gate_command(
        temp.path(),
        1,
        &command("-s TERM", "--quiet test tests::missing_test -- --exact"),
    )
    .expect("zero-match Cargo gate report");
    assert_eq!(zero.status, AgentTaskGateStatus::Failed);
    assert_eq!(
        zero.failure_evidence
            .as_ref()
            .expect("zero-match failure evidence")
            .classification,
        AgentTaskGateFailureClassification::ZeroTestsSelected
    );
    let zero_counts = zero.test_result.as_ref().expect("zero-match test counts");
    assert_eq!(zero_counts.total, 0);
    assert_eq!(zero_counts.passed, 0);
    assert_eq!(zero_counts.failed, 0);
    assert!(
        zero_counts.filtered > 0,
        "zero match retained filter evidence"
    );

    let selected = run_gate_command(
        temp.path(),
        2,
        &command(
            "--signal TERM",
            "--quiet test tests::selected_test -- --exact",
        ),
    )
    .expect("one-match Cargo gate report");
    assert_eq!(
        selected.status,
        AgentTaskGateStatus::Succeeded,
        "{:#?}",
        selected.failure_evidence
    );
    let selected_counts = selected
        .test_result
        .as_ref()
        .expect("one-match test counts");
    assert_eq!(selected_counts.total, 1);
    assert_eq!(selected_counts.passed, 1);
    assert_eq!(selected_counts.failed, 0);

    // A substring selection that ran passing tests is a gate pass: cargo's
    // real exit code stands, while the broad selection stays visible in
    // the recorded evidence.
    let substring = run_gate_command(temp.path(), 3, &command("--signal TERM", "test selected"))
        .expect("passing substring Cargo gate report");
    assert_eq!(
        substring.status,
        AgentTaskGateStatus::Succeeded,
        "{:#?}",
        substring.failure_evidence
    );
    let substring_selection = substring
        .cargo_selection
        .expect("substring selection evidence");
    assert_eq!(
        substring_selection.filter_interpretation,
        "substring_ambiguous"
    );
    assert_eq!(substring_selection.selected_count, 1);
    assert_eq!(
        substring_selection.selected_ids,
        vec!["tests::selected_test"]
    );

    // A substring selection with a failing test fails on the candidate,
    // not on the gate declaration, and carries cargo's real exit code.
    let failing = run_gate_command(temp.path(), 4, &command("--signal TERM", "test other"))
        .expect("failing substring Cargo gate report");
    assert_eq!(failing.status, AgentTaskGateStatus::Failed);
    let failing_evidence = failing
        .failure_evidence
        .expect("failing substring failure evidence");
    assert_eq!(
        failing_evidence.classification,
        AgentTaskGateFailureClassification::CandidateCode
    );
    assert_eq!(failing_evidence.exit_code, 101);
    assert!(failing_evidence
        .summary
        .contains("deterministic gate failed with exit code 101"));
}

// Allocation fixtures must not depend on the runner's spare bytes/inodes.
pub(super) fn configure_fixture_cargo_capacity() {
    let mut config = homeboy_core::defaults::HomeboyConfig::default();
    config.retention.shared_store_reserve_bytes = 0;
    config.retention.shared_store_reserve_inodes = 0;
    homeboy_core::defaults::save_config(&config).expect("fixture capacity policy");
}

#[test]
fn declared_shared_cargo_target_is_reported_without_parsing_gate_shell_text() {
    homeboy_core::test_support::with_isolated_home(|_| {
        configure_fixture_cargo_capacity();
        let temp = tempfile::tempdir().expect("gate fixture");
        let mut policy = AgentTaskGateEnvironmentPolicy::default();
        policy.shared_cargo_target = Some(true);
        // The test runner's required Cargo target is an ambient override. An
        // explicit empty declaration clears it so this exercises the contract.
        policy
            .variables
            .insert("CARGO_TARGET_DIR".to_string(), String::new());

        let report = run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
            temp.path(),
            1,
            "test -n \"$CARGO_TARGET_DIR\"",
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            None,
            &policy,
            &[],
        )
        .expect("declared managed gate");

        assert_eq!(report.status, AgentTaskGateStatus::Succeeded);
        let target = report.environment.cargo_target.expect("target evidence");
        assert_eq!(target.resolution, "isolated");
        assert!(target.path.contains("cargo-target"));
        assert!(target.owner.starts_with("agent-task-gate"));
    });
}

#[test]
fn gate_inherits_shared_cargo_target_from_component_metadata() {
    homeboy_core::test_support::with_isolated_home(|_| {
        configure_fixture_cargo_capacity();
        let temp = tempfile::tempdir().expect("gate fixture");
        std::fs::write(
            temp.path().join("homeboy.json"),
            r#"{"id":"cargo-fixture","managed_execution":{"shared_cargo_target":true}}"#,
        )
        .expect("component manifest");
        let mut policy = AgentTaskGateEnvironmentPolicy::default();
        policy
            .variables
            .insert("CARGO_TARGET_DIR".to_string(), String::new());

        let report = run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
            temp.path(),
            1,
            "test -n \"$CARGO_TARGET_DIR\"",
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            None,
            &policy,
            &[],
        )
        .expect("metadata-managed gate");

        assert_eq!(report.status, AgentTaskGateStatus::Succeeded);
        assert_eq!(
            report
                .environment
                .cargo_target
                .expect("target evidence")
                .resolution,
            "isolated"
        );
    });
}

#[test]
fn cook_cargo_gates_skip_fmt_and_reuse_check_without_seeding() {
    homeboy_core::test_support::with_isolated_home(|_| {
        verdict::with_data_root(None, || {
            // Cargo fetched itoa while building this test. Keep that cache
            // reachable when the test helper and gate isolate HOME.
            let _cargo_home = std::env::var_os("CARGO_HOME").is_none().then(|| {
                let home = option_env!("HOME").or(option_env!("USERPROFILE")).unwrap();
                homeboy_core::test_support::EnvVarGuard::set(
                    "CARGO_HOME",
                    Path::new(home).join(".cargo"),
                )
            });
            // The fmt gate runs the host rustup proxy directly; keep its
            // toolchain selection reachable after HOME is isolated.
            let _rustup_home = std::env::var_os("RUSTUP_HOME").is_none().then(|| {
                let home = option_env!("HOME").or(option_env!("USERPROFILE")).unwrap();
                homeboy_core::test_support::EnvVarGuard::set(
                    "RUSTUP_HOME",
                    Path::new(home).join(".rustup"),
                )
            });
            // The fixture workspace has no rust-toolchain.toml, so the rustup
            // proxy needs this repository's pinned channel when no default is
            // configured on the host.
            let _rustup_toolchain = std::env::var_os("RUSTUP_TOOLCHAIN").is_none().then(|| {
                let pin = fs::read_to_string(
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rust-toolchain.toml"),
                )
                .unwrap();
                let channel = pin
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("channel"))
                    .and_then(|rest| rest.split('"').nth(1))
                    .unwrap()
                    .to_string();
                homeboy_core::test_support::EnvVarGuard::set("RUSTUP_TOOLCHAIN", channel)
            });
            configure_fixture_cargo_capacity();
            let temp = tempfile::tempdir().unwrap();
            let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let mut reports = Vec::new();
            let observations =
                homeboy_core::observation::ObservationStore::open_initialized().unwrap();
            let run = observations
                .start_run(
                    homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build(),
                )
                .unwrap();
            let _scope = homeboy_core::observation::phase_context::for_run(&observations, &run.id);
            let mut policy = AgentTaskGateEnvironmentPolicy::default();
            policy.shared_cargo_target = Some(true);
            for index in 1..=5 {
                // Repeat on the same worktree, then replace the checkout for
                // each candidate change as the Lab gate transport does.
                let cwd = temp
                    .path()
                    .join(format!("gate-{}", if index == 2 { 1 } else { index }));
                if index > 2 {
                    fs::remove_dir_all(
                        temp.path()
                            .join(format!("gate-{}", if index == 3 { 1 } else { index - 1 })),
                    )
                    .unwrap();
                }
                if index != 2 {
                    write_cargo_gate_workspace(&cwd);
                    commit_cargo_gate_workspace(&cwd);
                }
                let source = cwd.join("leaf/src/lib.rs");
                match index {
                    3 => fs::write(&source, "pub fn leaf() -> u32 { 2 }\n").unwrap(),
                    5 => {
                        fs::write(&source, "compile_error!(\"candidate must compile\");\n").unwrap()
                    }
                    _ => {}
                }
                // Changes and reverts must invalidate even when checked out with
                // source mtimes older than the previous compile.
                fs::File::open(source)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
                if index == 1 {
                    let fmt = run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
                        &cwd,
                        10,
                        "set -e\ncargo fmt --all -- --check",
                        AgentTaskGateVisibility::Visible,
                        AgentTaskGateRevealPolicy::FullEvidence,
                        None,
                        &policy,
                        &[],
                    )
                    .unwrap();
                    assert_eq!(fmt.exit_code, 0, "{}", fmt.stderr);
                    assert!(fmt.environment.cargo_target.is_none());
                    assert!(observations
                        .phase_spans(&run.id)
                        .unwrap()
                        .span("cargo_target.seed")
                        .is_none());
                }
                let report = run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
                    &cwd,
                    index,
                    "cargo check --workspace --all-targets --locked --verbose",
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    None,
                    &policy,
                    &[],
                )
                .unwrap();
                assert_eq!(
                    report.exit_code,
                    if index == 5 { 101 } else { 0 },
                    "{}",
                    report.stderr
                );
                eprintln!(
                    "candidate gate {index}: {:?}, {:?}",
                    report.environment.resources, report.environment.cargo_target
                );
                reports.push(report);
            }
            assert!(reports[0].stderr.contains("Checking consumer"));
            let warm = &reports[1].stderr;
            for package in ["leaf", "consumer", "unrelated", "itoa"] {
                assert!(warm.contains(&format!("Fresh {package} ")), "{warm}");
            }
            assert!(!warm.contains("Running `"), "{warm}");
            for report in &reports[2..4] {
                let log = &report.stderr;
                for package in ["leaf", "consumer"] {
                    assert!(log.contains(&format!("Checking {package} ")), "{log}");
                }
                for package in ["unrelated", "itoa"] {
                    assert!(log.contains(&format!("Fresh {package} ")), "{log}");
                }
            }
            let first = reports[0].environment.cargo_target.as_ref().unwrap();
            let second = reports[1].environment.cargo_target.as_ref().unwrap();
            assert_eq!(first.path, second.path);
            assert!(second.growth_bytes.unwrap() < 4096);
            let third = reports[2].environment.cargo_target.as_ref().unwrap();
            assert_eq!(second.path, third.path);
            assert_eq!(first.state.as_deref(), Some("empty"));
            assert_eq!(second.state.as_deref(), Some("reused"));
            assert!(reports.iter().all(|report| report
                .environment
                .cargo_target
                .as_ref()
                .unwrap()
                .seed_bytes
                == Some(0)));
            let spans = observations.phase_spans(&run.id).unwrap();
            let span = spans.span("cargo_target.seed").unwrap();
            assert!(span.duration_ms.is_some());
            assert_eq!(span.usage.as_ref().unwrap().io_write_bytes, Some(0));
            assert!(reports[4].stderr.contains("candidate must compile"));
        })
    });
}

fn commit_cargo_gate_workspace(cwd: &Path) {
    // Fresh Git roots retain the same repository cache identity.
    for args in [
        vec!["init", "-q"],
        vec![
            "remote",
            "add",
            "origin",
            "https://example.invalid/candidate",
        ],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        let output = homeboy_test_support::git::GitFixture::new(cwd).execute(&args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn write_cargo_gate_workspace(cwd: &Path) {
    fs::create_dir_all(cwd).unwrap();
    fs::write(cwd.join(".gitignore"), "target/\n").unwrap();
    fs::write(
        cwd.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"leaf\", \"consumer\", \"unrelated\"]\n",
    )
    .unwrap();
    for (name, dependencies, source) in [
        ("leaf", "", "pub fn leaf() -> u32 {\n    1\n}\n"),
        (
            "consumer",
            "leaf = { path = \"../leaf\" }\n",
            "pub use leaf::leaf;\n",
        ),
        (
            "unrelated",
            "itoa = \"=1.0.18\"\n",
            "pub use itoa::Buffer;\n",
        ),
    ] {
        let package = cwd.join(name);
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n{dependencies}"),
        )
        .unwrap();
        fs::write(package.join("src/lib.rs"), source).unwrap();
    }
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        lock.status.success(),
        "{}",
        String::from_utf8_lossy(&lock.stderr)
    );
}

#[test]
fn concurrent_cargo_build_gates_with_one_declared_target_get_isolated_stores() {
    homeboy_core::test_support::with_isolated_home(|_| {
        configure_fixture_cargo_capacity();
        let temp = tempfile::tempdir().expect("gate fixture root");
        let first_worktree = temp.path().join("first");
        let second_worktree = temp.path().join("second");
        for worktree in [&first_worktree, &second_worktree] {
            std::fs::create_dir_all(worktree.join("src")).expect("fixture source directory");
            std::fs::write(
                    worktree.join("Cargo.toml"),
                    "[package]\nname = \"parallel-gate-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                )
                .expect("fixture manifest");
            std::fs::write(worktree.join("src/lib.rs"), "pub fn fixture() {}\n")
                .expect("fixture source");
        }
        let barrier = std::sync::Barrier::new(2);
        let reports = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                barrier.wait();
                run_shared_target_fixture_gate(&first_worktree, 1, temp.path())
            });
            let second = scope.spawn(|| {
                barrier.wait();
                run_shared_target_fixture_gate(&second_worktree, 2, temp.path())
            });
            [
                first.join().expect("first gate thread"),
                second.join().expect("second gate thread"),
            ]
        });

        let first = reports[0]
            .as_ref()
            .expect("first managed gate")
            .environment
            .cargo_target
            .as_ref()
            .expect("first target evidence");
        let second = reports[1]
            .as_ref()
            .expect("second managed gate")
            .environment
            .cargo_target
            .as_ref()
            .expect("second target evidence");
        assert_ne!(first.path, second.path);
        assert_ne!(first.identity, second.identity);
        assert!(std::path::Path::new(&first.path).is_dir());
        assert!(std::path::Path::new(&first.path).join("debug").is_dir());
        assert!(std::path::Path::new(&second.path).join("debug").is_dir());
    });
}

pub(super) fn run_shared_target_fixture_gate(
    cwd: &Path,
    index: usize,
    declared_target: &Path,
) -> Result<AgentTaskGateReport> {
    let mut policy = AgentTaskGateEnvironmentPolicy::default();
    policy.shared_cargo_target = Some(true);
    policy.variables.insert(
        "CARGO_TARGET_DIR".to_string(),
        declared_target
            .join("declared-shared-target")
            .display()
            .to_string(),
    );
    run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
        cwd,
        index,
        "cargo build --quiet",
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
        None,
        &policy,
        &[],
    )
}

/// Restores process-global environment variables when dropped.
///
/// Save/restore has to be panic-safe. A failing assertion between the
/// mutation and a manual restore would leave the variable altered for every
/// test that runs afterwards, turning one red test into a cascade.
pub(super) struct EnvVarGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvVarGuard {
    pub(super) fn set(names_and_values: &[(&'static str, &std::path::Path)]) -> Self {
        let saved = names_and_values
            .iter()
            .map(|(name, value)| {
                let prior = std::env::var_os(name);
                std::env::set_var(name, value);
                (*name, prior)
            })
            .collect();
        Self { saved }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (name, prior) in self.saved.drain(..) {
            match prior {
                Some(value) => std::env::set_var(name, value),
                // Only remove what was genuinely absent before.
                None => std::env::remove_var(name),
            }
        }
    }
}

#[cfg(unix)]
pub(super) fn declared_adapter_fixture(
    exit_code: i32,
) -> (
    tempfile::TempDir,
    homeboy_engine_primitives::test_execution::TestExecutionPlan,
    AgentTaskGateEnvironmentPolicy,
) {
    let workspace = tempfile::tempdir().expect("workspace");
    let bin = workspace.path().join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let homeboy = bin.join("homeboy");
    homeboy_test_support::write_executable(&homeboy, format!(
                "#!/bin/sh\ntest \"$1\" = review && test \"$2\" = test && test \"$3\" = '$HOME' || exit 97\nif [ \"$HOMEBOY_FAKE_GATE_BLOCK\" = 1 ]; then while :; do sleep 1; done; fi\n[ -z \"$HOMEBOY_FAKE_GATE_SLEEP\" ] || sleep \"$HOMEBOY_FAKE_GATE_SLEEP\"\nprintf '%s|%s|%s|%s' \"$1\" \"$2\" \"$3\" \"$HOMEBOY_TEST_TIMEOUT_SECONDS\"\nexit {exit_code}\n"
            ), 0o755)
        .expect("adapter");

    let plan =
        homeboy_engine_primitives::test_execution::TestExecutionPlan::declared_homeboy_review_test(
            vec![
                "homeboy".to_string(),
                "review".to_string(),
                "test".to_string(),
                "$HOME".to_string(),
            ],
            42,
        )
        .expect("declared plan");
    let mut environment = AgentTaskGateEnvironmentPolicy::default();
    environment
        .variables
        .insert("PATH".to_string(), format!("{}:/bin", bin.display()));
    (workspace, plan, environment)
}

#[cfg(unix)]
pub(super) fn declared_supervision(
    cancelled: bool,
    no_progress_timeout: Duration,
) -> GateSupervision {
    GateSupervision {
        timeout: Duration::from_millis(10),
        no_progress_timeout,
        heartbeat_interval: Duration::from_millis(5),
        on_spawn: Arc::new(|_, _| Ok(())),
        on_heartbeat: Arc::new(|_| Ok(())),
        placement_override: Arc::new(|| None),
        is_cancelled: Arc::new(move || cancelled),
    }
}

#[cfg(unix)]
#[test]
fn component_review_test_gate_uses_cook_budget_and_preserves_environment_override() {
    use homeboy_engine_primitives::test_execution::{REVIEW_TEST_DEADLINE_ENV, SUITE_TIMEOUT_ENV};

    let workspace = tempfile::tempdir().expect("workspace");
    homeboy_test_support::write_executable(
        workspace.path().join("homeboy"),
        format!("#!/bin/sh\ntest \"$*\" = '--placement local review test fixture --path .' || exit 97\nprintf '%s %s' \"${SUITE_TIMEOUT_ENV}\" \"${REVIEW_TEST_DEADLINE_ENV}\"\n"),
        0o755,
    )
    .expect("review test fixture");
    let runtime = tempfile::tempdir().expect("runtime");
    let command = "homeboy --placement local review test fixture --path .";
    let budget = Duration::from_secs(5400);
    let supervision = GateSupervision {
        timeout: budget,
        ..declared_supervision(false, Duration::ZERO)
    };
    let mut environment = AgentTaskGateEnvironmentPolicy {
        mode: AgentTaskGateEnvironmentMode::Replace,
        ..Default::default()
    };
    environment.variables.insert(
        "PATH".to_string(),
        format!("{}:/bin", workspace.path().display()),
    );

    for override_seconds in [None, Some(42)] {
        if let Some(seconds) = override_seconds {
            environment
                .variables
                .insert(SUITE_TIMEOUT_ENV.into(), seconds.to_string());
        }
        let baseline = run_gate_command_with_timeout(
            workspace.path(),
            1,
            command,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            runtime.path(),
            budget,
            &environment,
            &[],
        )
        .expect("base execution");
        let candidate = run_gate_command_with_supervision(
            workspace.path(),
            1,
            command,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            Some(runtime.path()),
            Some(&supervision),
            &environment,
            &[],
        )
        .expect("candidate execution");
        assert_eq!(baseline.exit_code, 0);
        assert_eq!(candidate.exit_code, 0);
        assert_eq!(candidate.stdout, baseline.stdout);
        let (suite, review) = baseline.stdout.split_once(' ').expect("exported budgets");
        let suite = suite.parse::<u64>().unwrap();
        let review = review.parse::<u64>().unwrap();
        assert!(review > 1800 && review < budget.as_secs());
        if let Some(seconds) = override_seconds {
            assert_eq!(suite, seconds);
        } else {
            assert!(suite > 1500 && suite < review);
        }
    }
}

#[cfg(unix)]
#[test]
fn declared_candidate_and_baseline_replay_identical_argv_deadline_and_outcomes() {
    for (exit_code, outcome) in [
        (
            0,
            homeboy_engine_primitives::test_execution::TestExecutionOutcome::Passed,
        ),
        (
            7,
            homeboy_engine_primitives::test_execution::TestExecutionOutcome::Failed,
        ),
    ] {
        let (workspace, plan, environment) = declared_adapter_fixture(exit_code);
        let runtime = tempfile::tempdir().expect("runtime");
        let supervision = declared_supervision(false, Duration::from_secs(1));
        let candidate = run_declared_test_with_supervision(
            workspace.path(),
            1,
            &plan,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            Some(runtime.path()),
            Some(&supervision),
            &environment,
            &[],
        )
        .expect("candidate execution");
        let baseline = run_declared_test_with_timeout(
            workspace.path(),
            1,
            &plan,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            runtime.path(),
            &environment,
            &[],
        )
        .expect("baseline execution");

        assert_eq!(candidate.command, plan.declared_command().unwrap());
        assert_eq!(candidate.command, baseline.command);
        assert_eq!(candidate.stdout, "review|test|$HOME|42");
        assert_eq!(candidate.stdout, baseline.stdout);
        assert_eq!(candidate.test_execution_outcome, Some(outcome));
        assert!(candidate.test_result.is_none());
        assert_eq!(
            candidate.test_execution_outcome,
            baseline.test_execution_outcome
        );
    }
}

#[cfg(unix)]
#[test]
fn declared_supervised_stops_retain_their_typed_outcome() {
    use homeboy_engine_primitives::test_execution::TestExecutionOutcome;
    for (variable, value, cancelled, no_progress, termination, outcome) in [
        (
            "HOMEBOY_FAKE_GATE_BLOCK",
            "1",
            true,
            Duration::from_secs(1),
            AgentTaskGateTermination::Cancelled,
            TestExecutionOutcome::Cancelled,
        ),
        (
            "HOMEBOY_FAKE_GATE_SLEEP",
            "2",
            false,
            Duration::from_millis(20),
            AgentTaskGateTermination::NoProgress,
            TestExecutionOutcome::TimedOut,
        ),
    ] {
        let (workspace, plan, mut environment) = declared_adapter_fixture(0);
        environment
            .variables
            .insert(variable.to_string(), value.to_string());
        let supervision = declared_supervision(cancelled, no_progress);
        let report = run_declared_test_with_supervision(
            workspace.path(),
            1,
            &plan,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            None,
            Some(&supervision),
            &environment,
            &[],
        )
        .expect("stopped declared execution");

        assert_eq!(report.termination, termination, "{variable}");
        assert_eq!(report.test_execution_outcome, Some(outcome), "{variable}");
    }
}

#[test]
fn parsed_test_counts_outrank_skip_text_heuristics() {
    use homeboy_engine_primitives::test_execution::TestExecutionOutcome;
    let temp = tempfile::tempdir().unwrap();
    for command in [
        "echo 'Skipped: flaky_fixture'; echo 'test result: ok. 500 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s'",
        "echo 'skipping network tests'; echo '[test-results] Total: 500, Passed: 500, Failed: 0, Skipped: 0' >&2",
    ] {
        let report = run_gate_command(temp.path(), 1, command).unwrap();
        assert_eq!(
            report.test_evidence().outcome,
            Some(TestExecutionOutcome::Passed),
            "{command}"
        );
    }
    let report = run_gate_command(temp.path(), 1, "echo 'skipping network tests'").unwrap();
    assert_eq!(
        report.test_evidence().outcome,
        Some(TestExecutionOutcome::Skipped)
    );
}

/// A nested Homeboy gate whose `--changed-since` ref does not resolve in the
/// gate checkout is the gate environment, not candidate code (#19797); the
/// same envelope without the typed detail stays candidate feedback.
#[test]
fn unresolvable_comparison_ref_is_an_environment_failure() {
    let message = "Cannot resolve merge base for origin/main: ref is not reachable and repository is not shallow (is the ref valid?)";
    let stdout = serde_json::json!({
        "success": false,
        "diagnostics": {
            "code": "git.command_failed",
            "message": message,
            "details": {homeboy_core::git::CHANGED_SINCE_REF_UNRESOLVED: {"ref": "origin/main"}},
        },
    })
    .to_string();
    let command =
        "homeboy --placement local review lint homeboy --path . --changed-since origin/main";
    let evidence = gate_failure_evidence(command, 20, &stdout, "", None);
    assert_eq!(
        evidence.classification,
        AgentTaskGateFailureClassification::Environment
    );
    assert!(evidence.summary.contains(message), "{}", evidence.summary);

    let untyped = stdout.replace(homeboy_core::git::CHANGED_SINCE_REF_UNRESOLVED, "other");
    assert_eq!(
        gate_failure_evidence(command, 20, &untyped, "", None).classification,
        AgentTaskGateFailureClassification::CandidateCode
    );
}

/// A failed `homeboy review lint` gate keeps its structured findings (file,
/// line, rule, message) as its failure entries, for the operator projections
/// and the gate-fix prompt alike, even when the capture cut the envelope's
/// head (Extra-Chill/homeboy#20313).
#[test]
fn review_lint_gate_evidence_retains_structured_findings() {
    let command = "homeboy review lint data-machine --changed-since origin/main";
    let stdout = review_lint_failure_stdout();
    let evidence = gate_failure_evidence(command, 1, &stdout, "", None);
    assert_eq!(
        evidence.classification,
        AgentTaskGateFailureClassification::CandidateCode
    );
    let ids = evidence
        .failed_tests
        .iter()
        .map(|finding| finding.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![
            "assets/js/editor.js:12 [eslint] jsdoc/require-param",
            "inc/Abilities/Flow.php:88 [phpcs] WordPress.Security.EscapeOutput.OutputNotEscaped",
            "inc/Core/Steps.php:141 [phpstan] function.alreadyNarrowedType",
        ]
    );
    assert_eq!(evidence.failed_tests[2].file, "inc/Core/Steps.php:141");
    assert!(evidence.failed_tests[2]
        .message
        .contains("is_array() with array will always evaluate to true"));
    assert!(evidence.agent_feedback.contains("These findings failed"));
    assert!(evidence
        .agent_feedback
        .contains("Missing JSDoc @param \"props\" declaration."));
    assert!(!evidence.summary.contains("passing component finding"));

    // The capture keeps only the stdout tail; findings still whole survive.
    let start = stdout.rfind("\"findings\": [\n      {").unwrap() + 14;
    let capped = gate_failure_evidence(command, 1, &stdout[start..], "", None);
    assert_eq!(capped.failed_tests.len(), 3, "{:?}", capped.failed_tests);
    assert!(!capped
        .failed_tests
        .iter()
        .any(|finding| finding.message.contains("passing component")));

    // A plain failing command names no findings.
    assert!(gate_failure_evidence("./verify", 1, "boom {", "", None)
        .failed_tests
        .is_empty());
}
