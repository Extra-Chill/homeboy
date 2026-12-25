//! The typed ledger of provider runs.

use super::*;

#[test]
fn a_refused_admission_consumes_no_provider_execution() {
    let entry = |attempt: u32, state: &str| {
        json!({
            "task_id": "task-a", "attempt": attempt, "backend": "pi", "state": state,
            "started_at": "2020-01-01T00:00:00Z", "owner_identity": format!("run:task-a:{attempt}"),
            "execution_identity": format!("run:task-a:{attempt}:execution"),
        })
    };
    let entries = [
        entry(1, "admission_refused"),
        entry(2, "failed"),
        entry(3, "succeeded"),
    ];
    let mut record = json!(AgentTaskRunRecord::new_queued(
        "run",
        "plan",
        "/plan.json",
        "now"
    ));
    record["provider_executions"] = json!({ "entries": entries });
    let record: AgentTaskRunRecord = serde_json::from_value(record).expect("record");
    assert_eq!(json!(record.provider_executions()), json!(entries));
    // A refused admission never ran a provider.
    assert_eq!(record.provider_executions_consumed(), 2);
}
