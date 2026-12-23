use super::*;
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
