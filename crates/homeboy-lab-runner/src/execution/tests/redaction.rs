use super::*;
use crate::{RunnerResourceGuardViolation, RunnerResourceMetrics};
use serde_json::json;

#[test]
fn runner_exec_redacts_secret_assignments_and_bare_values_in_streams() {
    let env = HashMap::from([
        (
            "HOMEBOY_PREVIEW_TUNNEL_TOKEN".to_string(),
            "preview-token-secret".to_string(),
        ),
        (
            "OPENAI_API_KEY".to_string(),
            "sk-test-secret-value".to_string(),
        ),
    ]);

    let (stdout, stderr) = redact_runner_exec_streams(
        "HOMEBOY_PREVIEW_TUNNEL_TOKEN=preview-token-secret\nSAFE=value\nsk-test-secret-value\n"
            .to_string(),
        "token=preview-token-secret\nfailed with sk-test-secret-value".to_string(),
        &env,
        &[],
    );

    assert_eq!(
        stdout,
        "HOMEBOY_PREVIEW_TUNNEL_TOKEN=[REDACTED]\nSAFE=value\n[REDACTED]\n"
    );
    assert_eq!(stderr, "token=[REDACTED]\nfailed with [REDACTED]");
}

#[test]
fn runner_exec_redacts_daemon_job_events() {
    let env = HashMap::from([(
        "HOMEBOY_PREVIEW_TUNNEL_TOKEN".to_string(),
        "preview-token-secret".to_string(),
    )]);
    let events = vec![homeboy_core::api_jobs::JobEvent {
        sequence: 1,
        job_id: uuid::Uuid::new_v4(),
        kind: homeboy_core::api_jobs::JobEventKind::Result,
        timestamp_ms: 1,
        message: Some("HOMEBOY_PREVIEW_TUNNEL_TOKEN=preview-token-secret".to_string()),
        data: Some(json!({
            "stdout": "preview-token-secret",
            "stderr": "token=preview-token-secret",
        })),
    }];

    let redacted = redact_runner_job_events(&events, &env, &[]);

    assert_eq!(
        redacted[0].message.as_deref(),
        Some("HOMEBOY_PREVIEW_TUNNEL_TOKEN=[REDACTED]")
    );
    assert_eq!(redacted[0].data.as_ref().unwrap()["stdout"], "[REDACTED]");
    assert_eq!(
        redacted[0].data.as_ref().unwrap()["stderr"],
        "token=[REDACTED]"
    );
}

#[test]
fn runner_exec_failure_error_promotes_homeboy_stdout_error() {
    let output = failed_runner_exec_output(
        r#"{"success":false,"error":{"code":"validation.invalid_argument","message":"Invalid argument 'source': Path does not exist: /Users/user/Developer/homeboy-extensions/wordpress","details":{"field":"source"}}}"#,
        "",
    );

    let err = runner_exec_failure_error(&output).expect("runner failure error");

    assert_eq!(err.code, ErrorCode::RemoteCommandFailed);
    assert!(err.message.contains("Path does not exist"));
    assert_eq!(
        err.details["runner_error"]["code"].as_str(),
        Some("validation.invalid_argument")
    );
    assert_eq!(err.details["runner_id"].as_str(), Some("lab"));
    assert_eq!(err.details["job_id"].as_str(), Some("job-123"));
    assert_eq!(
        err.details["remote_cwd"].as_str(),
        Some("/srv/homeboy/project")
    );
    assert_eq!(err.details["exit_code"].as_i64(), Some(2));
    assert_eq!(err.details["failure_context"]["contract_field"], "source");
    assert_eq!(
        err.details["execution"]["stdout"].as_str(),
        Some(output.stdout.as_str())
    );
}

#[test]
fn runner_exec_failure_error_surfaces_canonical_failure_context() {
    let mut output = failed_runner_exec_output(
        r#"{"success":false,"error":{"code":"validation.invalid_argument","message":"Missing required field: cwd","details":{"field":"cwd"}}}"#,
        "",
    );
    output.mirror_run_id = Some("runner-exec-lab-job-123".to_string());

    let err = runner_exec_failure_error(&output).expect("runner failure error");

    assert_eq!(
        err.details["failure_context"]["schema"].as_str(),
        Some("homeboy/runner-exec-failure-context/v1")
    );
    assert_eq!(
        err.details["failure_context"]["job_id"].as_str(),
        Some("job-123")
    );
    assert_eq!(
        err.details["failure_context"]["persisted_run_id"].as_str(),
        Some("runner-exec-lab-job-123")
    );
    assert_eq!(
        err.details["failure_context"]["contract_field"].as_str(),
        Some("cwd")
    );
    assert_eq!(
        err.details["failure_context"]["reason"].as_str(),
        Some("Missing required field: cwd")
    );
    let hints = err
        .hints
        .iter()
        .map(|hint| hint.message.as_str())
        .collect::<Vec<_>>();
    assert!(hints
        .iter()
        .any(|hint| hint.contains("runner job: `job-123`")));
    assert!(hints
        .iter()
        .any(|hint| hint.contains("persisted run: `runner-exec-lab-job-123`")));
    assert!(hints
        .iter()
        .any(|hint| hint.contains("contract field: `cwd`")));
}

