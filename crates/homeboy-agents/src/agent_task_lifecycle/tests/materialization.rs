//! The typed materialization.

use super::*;

#[test]
fn a_materialization_is_typed_or_refused() {
    assert_typed_or_refused(
        "materialization",
        &[
            "source_checkout",
            "materialization_execution_ids",
            "materialization_owner",
            "materialization_resume",
        ],
        json!({ "source_checkout": {
            "schema": LAB_SOURCE_CHECKOUT_SCHEMA, "local_path": "/repo", "git_branch": null,
            "git_sha": null, "git_remote": null, "dirty": null,
        }}),
        "materialization",
        |record| record.materialization_for_test().source_checkout = None,
    );
}
