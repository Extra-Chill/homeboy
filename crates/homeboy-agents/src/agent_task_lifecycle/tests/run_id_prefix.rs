//! Operator-typed run ID prefixes (#19676).

use super::*;

#[test]
fn unambiguous_prefix_resolves_and_ambiguous_prefix_names_its_candidates() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    for run_id in [
        "agent-task-f2420e50-1c2d-4e5f-8a9b-000000000001",
        "agent-task-f2420e51-1c2d-4e5f-8a9b-000000000002",
    ] {
        store
            .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
            .expect("submitted");
    }

    assert_eq!(
        resolve_run_id_prefix_in_store(&store, "agent-task-f2420e50").expect("unique prefix"),
        "agent-task-f2420e50-1c2d-4e5f-8a9b-000000000001"
    );
    assert_eq!(
        resolve_run_id_prefix_in_store(&store, "agent-task-f2420e51-1c2d-4e5f-8a9b-000000000002")
            .expect("exact id"),
        "agent-task-f2420e51-1c2d-4e5f-8a9b-000000000002"
    );
    assert_eq!(
        resolve_run_id_prefix_in_store(&store, "agent-task-0000").expect("unknown id"),
        "agent-task-0000"
    );
    let ambiguous =
        resolve_run_id_prefix_in_store(&store, "agent-task-f2420e5").expect_err("ambiguous prefix");
    assert!(
        ambiguous
            .message
            .contains("agent-task-f2420e50-1c2d-4e5f-8a9b-000000000001")
            && ambiguous
                .message
                .contains("agent-task-f2420e51-1c2d-4e5f-8a9b-000000000002"),
        "{}",
        ambiguous.message
    );
}