#[test]
fn runner_exec_failure_hint_renders_copyable_redacted_shell_command() {
    let mut output = failed_runner_exec_output("", "runner failed");
    output.argv = vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "run".to_string(),
        "#8949".to_string(),
        "path with spaces".to_string(),
        "O'Brien".to_string(),
        "$HOME/work".to_string(),
        "--provider-auth-token".to_string(),
        "secret-value".to_string(),
    ];

    let err = runner_exec_failure_error(&output).expect("runner failure error");
    let hints = err
        .hints
        .iter()
        .map(|hint| hint.message.as_str())
        .collect::<Vec<_>>();
    let command_hint = hints
        .iter()
        .find(|hint| hint.contains("Canonical failed command:"))
        .expect("canonical command hint");

    assert!(command_hint.contains("'#8949' 'path with spaces' 'O'\\''Brien' '$HOME/work'"));
    assert!(command_hint.contains("--provider-auth-token '[REDACTED]'"));
    assert!(!command_hint.contains("secret-value"));
}

#[test]
fn runner_exec_failure_error_surfaces_resource_guard_message() {
    let mut output = failed_runner_exec_output("", "");
    output.metrics = Some(RunnerResourceMetrics {
        duration_ms: 93_000,
        cpu_user_ms: None,
        cpu_system_ms: None,
        peak_rss_bytes: Some(25_320_000_000),
        sample_count: 93,
        child_process_count_peak: Some(69),
        resource_guard: None,
        guard_violation: Some(RunnerResourceGuardViolation {
            reason: "rss_limit_exceeded".to_string(),
            message: "runner job resource guard stopped process tree".to_string(),
            rss_bytes: 25_320_000_000,
            rss_limit_bytes: 16 * 1024 * 1024 * 1024,
            process_count: 70,
            process_count_limit: 128,
            process_count_limit_source: None,
            process_count_limit_ceiling: None,
            top_processes: Vec::new(),
        }),
        cgroup_memory: Default::default(),
        isolation: Some("process_tree".to_string()),
        source: "linux_procfs_process_tree".to_string(),
        usage: None,
    });

    let err = runner_exec_failure_error(&output).expect("runner failure error");

    assert!(err.message.contains("resource guard stopped process tree"));
    assert_eq!(
        err.details["execution"]["metrics"]["guard_violation"]["reason"].as_str(),
        Some("rss_limit_exceeded")
    );
    assert!(err.hints.iter().any(|hint| hint
        .message
        .contains("Runner resource guard stopped the job")
        && hint.message.contains("homeboy runner set <runner> --json")));
}

#[test]
fn runner_exec_failure_error_keeps_rig_not_found_without_contract_field() {
    let output = failed_runner_exec_output(
        "",
        r#"{"success":false,"error":{"code":"rig.not_found","message":"Rig not found","details":{"rig":"missing"}}}"#,
    );

    let err = runner_exec_failure_error(&output).expect("runner failure error");

    assert_eq!(
        err.details["failure_context"]["error_code"].as_str(),
        Some("rig.not_found")
    );
    assert_eq!(
        err.details["failure_context"]["error_details"]["rig"].as_str(),
        Some("missing")
    );
    assert!(err.details["failure_context"]
        .get("contract_field")
        .is_none());
    let hints = err
        .hints
        .iter()
        .map(|hint| hint.message.as_str())
        .collect::<Vec<_>>();
    assert!(hints
        .iter()
        .any(|hint| hint.contains("structured error: `rig.not_found`")));
    assert!(hints
        .iter()
        .any(|hint| hint.contains("details: {\"rig\":\"missing\"}")));
    assert!(hints
        .iter()
        .any(|hint| hint.contains("homeboy runner exec lab -- homeboy rig list")));
    assert!(!hints
        .iter()
        .any(|hint| hint.contains("unknown contract field")));
}

