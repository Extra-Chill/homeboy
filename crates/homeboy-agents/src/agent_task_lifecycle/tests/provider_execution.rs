//! The typed provider execution.

use super::*;

#[test]
fn a_provider_execution_is_typed_or_refused() {
    assert_typed_or_refused(
        "runner_observation",
        &[
            "provider_state",
            "runner_queue",
            "active_provider",
            "runner_job_last_seen_at",
            "local_provider_ownership",
            "runner_execution_context",
            "runner_execution_runtime",
            "provider_rotation",
            "provider_run_ids",
        ],
        json!({
            "status": null, "disconnected": false, "execution": null, "synchronization": null,
            "provider_execution": { "state": "active" },
        }),
        "provider execution",
        |record| record.provider_execution_for_test().state = None,
    );
}
