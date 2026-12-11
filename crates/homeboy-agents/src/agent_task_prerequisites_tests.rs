use super::*;
use serde_json::json;
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

fn record(state: RunExecutionState) -> AgentTaskRunRecord {
    serde_json::from_value(json!({
        "schema": "homeboy/agent-task-run/v1", "run_id": "run", "plan_id": "plan",
        "state": state, "submitted_at": "2026-01-01T00:00:00Z", "plan_path": "/plan",
    }))
    .expect("record")
}

/// Scripted resolver: each reference answers its queued statuses in order,
/// repeating the last one.
struct Scripted(RefCell<BTreeMap<String, VecDeque<PrerequisiteStatus>>>);

impl Scripted {
    fn new(script: &[(&str, Vec<PrerequisiteStatus>)]) -> Self {
        Self(RefCell::new(
            script
                .iter()
                .map(|(reference, statuses)| (reference.to_string(), statuses.clone().into()))
                .collect(),
        ))
    }
}

impl PrerequisiteResolver for Scripted {
    fn resolve(&self, prerequisite: &CookPrerequisite) -> PrerequisiteStatus {
        let mut script = self.0.borrow_mut();
        let queue = script.get_mut(prerequisite.reference()).expect("scripted");
        if queue.len() > 1 {
            queue.pop_front().expect("status")
        } else {
            queue.front().cloned().expect("status")
        }
    }
}

const PR: &str = "https://github.com/Extra-Chill/homeboy/pull/20586";

fn policy(timeout: Option<Duration>) -> PrerequisiteWaitPolicy {
    PrerequisiteWaitPolicy {
        poll: Duration::from_secs(60),
        timeout,
    }
}

