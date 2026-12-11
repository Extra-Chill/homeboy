use homeboy::core::observation::{ObservationStore, RunRecord};
use homeboy_core::test_support::{bounded_output, HermeticTestContext, TestBinary};
use serde_json::{json, Value};

#[test]
fn runs_find_returns_the_bounded_newest_first_envelope() {
    let context = HermeticTestContext::new();
    let store = ObservationStore::open_initialized_in_roots(&context.path_roots()).expect("store");
    for (id, started_at) in [
        ("agent-task-older", "2026-12-01T00:00:00Z"),
        ("agent-task-newer", "2026-12-06T00:00:00Z"),
    ] {
        store
            .import_run(&RunRecord {
                id: id.to_string(),
                kind: "agent-task".to_string(),
                started_at: started_at.to_string(),
                status: "running".to_string(),
                metadata_json: json!({"agent_task_run": {
                    "candidate": {"base_sha": "0000", "candidate_sha": "6cb73e9d"},
                    "metadata": {"activity_contexts": [{
                        "task_url": "https://github.com/Automattic/static-site-importer/pull/3674",
                        "repository": "Automattic/static-site-importer",
                    }]},
                }}),
                ..Default::default()
            })
            .expect("seed run");
    }
    drop(store);

    let mut command = context.command(TestBinary::HomeboyFixture);
    command.args([
        "--placement",
        "local",
        "runs",
        "find",
        "static-site-importer#3674",
        "--limit",
        "1",
        "--json",
    ]);
    let output = bounded_output(command);
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let envelope: Value = serde_json::from_slice(&output.stdout).expect("JSON envelope");
    assert_eq!(envelope["success"], true);
    assert_eq!(envelope["data"]["variant"], "find");
    let payload = &envelope["data"]["payload"];
    assert_eq!(payload["command"], "runs.find");
    assert_eq!(payload["query"], "static-site-importer#3674");
    assert_eq!(payload["matched_runs"], 1);
    assert_eq!(payload["truncated"], true);
    let run = &payload["runs"][0];
    assert_eq!(run["id"], "agent-task-newer");
    assert_eq!(run["kind"], "agent-task");
    assert_eq!(run["status"], "running");
    assert_eq!(run["repo"], "Automattic/static-site-importer");
    assert_eq!(
        run["task_url"],
        "https://github.com/Automattic/static-site-importer/pull/3674"
    );
    assert_eq!(run["head_sha"], "6cb73e9d");
    assert_eq!(run["placement"], "local");
    assert_eq!(run["created_at"], "2026-12-06T00:00:00Z");
    assert_eq!(
        run["commands"]["show"],
        "homeboy runs show agent-task-newer"
    );
    assert_eq!(
        run["commands"]["artifacts"],
        "homeboy runs artifacts agent-task-newer"
    );
}
