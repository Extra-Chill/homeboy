use homeboy::agents::agent_task_lifecycle::{
    record_unmaterialized_cook_admission_in_store, AgentTaskLifecycleStore,
};
use homeboy_core::test_support::{bounded_output, HermeticTestContext, TestBinary};
use serde_json::{json, Value};

#[test]
fn runs_list_cook_discovery_accepts_implicit_kind_and_alias() {
    let context = HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let repo = "example-org/matching-repo";
    for (id, repository) in [("cook-match", repo), ("cook-other", "example-org/other")] {
        record_unmaterialized_cook_admission_in_store(
            &store,
            id,
            json!({"source": {"repository": repository}}),
            "queued",
            "discovery fixture",
        )
        .expect("seed Cook record");
    }

    for kind in [None, Some("cook"), Some("agent-task")] {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command.args(["--placement", "local", "runs", "list", "--repo", repo]);
        if let Some(kind) = kind {
            command.args(["--kind", kind]);
        }
        let output = bounded_output(command);
        assert!(
            output.status.success(),
            "kind={kind:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let envelope: Value = serde_json::from_slice(&output.stdout).expect("JSON envelope");
        let report = &envelope["data"];
        assert_eq!(report["schema"], "homeboy/agent-task-discovery-page/v1");
        let rows = report["runs"].as_array().expect("Cook records");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["run_id"], "cook-match");
        assert_eq!(rows[0]["repo"], repo);
    }
}

#[test]
fn runs_list_cook_discovery_names_valid_kind_in_first_error_line() {
    let context = HermeticTestContext::new();
    for kind in ["bench", "workflow"] {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command.args([
            "--placement",
            "local",
            "--human",
            "runs",
            "list",
            "--kind",
            kind,
            "--repo",
            "example-org/repo",
        ]);
        let output = bounded_output(command);
        assert_eq!(output.status.code(), Some(2));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout
                .lines()
                .next()
                .unwrap_or_default()
                .contains("--kind agent-task"),
            "kind={kind}: {stdout}",
        );
    }
}
