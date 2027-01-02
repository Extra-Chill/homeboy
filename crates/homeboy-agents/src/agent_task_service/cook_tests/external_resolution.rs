//! #20209: a Cook whose task was resolved outside it — its tracker closed or
//! merged, or its candidate already on base — ends `superseded` with the
//! evidence instead of admitting another attempt or reporting a failure.
use super::*;
use homeboy_core::test_support::EnvVarGuard;

/// A `gh` on PATH that answers every issue as closed as completed.
fn install_resolved_tracker(home: &std::path::Path) -> EnvVarGuard {
    install_tracker(home, r#"{"state":"CLOSED","stateReason":"COMPLETED"}"#)
}

/// A `gh` on PATH that answers every issue view with `issue`.
fn install_tracker(home: &std::path::Path, issue: &str) -> EnvVarGuard {
    let bin = home.join("resolved-gh-bin");
    std::fs::create_dir_all(&bin).unwrap();
    homeboy_test_support::write_executable(
        bin.join("gh"),
        &format!(
            r#"#!/bin/sh
if [ "$1 $2" = "issue view" ]; then
  echo '{issue}'; exit 0
fi
exit 1
"#
        ),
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
            "https://github.com/example/fixture/issues/7 is closed as completed, merged, or closed without merging",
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
                excluded_dependency_paths: 0,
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

/// #20302: a green Cook whose finalization re-verifies on a target that
/// already contains the candidate settles `superseded`, naming the containing
/// tip, instead of failing publication and paging.
#[test]
fn finalization_on_a_target_containing_the_candidate_supersedes_without_an_alert() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let marker = install_recording_transport(home.path());
        let (work, base, candidate) = candidate_landed_on_base(home.path());
        git(&work, &["fetch", "-q", "origin"]);
        let tip = git(&work, &["rev-parse", "origin/main"]);
        let cook_id = "cook-finalization-target-contains";
        let run_id = format!("{cook_id}-attempt-1");
        let (options, mut applied) = seed_moving_base_attempt_with(cook_id, &run_id, |options| {
            options.finalization.base = "main".to_string();
        });
        let path = work.display().to_string();
        applied.target.path = Some(path.clone());
        applied.changed_files = vec!["lib.rs".to_string()];
        applied.candidate = Some(crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: base.clone(),
            candidate_sha: candidate.clone(),
            tree_sha: git(&work, &["rev-parse", "HEAD^{tree}"]),
        });
        applied.verified_base.as_mut().unwrap().sha = base;
        agent_task_lifecycle::record_promotion(&run_id, serde_json::to_value(&applied).unwrap())
            .unwrap();

        let promoted = applied.clone();
        let report = run_cook(CookContext {
            side_effects: Some(CookSideEffects::for_test(
                move |_, _, _| Ok(promoted.clone()),
                move |store, _, _, promotion| {
                    // Finalization reconciles with the moved target tip.
                    let mut finalization = commit_message_finalization_options("fix");
                    finalization.path.clone_from(&path);
                    let target = crate::agent_task_finalization::PublicationTarget {
                        kind: crate::agent_task_finalization::PublicationTargetKind::BaseBranch,
                        branch: "main".to_string(),
                        live_sha: Some(tip.clone()),
                        behind_by: None,
                        ahead: None,
                    };
                    let gated = promotion.candidate.clone().unwrap();
                    let connection =
                        RealAgentTaskPrFinalizationBackend.publication_connection(&path, false)?;
                    let verdict = RealAgentTaskPrFinalizationBackend.reconcile_with_target(
                        &connection,
                        &finalization,
                        &target,
                        &gated,
                        &gated.base_sha,
                        &candidate,
                        Some(promotion),
                        store,
                    )?;
                    Err(verdict
                        .refusal(&target, &candidate, &finalization.run_id)
                        .expect("the target already contains the candidate"))
                },
            )),
            ..CookContext::new(options, Arc::new(UnusedExecutor))
        })
        .expect("Cook reports");

        assert_superseded(
            cook_id,
            &report,
            0,
            &format!(
                "candidate {} is already contained in main at {}",
                applied.candidate.as_ref().unwrap().candidate_sha,
                git(&work, &["rev-parse", "origin/main"]),
            ),
        );
        let notifications = std::fs::read_to_string(&marker).unwrap_or_default();
        assert!(
            !notifications.contains("needs attention"),
            "{notifications}"
        );
    });
}

