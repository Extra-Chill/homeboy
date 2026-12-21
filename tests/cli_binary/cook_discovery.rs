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
    for (cook_id, repo, task_url, day) in [
        (COOK, "alpha", ISSUE, 1),
        ("cook-active", "beta", PR, 3),
        ("cook-blocked", "gamma", ISSUE, 4),
        ("cook-older", "delta", ISSUE, 2),
    ] {
        let run_id = submit_cook(&store, cook_id, repo, task_url);
        store
            .mutate_record(&run_id, |record| {
                record.submitted_at = format!("2099-01-0{day}T00:00:00Z");
                if cook_id == COOK {
                    record.set_state_for_test(RunExecutionState::Succeeded);
                    record.lifecycle.execution.finished_at = Some("2099-01-01T00:02:00Z".into());
                } else if cook_id != "cook-older" {
                    record.set_state_for_test(RunExecutionState::Running);
                }
                if cook_id == "cook-blocked" {
                    record.metadata["cook_progress"] = json!({
                        "phase": "queued_local_pressure",
                        "activity": {"local_dispatch_wait": {
                            "pressure": {"load1": 24.74},
                            "pressure_thresholds": {"load1": 18.0},
                            "queue_position": 1,
                            "eta_seconds": 240,
                            "pressure_holders": [{"run_id": "cook-holder"}]
                        }}
                    });
                }
                true
            })
            .unwrap();
        if cook_id == COOK {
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

fn submit_cook(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    repo: &str,
    task_url: &str,
) -> String {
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
    record_cook_attempt_in_store(store, cook_id, 1, &run_id).unwrap();
    run_id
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
fn human_status_and_latest_cooks() {
    let context = fixture();
    let run = |args: &[&str]| {
        let output = context
            .command(TestBinary::HomeboyFixture)
            .args(["--placement", "local", "agent-task"])
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        eprintln!(
            "homeboy --placement local agent-task {}\n{stdout}",
            args.join(" ")
        );
        stdout
    };
    let blocked = "waiting: held by pressure: load 24.74 >= 18.00; clears when pressure drops below its admission threshold, ETA <= 240s; position 1; est. <= 240s from declared budgets; holder: cook-holder";
    let running = run(&["status", "cook-active", "--human"]);
    let waiting = run(&["status", "cook-blocked", "--human"]);
    let published = run(&["status", COOK, "--human"]);
    let latest = run(&["list", "--limit", "3"]);
    assert_eq!(running, "cook-active running running local - -\n");
    assert_eq!(
        waiting,
        format!("cook-blocked running queued_local_pressure local - -\n{blocked}\n")
    );
    assert_eq!(
        published,
        format!("{COOK} succeeded succeeded local 2m {PR}\n")
    );
    assert_eq!(latest, format!("cook-blocked running queued_local_pressure local - -; {blocked}\ncook-active running running local - -\ncook-older queued queued local - -\n"));
    let json: Value = serde_json::from_str(&run(&["status", "cook-blocked", "--json"])).unwrap();
    assert_eq!(
        json["data"]["local_dispatch_wait"]["pressure"]["load1"],
        24.74
    );
}

/// Piped status is for machines: it prints the JSON envelope, never the
/// human row, and carries the row's state, phase, and wait reason.
#[test]
fn piped_status_prints_the_json_envelope_with_phase_and_wait_reason() {
    let context = fixture();
    let status = |cook_id: &str| -> Value {
        let output = context
            .command(TestBinary::HomeboyFixture)
            .args(["--placement", "local", "agent-task", "status", cook_id])
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_str(&stdout)
            .unwrap_or_else(|error| panic!("status stdout is not JSON ({error}): {stdout}"))
    };

    let blocked = status("cook-blocked");
    assert_eq!(blocked["operation"], "status");
    assert_eq!(blocked["data"]["state"], "running");
    assert_eq!(blocked["data"]["phase"], "queued_local_pressure");
    assert_eq!(
        blocked["data"]["wait_reason"],
        "held by pressure: load 24.74 >= 18.00; clears when pressure drops below its admission threshold, ETA <= 240s; position 1; est. <= 240s from declared budgets; holder: cook-holder"
    );

    // A Cook queued at source materialization that no driver owns.
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = submit_cook(&store, "cook-materializing", "epsilon", ISSUE);
    store
        .mutate_record(&run_id, |record| {
            record.metadata["cook_progress"] = json!({"phase": "source_materialization"});
            true
        })
        .unwrap();
    let queued = status("cook-materializing");
    assert_eq!(queued["data"]["state"], "queued");
    assert_eq!(queued["data"]["phase"], "source_materialization");
    assert!(queued["data"]["wait_reason"].is_null(), "{queued}");
    assert_eq!(
        queued["data"]["reason"],
        "The Cook is queued at source_materialization but no live driver owns it."
    );
}

#[test]
fn scoped_list_finds_old_publications_and_still_supports_active_only() {
    let context = fixture();
    let list = |args: &[&str]| -> Vec<Value> {
        let output = context
            .command(TestBinary::HomeboyFixture)
            .args(["agent-task", "list", "--json"])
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
    for filter in [["--repo", "alpha"]] {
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
