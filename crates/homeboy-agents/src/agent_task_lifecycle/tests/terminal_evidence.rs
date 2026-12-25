//! The typed `terminal_evidence` field.

use super::*;

#[test]
fn terminal_evidence_is_typed_or_refused() {
    assert_typed_or_refused(
        "terminal_evidence",
        &[
            "interrupted_owner",
            "terminal_phase",
            "terminal_failure_classification",
            "stop_reason",
            "artifact_projection",
            "recovered_controller_disconnect",
            "pre_execution_recovery",
            "cancelled_stale_running",
            "detached_cook_handoff_cancellation",
        ],
        json!({ "cancelled_stale_running": true }),
        "terminal evidence",
        |record| record.terminal_evidence_for_test().cancelled_stale_running = false,
    );
}
