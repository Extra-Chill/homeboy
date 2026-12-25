//! The typed Cook progress.

use super::*;

#[test]
fn cook_progress_is_typed_or_refused() {
    assert_typed_or_refused(
        "cook_progress",
        &[
            "cook_progress",
            "worktree_provision",
            "cook_operation_claims",
            "fresh_attempt_workspace_reset",
        ],
        json!({ "current": { "phase": "terminal", "updated_at": "2020-01-01T00:00:00Z" } }),
        "Cook progress",
        |record| record.cook_progress_for_test().phase = "retry".to_string(),
    );
}
