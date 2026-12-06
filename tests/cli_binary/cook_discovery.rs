use homeboy::agents::agent_task_lifecycle::{
    record_cook_attempt_in_store, record_cook_finalization_in_store, AgentTaskLifecycleStore,
};
use homeboy::agents::agent_task_schedule::AgentTaskPlan;
use homeboy::core::test_support::{HermeticTestContext, TestBinary};
use homeboy_lifecycle_contract::RunExecutionState;
use serde_json::{json, Value};

const COOK: &str = "cook-published";
const PR: &str = "https://github.com/example/alpha/pull/42";
const ISSUE: &str = "https://github.com/example/alpha/issues/12";
const SHA: &str = "1234567890123456789012345678901234567890";

fn fixture() -> HermeticTestContext {
    let context = HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    for (cook_id, repo, task_url) in [(COOK, "alpha", ISSUE), ("cook-active", "beta", PR)] {
        let run_id = format!("{cook_id}-attempt-1");
        let mut plan = AgentTaskPlan::new(
            format!("{cook_id}-plan"),
            vec![serde_json::from_value(json!({
                "task_id": "provider",
                "executor": {"backend": "fixture"},
                "instructions": "durable read fixture"
            }))
            .unwrap()],
        );
        plan.group_key = Some(repo.to_string());
        plan.tasks[0].workspace.task_url = Some(task_url.to_string());
        store
            .submit_plan_with_runtime_admission(&plan, &run_id, |_| Ok(json!({})))
            .unwrap();
        record_cook_attempt_in_store(&store, cook_id, 1, &run_id).unwrap();
        if cook_id == COOK {
            store
                .mutate_record(&run_id, |record| {
                    record.set_state_for_test(RunExecutionState::Succeeded);
                    record.submitted_at = "2025-01-01T00:00:00Z".to_owned();
                    true
                })
                .unwrap();
            record_cook_finalization_in_store(
                &store,
                &run_id,
                json!({
                    "status": "review_ready", "pr_url": PR,
                    "publication_proof": {"binding": {"remote_sha": SHA}}
                }),
            )
            .unwrap();
        }
    }
    context
}

#[test]
fn summary_prints_one_line_for_a_durable_cook_alias() {
    let context = fixture();
    let output = context
        .command(TestBinary::HomeboyFixture)
        .args(["agent-task", "status", COOK, "--summary"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        stdout,
        format!(
            "state=review_ready phase=succeeded stop_reason=- pr_url={PR} published_sha={SHA}\n"
        )
    );
}

#[test]
fn scoped_list_finds_old_publications_and_still_supports_active_only() {
    let context = fixture();
    let list = |args: &[&str]| -> Vec<Value> {
        let output = context
            .command(TestBinary::HomeboyFixture)
            .args(["agent-task", "list"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        envelope["data"]["entities"].as_array().unwrap().clone()
    };
    for filter in [["--repo", "alpha"], ["--task-url", ISSUE]] {
        let rows = list(&filter);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["cook_id"], COOK);
        assert_eq!(rows[0]["phase"], "succeeded");
    }
    let rows = list(&["--task-url", PR]);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["cook_id"], "cook-active");
    assert_eq!(rows[1]["cook_id"], COOK);
    let rows = list(&["--active", "--task-url", PR]);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["cook_id"], "cook-active");
}