#[test]
fn references_parse_into_providers() {
    assert_eq!(
        CookPrerequisite::parse("https://github.com/Extra-Chill/homeboy/pull/20586/files"),
        Ok(CookPrerequisite::PullRequest {
            url: PR.to_string()
        })
    );
    assert_eq!(
        CookPrerequisite::parse("https://github.com/Extra-Chill/homeboy/issues/20585#top"),
        Ok(CookPrerequisite::Issue {
            url: "https://github.com/Extra-Chill/homeboy/issues/20585".to_string()
        })
    );
    assert_eq!(
        CookPrerequisite::parse("agent-task-1234"),
        Ok(CookPrerequisite::Run {
            id: "agent-task-1234".to_string()
        })
    );
    for invalid in [
        "",
        "https://github.com/Extra-Chill/homeboy",
        "https://github.com/Extra-Chill/homeboy/pull/abc",
        "ftp://example.com/x",
        "owner/repo#12",
    ] {
        assert!(CookPrerequisite::parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn provider_states_classify_as_satisfied_pending_or_failed() {
    assert!(matches!(
        pull_request_status("MERGED", Some("2026-12-11T00:00:00Z")),
        PrerequisiteStatus::Satisfied(_)
    ));
    assert!(matches!(
        pull_request_status("OPEN", None),
        PrerequisiteStatus::Pending(_)
    ));
    assert!(matches!(
        pull_request_status("CLOSED", None),
        PrerequisiteStatus::Failed(_)
    ));
    assert!(matches!(
        issue_status("CLOSED", Some("COMPLETED")),
        PrerequisiteStatus::Satisfied(_)
    ));
    assert!(matches!(
        issue_status("OPEN", None),
        PrerequisiteStatus::Pending(_)
    ));
    assert_eq!(
        issue_status("CLOSED", Some("NOT_PLANNED")),
        PrerequisiteStatus::Failed("issue closed as not planned".to_string())
    );
    assert!(matches!(
        run_status("run", Some(&record(RunExecutionState::Succeeded))),
        PrerequisiteStatus::Satisfied(_)
    ));
    assert!(matches!(
        run_status("run", Some(&record(RunExecutionState::Running))),
        PrerequisiteStatus::Pending(_)
    ));
    assert!(matches!(
        run_status("run", Some(&record(RunExecutionState::Failed))),
        PrerequisiteStatus::Failed(_)
    ));
    assert!(matches!(
        run_status("missing", None),
        PrerequisiteStatus::Failed(_)
    ));
}

#[test]
fn a_waiting_cook_names_unmet_prerequisites_then_starts_when_satisfied() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = AgentTaskLifecycleStore::from_data_root(dir.path().to_path_buf());
    let prerequisites = [
        CookPrerequisite::parse(PR).unwrap(),
        CookPrerequisite::parse("agent-task-upstream").unwrap(),
    ];
    let resolver = Scripted::new(&[
        (
            PR,
            vec![
                PrerequisiteStatus::Pending("pull request is open".into()),
                PrerequisiteStatus::Satisfied("merged".into()),
            ],
        ),
        (
            "agent-task-upstream",
            vec![PrerequisiteStatus::Satisfied("run succeeded".into())],
        ),
    ]);
    let mut observed = Vec::new();
    let outcome = wait_for_prerequisites(
        &store,
        "cook-1",
        &prerequisites,
        &resolver,
        policy(None),
        &mut |poll| {
            assert_eq!(poll, Duration::from_secs(60));
            observed.push(read_cook_prerequisites(&store, "cook-1").expect("persisted"));
        },
    )
    .expect("wait");
    assert_eq!(outcome, PrerequisiteWaitOutcome::Satisfied);
    assert_eq!(observed.len(), 1);
    let waiting = &observed[0];
    assert_eq!(waiting.state, PrerequisiteWaitState::Waiting);
    assert_eq!(waiting.unmet, vec![PR.to_string()]);
    assert_eq!(
        waiting.describe(),
        format!("waiting for prerequisites: {PR}")
    );
    let done = read_cook_prerequisites(&store, "cook-1").expect("persisted");
    assert_eq!(done.state, PrerequisiteWaitState::Satisfied);
    assert!(done.unmet.is_empty());
    assert_eq!(done.since, waiting.since);
}

#[test]
fn a_terminal_prerequisite_failure_blocks_the_cook() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = AgentTaskLifecycleStore::from_data_root(dir.path().to_path_buf());
    let prerequisites = [CookPrerequisite::parse(PR).unwrap()];
    let resolver = Scripted::new(&[(
        PR,
        vec![
            PrerequisiteStatus::Pending("pull request is open".into()),
            PrerequisiteStatus::Failed("pull request closed without merging".into()),
        ],
    )]);
    let outcome = wait_for_prerequisites(
        &store,
        "cook-2",
        &prerequisites,
        &resolver,
        policy(None),
        &mut |_| {},
    )
    .expect("wait");
    let reason = format!("prerequisite {PR} failed: pull request closed without merging");
    assert_eq!(outcome, PrerequisiteWaitOutcome::Blocked(reason.clone()));
    let blocked = read_cook_prerequisites(&store, "cook-2").expect("persisted");
    assert_eq!(blocked.state, PrerequisiteWaitState::Blocked);
    assert_eq!(blocked.reason.as_deref(), Some(reason.as_str()));
    assert_eq!(blocked.prerequisites[0].status, "failed");
}

#[test]
fn an_expired_timeout_blocks_instead_of_waiting_forever() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = AgentTaskLifecycleStore::from_data_root(dir.path().to_path_buf());
    let prerequisites = [CookPrerequisite::parse(PR).unwrap()];
    let resolver = Scripted::new(&[(PR, vec![PrerequisiteStatus::Pending("open".into())])]);
    let outcome = wait_for_prerequisites(
        &store,
        "cook-3",
        &prerequisites,
        &resolver,
        policy(Some(Duration::ZERO)),
        &mut |_| panic!("an expired wait must not sleep"),
    )
    .expect("wait");
    assert_eq!(
        outcome,
        PrerequisiteWaitOutcome::Blocked(format!("prerequisites not satisfied within 0s: {PR}"))
    );
    let blocked = read_cook_prerequisites(&store, "cook-3").expect("persisted");
    assert_eq!(blocked.timeout_seconds, Some(0));
}

/// The production resolver reads Homeboy runs from the lifecycle store: a
/// running upstream holds the Cook, a succeeded one releases it, and a failed
/// one blocks it.
#[test]
fn run_prerequisites_resolve_from_the_lifecycle_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = AgentTaskLifecycleStore::from_data_root(dir.path().to_path_buf());
    let resolver = DefaultPrerequisiteResolver::new(store.clone());
    let upstream = CookPrerequisite::parse("agent-task-upstream").unwrap();
    let write = |state| {
        let mut upstream = record(state);
        upstream.run_id = "agent-task-upstream".to_string();
        store.write_record(&upstream).expect("write record");
    };
    write(RunExecutionState::Running);
    assert!(matches!(
        resolver.resolve(&upstream),
        PrerequisiteStatus::Pending(_)
    ));
    write(RunExecutionState::Succeeded);
    let outcome = wait_for_prerequisites(
        &store,
        "cook-after-run",
        std::slice::from_ref(&upstream),
        &resolver,
        policy(None),
        &mut |_| panic!("a satisfied prerequisite does not wait"),
    )
    .expect("wait");
    assert_eq!(outcome, PrerequisiteWaitOutcome::Satisfied);
    write(RunExecutionState::Failed);
    assert!(matches!(
        resolver.resolve(&upstream),
        PrerequisiteStatus::Failed(_)
    ));
}