/// #20363: a workflow member refused at admission, before any attempt exists,
/// settles superseded for each refusal; any other refusal records nothing.
#[test]
fn a_cook_refused_for_an_ended_pull_request_settles_superseded() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let url = "https://github.com/example/fixture/pull/42";
        for (cook_id, state) in [
            ("cook-refused-merged", "MERGED"),
            ("cook-refused-closed", "CLOSED"),
        ] {
            let refusal =
                crate::agent_task_service::closed_cook_pull_request(url, state, None).unwrap();
            crate::agent_task_service::supersede_refused_cook(cook_id, &refusal).unwrap();
            let record = test_lifecycle_store().read_record(cook_id).unwrap();
            let status = agent_task_lifecycle::CookRunState::of(&record).status;
            assert_eq!(status.as_str(), "superseded", "{state}");
            let outcome = serde_json::to_value(record.terminal_outcome()).unwrap();
            assert_eq!(outcome["kind"], "resolved_externally", "{outcome}");
            assert_eq!(outcome["reason"], refusal.message, "{outcome}");
            let settled = crate::agent_task_service::cook_step::workflow_cook_outcome(cook_id);
            assert!(
                matches!(&settled, homeboy_core::daemon::workflow_job::WorkflowRunOutcome::Settled { outcome, .. } if outcome == "succeeded"),
                "{state}: {settled:?}"
            );
        }
        let other = Error::validation_invalid_argument("base", "unresolvable", None, None);
        crate::agent_task_service::supersede_refused_cook("cook-refused-other", &other).unwrap();
        assert!(!test_lifecycle_store()
            .record_exists("cook-refused-other")
            .unwrap());
    });
}

/// #20239: how a terminal continuation resumes the Cook.
#[derive(Debug, Clone, Copy)]
enum ContinuationEntry {
    /// The Cook's worktree is still in place.
    Resume,
    /// Routine cleanup removed the Cook's worktree after its PR merged.
    MissingWorkspace,
}

/// A notification transport that records every event it is handed.
fn install_recording_transport(home: &std::path::Path) -> std::path::PathBuf {
    let marker = home.join("notifications");
    let script = format!(
        "{{ echo \"$*\"; cat; echo; }} >> '{}'; printf '{{\"status\":\"delivered\"}}'",
        marker.display()
    );
    let mut manifest: homeboy_extension_contract::ExtensionManifest =
        serde_json::from_value(serde_json::json!({
            "name": "Test transport",
            "version": "1.0.0",
            "notification_transports": [{
                "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                "id": "test.cook",
                "command": ["sh", "-c", script],
            }]
        }))
        .unwrap();
    manifest.id = "cook-notify-test".to_string();
    homeboy_core::config::save(&manifest).unwrap();
    let mut config = homeboy_core::defaults::load_config();
    config.notifications.default_transport = Some("test.cook".to_string());
    homeboy_core::defaults::save_config(&config).unwrap();
    marker
}

/// A terminal continuation first asks whether the Cook's task was resolved
/// outside it. A resolved task settles `superseded` without an alert whether
/// or not its workspace survived; an unresolved one resumes as before, and a
/// missing workspace still fails and pages.
#[test]
fn terminal_continuation_settles_a_resolved_task_as_superseded_without_an_alert() {
    use super::candidate_continuation::{
        accepted_detached_dispatcher, continue_terminal, with_own_green_gates,
    };
    use ContinuationEntry::*;

    for (entry, resolved, expected_status, alerts) in [
        (Resume, true, "superseded", false),
        (Resume, false, "draft_published", false),
        (MissingWorkspace, true, "superseded", false),
        (MissingWorkspace, false, "durable_failure", true),
    ] {
        with_own_green_gates(|options, target| {
            let case = format!("{entry:?} resolved={resolved}");
            let scratch = tempfile::tempdir().unwrap();
            let marker = install_recording_transport(scratch.path());
            let _gh = install_tracker(
                scratch.path(),
                if resolved {
                    r#"{"state":"CLOSED","stateReason":"COMPLETED"}"#
                } else {
                    r#"{"state":"OPEN","stateReason":null}"#
                },
            );
            let (cook_id, run_id) = (&options.identity.cook_id, &options.identity.initial_run_id);
            let recipes = CookRecipeStore::from_current_data_root().unwrap();
            let mut recipe = recipes.load_recipe(cook_id).unwrap();
            recipe.source_refs = vec!["https://github.com/example/fixture/issues/7".to_string()];
            recipes.persist_recipe(&recipe).unwrap();
            if matches!(entry, MissingWorkspace) {
                std::fs::remove_dir_all(&target).unwrap();
            }
            recipes
                .enqueue_terminal_continuation(cook_id, run_id)
                .unwrap();
            let mut backend = CaptureBackend {
                hydrate_run_id: Some(run_id.clone()),
                ..Default::default()
            };
            let _ = crate::agent_task_service::run_terminal_cook_continuation(
                &recipes,
                cook_id,
                run_id,
                &accepted_detached_dispatcher,
                |cook_id, run_id| {
                    continue_terminal(cook_id, run_id, &mut backend)
                        .map(|result| (result.exit_code, result.value.disposition, None))
                },
                Value::Null,
                Value::Null,
            );

            let record = test_lifecycle_store().read_record(run_id).unwrap();
            let state = agent_task_lifecycle::CookRunState::of(&record);
            assert_eq!(state.status.as_str(), expected_status, "{case}: {state:?}");
            if resolved {
                assert_eq!(backend.create_count, 0, "{case}: nothing is published");
                let outcome = serde_json::to_value(record.terminal_outcome()).unwrap();
                assert_eq!(outcome["kind"], "resolved_externally", "{case}: {outcome}");
            }
            let notifications = std::fs::read_to_string(&marker).unwrap_or_default();
            assert_eq!(
                notifications.contains("needs attention"),
                alerts,
                "{case}: {notifications}"
            );
        });
    }
}