#[test]
fn runner_exec_failure_error_never_reports_the_unknown_contract_field_sentinel() {
    let cases = [
        (
            "file does not exist: /home/chubes/Developer/static-site-importer/static-site-importer.php",
            None,
        ),
        (
            "unknown field `failure_context`, expected `schema` or `status`",
            Some("failure_context"),
        ),
    ];
    for (problem, contract_field) in cases {
        let stderr = json!({
            "success": false,
            "error": {
                "code": "validation.invalid_argument",
                "message": format!("Invalid argument 'unknown contract field': {problem}"),
                "details": { "field": "unknown contract field", "problem": problem }
            }
        })
        .to_string();
        let output = failed_runner_exec_output("", &stderr);

        let err = runner_exec_failure_error(&output).expect("runner failure error");

        assert_eq!(
            err.details["failure_context"]
                .get("contract_field")
                .and_then(|field| field.as_str()),
            contract_field
        );
        let hints = err
            .hints
            .iter()
            .map(|hint| hint.message.as_str())
            .collect::<Vec<_>>();
        assert!(hints.iter().any(|hint| hint.contains(problem)), "{hints:?}");
        assert!(!hints
            .iter()
            .any(|hint| hint.contains("contract field: `unknown contract field`")));
        if let Some(field) = contract_field {
            assert!(hints
                .iter()
                .any(|hint| hint.contains(&format!("contract field: `{field}`"))));
        }
    }
}

#[test]
fn runner_exec_failure_error_promotes_homeboy_job_event_message_error() {
    let mut output = failed_runner_exec_output("", "generic stderr");
    output.job_events = Some(vec![homeboy_core::api_jobs::JobEvent {
        sequence: 1,
        job_id: uuid::Uuid::new_v4(),
        kind: homeboy_core::api_jobs::JobEventKind::Error,
        timestamp_ms: 1,
        message: Some(
            r#"runner emitted: {"success":false,"error":{"code":"extension.not_found","message":"Extension not found: wordpress"}}"#
                .to_string(),
        ),
        data: None,
    }]);

    let err = runner_exec_failure_error(&output).expect("runner failure error");

    assert!(err.message.contains("Extension not found: wordpress"));
    assert_eq!(
        err.details["runner_error"]["code"].as_str(),
        Some("extension.not_found")
    );
    assert!(err.details["execution"]["job_events"].is_array());
}

/// Extra-Chill/homeboy#20771: the terminal result's stdout is a run-plan
/// envelope whose text mentions URLs, a `?`, and `&...key...=` fragments.
/// Redaction must keep it a parseable envelope so the aggregate projects.
#[test]
fn runner_exec_redaction_keeps_run_plan_envelope_stdout_parseable() {
    let env = HashMap::from([(
        "OPENAI_API_KEY".to_string(),
        "sk-test-secret-value".to_string(),
    )]);
    let envelope = serde_json::to_string_pretty(&json!({
        "success": true,
        "data": {
            "schema": "homeboy/agent-task-aggregate/v1",
            "status": "succeeded",
            "transcript": "fetched https://example.test/x?a=1 then T942BEYAQ==&monkey_key_notes=keep and used sk-test-secret-value",
            "link": "https://example.test/pr?token=abc&ok=1",
            "author": "homeboy",
            "usage": { "input_tokens": 12 }
        }
    }))
    .unwrap();
    let events = vec![homeboy_core::api_jobs::JobEvent {
        sequence: 1,
        job_id: uuid::Uuid::new_v4(),
        kind: homeboy_core::api_jobs::JobEventKind::Result,
        timestamp_ms: 1,
        message: None,
        data: Some(json!({ "stdout": envelope, "stderr": "" })),
    }];

    let redacted = redact_runner_job_events(&events, &env, &[]);
    let stdout = redacted[0].data.as_ref().unwrap()["stdout"]
        .as_str()
        .expect("stdout stays a string");
    let parsed: Value = serde_json::from_str(stdout).expect("envelope still parses");

    assert_eq!(parsed["data"]["schema"], "homeboy/agent-task-aggregate/v1");
    assert_eq!(parsed["data"]["author"], "homeboy");
    assert_eq!(parsed["data"]["usage"]["input_tokens"], 12);
    assert_eq!(
        parsed["data"]["transcript"],
        "fetched https://example.test/x?a=1 then T942BEYAQ==&monkey_key_notes=keep and used [REDACTED]"
    );
    assert_eq!(
        parsed["data"]["link"],
        "https://example.test/pr?token=[REDACTED]&ok=1"
    );
}
