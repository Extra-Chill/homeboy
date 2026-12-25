//! The typed controller record.

use super::*;

#[test]
fn a_controller_record_is_typed_or_refused() {
    assert_typed_or_refused(
        "controller_record",
        &[
            "cook_controller_failure",
            "runner_result_projection",
            "lab_staging_controller_job_id",
            "lab_staging_controller_runner_id",
            "remote_command",
            "recovered_by",
            "client_context",
            "control_plane_references",
        ],
        json!({ "remote_command": ["homeboy", "cook"] }),
        "controller record",
        |record| record.controller_record_for_test().remote_command.clear(),
    );
}
