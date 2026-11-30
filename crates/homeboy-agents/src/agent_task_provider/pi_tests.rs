use super::pi::*;
use crate::agent_task::AgentTaskOutcomeStatus;
use serde_json::json;

fn stream(message: serde_json::Value) -> String {
    format!(
        "{}\n{}\n",
        json!({"type":"message_end","message":message}),
        json!({"type":"turn_end"})
    )
}

#[test]
fn bash_timing_classifies_correlated_commands_once() {
    let request = json!({"inputs":{"homeboy":{"gates":{"verify":["custom-gate --verify"]}}}});
    let mut events = Vec::new();
    for (id, command) in [
        ("gate", "cd repo && custom-gate --verify"),
        ("build", "cargo test -p narrow"),
        ("other", "echo cargo test"),
        ("missing", "ls"),
    ] {
        if id != "missing" {
            events.push(json!({"type":"tool_execution_start", "toolName":"bash", "toolCallId":id, "args":{"command":command}}));
        }
        events.push(json!({"type":"tool_execution_end", "toolName":"bash", "toolCallId":id}));
        events.push(json!({"type":"message_end", "message":{"role":"toolResult", "toolName":"bash", "toolCallId":id, "durationMs":10}}));
    }
    let stdout = events
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let result = outcome(&request, &stdout, "", Some(0), "pi", None);
    assert_eq!(result.metadata["tool_ms_by_name"]["bash"], 40.0);
    assert_eq!(
        result.metadata["bash_ms_by_command_class"],
        json!({"declared_gate":10.0,"build_test":10.0,"other":10.0,"unknown":10.0})
    );
}

#[test]
fn recorded_stream_outcomes() {
    let request = json!({"task_id":"pi-recording", "output_declarations":[{"name":"review_form","required":true}]});
    let success = include_str!("fixtures/pi-success.jsonl");
    assert_eq!(
        super::pi_response::served_models(std::io::Cursor::new(success)),
        vec!["upstream-model"]
    );
    let result = outcome(
        &request,
        &format!("invalid\n{success}"),
        "",
        Some(0),
        "pi",
        None,
    );
    assert_eq!(result.status, AgentTaskOutcomeStatus::Succeeded);
    assert_eq!(result.outputs["review_form"]["completion"], "complete");
    assert_eq!(result.metadata["usage"]["total_tokens"], 30.0);
    assert_eq!(result.metadata["usage"]["cost_usd"], 0.123457);
    assert_eq!(result.metadata["invalid_event_lines"], 1);
    assert_eq!(result.metadata["model"], "route");
    let error = stream(
        json!({"role":"assistant","stopReason":"error","errorMessage":"provider unavailable"}),
    );
    let result = outcome(&request, &error, "", Some(0), "pi", None);
    assert_eq!(result.status, AgentTaskOutcomeStatus::ProviderError);
    assert_eq!(
        result.summary.as_deref(),
        Some("Pi model request failed: provider unavailable")
    );
    let retry = format!(
        "{success}{}\n",
        json!({"type":"auto_retry_end","success":false,"finalError":"retry exhausted"})
    );
    let result = outcome(&request, &retry, "", Some(0), "pi", None);
    assert_eq!(result.status, AgentTaskOutcomeStatus::ProviderError);
    assert_eq!(
        result.summary.as_deref(),
        Some("Pi model request failed: retry exhausted")
    );
    let result = outcome(&request, "invalid\n", "", Some(0), "pi", None);
    assert_eq!(
        result.summary.as_deref(),
        Some("Pi exited without producing an assistant message.")
    );
    let result = outcome(&request, "", "1\n2\n3\n4\n5\n6", Some(1), "pi", None);
    assert_eq!(
        result.summary.as_deref(),
        Some("Pi execution failed: 2\n3\n4\n5\n6")
    );
    let result = outcome(
        &request,
        &stream(json!({"role":"assistant","stopReason":"stop"})),
        "",
        Some(0),
        "pi",
        None,
    );
    assert_eq!(result.status, AgentTaskOutcomeStatus::Failed);
}

