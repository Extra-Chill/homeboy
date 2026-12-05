//! #20209: a Cook whose task was resolved outside it — its tracker closed or
//! merged, or its candidate already on base — ends `superseded` with the
//! evidence instead of admitting another attempt or reporting a failure.
use super::*;
use homeboy_core::test_support::EnvVarGuard;

/// A `gh` on PATH that answers every issue as closed as completed.
fn install_resolved_tracker(home: &std::path::Path) -> EnvVarGuard {
    let bin = home.join("resolved-gh-bin");
    std::fs::create_dir_all(&bin).unwrap();
    homeboy_test_support::write_executable(
        bin.join("gh"),
        r#"#!/bin/sh
if [ "$1 $2" = "issue view" ]; then
  echo '{"state":"CLOSED","stateReason":"COMPLETED"}'; exit 0
fi
exit 1
"#,
        0o755,
    )
    .unwrap();
    EnvVarGuard::set(
        "PATH",
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    )
}

fn git(path: &std::path::Path, args: &[&str]) -> String {
    homeboy_test_support::git::output(path, args)
        .trim()
        .to_string()
}

/// A candidate worktree whose change an operator already landed on origin's
/// `main` as a separate (squash) commit.
fn candidate_landed_on_base(home: &std::path::Path) -> (std::path::PathBuf, String, String) {
    let origin = home.join("landed-origin.git");
    let work = home.join("landed-work");
    let operator = home.join("landed-operator");
    std::fs::create_dir_all(&work).unwrap();
    git(
        home,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.name", "Test"],
        vec!["config", "user.email", "test@example.test"],
        vec!["remote", "add", "origin", origin.to_str().unwrap()],
    ] {
        git(&work, &args);
    }
    std::fs::write(work.join("lib.rs"), "pub fn base() {}\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "base"]);
    git(&work, &["push", "-q", "origin", "main"]);
    let base = git(&work, &["rev-parse", "HEAD"]);
    std::fs::write(work.join("lib.rs"), "pub fn fixed() {}\n").unwrap();
    git(&work, &["commit", "-qam", "candidate"]);
    let candidate = git(&work, &["rev-parse", "HEAD"]);

    git(
        home,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            operator.to_str().unwrap(),
        ],
    );
    git(&operator, &["config", "user.name", "Operator"]);
    git(
        &operator,
        &["config", "user.email", "operator@example.test"],
    );
    std::fs::write(operator.join("lib.rs"), "pub fn fixed() {}\n").unwrap();
    std::fs::write(operator.join("NOTES.md"), "unrelated\n").unwrap();
    git(&operator, &["add", "."]);
    git(&operator, &["commit", "-qm", "land the fix by hand (#1)"]);
    git(&operator, &["push", "-q", "origin", "main"]);
    (work, base, candidate)
}

/// Run a two-attempt Cook whose first attempt's candidate failed its gate.
fn cook_red_candidate(
    cook_id: &str,
    configure: impl FnOnce(&mut CookRequest, &mut AgentTaskPromotionReport),
) -> (AgentTaskRunResult<AgentTaskCookReport>, usize) {
    let run_id = format!("{cook_id}-attempt-1");
    let dispatches = Arc::new(AtomicUsize::new(0));
    let dispatcher = Arc::new(RecordingDetachedAttemptDispatcher {
        dispatches: Arc::clone(&dispatches),
    });
    let mut failed = None;
    let (options, _) = seed_moving_base_attempt_with(cook_id, &run_id, |options| {
        options.provider_transport.attempt_dispatcher = Some(dispatcher);
        options.retry_policy.max_attempts = 2;
        let mut promotion = promotion(&run_id);
        promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
        promotion.deterministic_gates[0].status =
            crate::agent_task_gate::AgentTaskGateStatus::Failed;
        promotion.deterministic_gates[0].exit_code = 1;
        configure(options, &mut promotion);
        failed = Some(promotion);
    });
    let failed = failed.unwrap();
    agent_task_lifecycle::record_promotion(&run_id, serde_json::to_value(&failed).unwrap())
        .unwrap();
    let report = run_cook(CookContext {
        side_effects: Some(CookSideEffects::for_test(
            move |_, _, _| Ok(failed.clone()),
            |_, _, _, _| panic!("a resolved task never publishes"),
        )),
        ..CookContext::new(options, Arc::new(UnusedExecutor))
    })
    .expect("Cook reports");
    (report, dispatches.load(Ordering::SeqCst))
}

fn assert_superseded(
    cook_id: &str,
    report: &AgentTaskRunResult<AgentTaskCookReport>,
    dispatches: usize,
    evidence: &str,
) {
    assert_eq!(report.value.status, CookStatus::Superseded, "{report:#?}");
    assert_eq!(report.exit_code, 0, "{report:#?}");
    assert_eq!(dispatches, 0, "no further attempt is admitted");
    assert_eq!(load_recipe(cook_id).unwrap().attempts.len(), 1);
    let reason = report.value.stop_reason.as_deref().unwrap();
    assert!(
        reason.starts_with("task resolved outside Homeboy"),
        "{reason}"
    );
    let record = test_lifecycle_store()
        .read_record(&format!("{cook_id}-attempt-1"))
        .unwrap();
    let outcome = serde_json::to_value(record.terminal_outcome()).unwrap();
    assert_eq!(outcome["kind"], "resolved_externally", "{outcome}");
    assert!(
        outcome["reason"].as_str().unwrap().contains(evidence),
        "{outcome}"
    );
    // Status reads the new state and why; nothing is left to recover, so no
    // failure is announced.
    let state = agent_task_lifecycle::CookRunState::of(&record);
    assert_eq!(state.status.as_str(), "superseded");
    assert_eq!(state.phase, agent_task_lifecycle::CookRunPhase::Succeeded);
    let summary = crate::agent_task_service::cook_summary::cook_summary_with_attempts(&record, &[]);
    assert!(
        summary
            .why_no_pr
            .as_deref()
            .is_some_and(|why| why.contains("resolved outside Homeboy")),
        "{summary:?}"
    );
}

#[test]
fn closed_tracker_between_attempts_supersedes_instead_of_retrying() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let _gh = install_resolved_tracker(home.path());
        let cook_id = "cook-tracker-resolved";
        let (report, dispatches) = cook_red_candidate(cook_id, |options, _| {
            options.workspace.source_refs =
                vec!["https://github.com/example/fixture/issues/7".to_string()];
        });
        assert_superseded(
            cook_id,
            &report,
            dispatches,
            "https://github.com/example/fixture/issues/7 is closed as completed or merged",
        );
    });
}

#[test]
fn candidate_already_on_base_supersedes_instead_of_retrying() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let (work, base, candidate) = candidate_landed_on_base(home.path());
        let cook_id = "cook-candidate-landed";
        let (report, dispatches) = cook_red_candidate(cook_id, |options, promotion| {
            options.finalization.base = "main".to_string();
            let path = work.display().to_string();
            promotion.target.path = Some(path.clone());
            promotion.provenance["worktree_path"] = serde_json::json!(path);
            promotion.changed_files = vec!["lib.rs".to_string()];
            promotion.candidate = Some(crate::agent_task::AgentTaskCandidate {
                base_sha: base.clone(),
                candidate_sha: candidate.clone(),
                tree_sha: git(&work, &["rev-parse", "HEAD^{tree}"]),
            });
            promotion.verified_base.as_mut().unwrap().sha = base.clone();
        });
        assert_superseded(
            cook_id,
            &report,
            dispatches,
            &format!("candidate {candidate} is already contained in main"),
        );
    });
}
