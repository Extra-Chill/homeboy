//! The typed ledger of provider runs.

use super::*;

#[test]
fn a_provider_ledger_is_typed_or_refused() {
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
    let record = assert_typed_or_refused(
        "provider_executions",
        &["provider_executions"],
        json!({ "entries": entries }),
        "provider executions",
        |record| record.set_provider_execution_for_test(ProviderExecutionState::Running),
    );
    assert_eq!(json!(record.provider_executions()), json!(entries));
    // A refused admission never ran a provider.
    assert_eq!(record.provider_executions_consumed(), 2);
}