#[test]
fn message_durations_are_summed_by_role_and_tool() {
    let messages = [
        json!({"role":"assistant","durationMs":100.5}),
        json!({"role":"toolResult","toolName":"bash","durationMs":200}),
        json!({"role":"toolResult","toolName":"read","durationMs":30.5}),
        json!({"role":"assistant","durationMs":50,"stopReason":"stop"}),
        json!({"role":"toolResult","toolName":"bash","durationMs":400}),
    ];
    let recorded = messages.into_iter().map(stream).collect::<String>();
    let result = outcome(&json!({}), &recorded, "", Some(0), "pi", None);
    assert_eq!(result.metadata["model_ms"], 150.5);
    assert_eq!(result.metadata["tool_ms"], 630.5);
    assert_eq!(
        result.metadata["tool_ms_by_name"],
        json!({"bash":600.0,"read":30.5})
    );

    let legacy = [
        json!({"role":"assistant","stopReason":"stop"}),
        json!({"role":"toolResult","toolName":"bash"}),
        json!({"role":"toolResult","toolName":"read","durationMs":"invalid"}),
    ]
    .into_iter()
    .map(stream)
    .collect::<String>();
    let result = outcome(&json!({}), &legacy, "", Some(0), "pi", None);
    assert_eq!(result.metadata["model_ms"], 0.0);
    assert_eq!(result.metadata["tool_ms"], 0.0);
    assert_eq!(
        result.metadata["tool_ms_by_name"],
        json!({"bash":0.0,"read":0.0})
    );
}

#[test]
fn prompt_session_and_model_contract() {
    let temp = tempfile::tempdir().unwrap();
    let request = json!({"task_id":"a/b", "instructions":"é".repeat(60 * 1024), "executor":{"model":"sample-provider/test"}, "output_declarations":[{"name":"review_form","required":true}]});
    let args = args(&request, temp.path(), vec!["--mode".into(), "json".into()]).unwrap();
    assert_eq!(args[2], "--session");
    assert!(args[3].ends_with("a-b-pi-session.jsonl"));
    assert_eq!(&args[4..6], ["--model", "sample-provider/test"]);
    let instructions = std::fs::read_to_string(temp.path().join("a-b-pi-instructions.md")).unwrap();
    assert!(instructions.contains("Output declarations:"));
    assert!(instructions.contains("review_form"));
    assert!(args[6].starts_with("Your full task instructions are in "));
    assert_eq!(
        agent_dir(
            &json!({"pi_agent_dir":"~/custom"}),
            &[("HOME".into(), "/tmp/test-home".into())]
        ),
        "/tmp/test-home/custom"
    );
}

#[test]
fn readiness_missing_executable_is_not_retryable() {
    let root = tempfile::tempdir().unwrap();
    let executable = root.path().join("missing-pi");
    let result = readiness(
        &json!({"command": executable}),
        &[],
        std::time::Duration::from_secs(2),
        None,
    )
    .unwrap();
    assert!(!result.ready);
    assert!(!result.retryable);
    assert_eq!(result.classification, "deterministic_incompatibility");
    assert_eq!(result.reason, "executable_not_found");
    assert!(result.remediation.contains(executable.to_str().unwrap()));
}

#[cfg(unix)]
#[test]
fn bounded_readiness_classifies_fake_pi() {
    // Probes inherit HOME; isolate it so no local Pi state is visible.
    let _home = homeboy_core::test_support::HomeGuard::new();
    let fake = super::test_pi::FakePi::with_probes(
        "exit 1",
        "printf 'pi 1.0\\n'",
        "printf '%s\\n' \"$CATALOG\"",
    );
    let timeout = std::time::Duration::from_secs(2);
    for (model, catalog, reason) in [
        ("sample-provider/test", "sample-provider test", ""),
        ("test", "sample-provider test", "model_not_qualified"),
        ("other/test", "sample-provider test", "model_not_available"),
        (
            "sample-provider/test",
            "No models available",
            "no_models_available",
        ),
    ] {
        let result = readiness(
            &json!({"command":fake.command,"model":model,"pi_agent_dir":"/example/pi-agent"}),
            &[("CATALOG".into(), catalog.into())],
            timeout,
            None,
        )
        .unwrap();
        assert_eq!(result.reason, reason);
        assert_eq!(result.ready, reason.is_empty());
        assert!(!result.cache_key.is_empty());
        if reason == "model_not_qualified" {
            assert_eq!(
                result.identity["candidates"],
                json!(["sample-provider/test"])
            );
        }
        if reason == "no_models_available" {
            assert_eq!(result.classification, "auth_failure");
            assert!(result.remediation.contains("/example/pi-agent"));
            assert!(result.remediation.contains("provider_config.pi_agent_dir"));
            assert!(result.remediation.contains("PI_CODING_AGENT_DIR"));
        }
    }
    let result = readiness(&fake.config(), &[], std::time::Duration::ZERO, None).unwrap();
    assert_eq!(result.classification, "transient_failure");
    assert!(result.retryable);
}
