//! Candidate-only recovery regressions: real Git, durable records, no patch list.
use super::*;

fn make_multi_attempt(
    options: &CookRequest,
    promotion: &AgentTaskPromotionReport,
    target: &std::path::Path,
    green: bool,
    attempt: u32,
) -> (CookRequest, AgentTaskPromotionReport) {
    let recipes = CookRecipeStore::from_current_data_root().unwrap();
    let store = test_lifecycle_store();
    let original = &options.identity.initial_run_id;
    let mut options = options.clone();
    let base = original.split("-attempt-").next().unwrap();
    options.identity.initial_run_id = format!("{base}-attempt-{attempt}");
    let run = &options.identity.initial_run_id;
    recipes
        .record_recipe_attempt(
            &options.identity.cook_id,
            attempt,
            run,
            &options.identity.initial_plan,
        )
        .unwrap();
    submit_plan_in_test_store(&store, &options.identity.initial_plan, Some(run)).unwrap();
    store
        .record_cook_attempt(&options.identity.cook_id, attempt, run)
        .unwrap();
    let aggregate = store.read_aggregate(original).unwrap();
    store
        .record_run_aggregate(run, &options.identity.initial_plan, &aggregate)
        .unwrap();
    let executions = store
        .read_record(original)
        .unwrap()
        .provider_executions()
        .to_vec();
    store
        .rewrite_record_for_test(run, |record| {
            *record.provider_executions_for_test() = executions;
        })
        .unwrap();
    let mut promotion = promotion.clone();
    promotion.source.run_id = Some(run.clone());
    let sha = promotion.provenance["candidate_commit"]["candidate_sha"]
        .as_str()
        .unwrap();
    homeboy_test_support::git::output(
        target,
        &["update-ref", &format!("refs/homeboy/candidates/{run}"), sha],
    );
    promotion
        .provenance
        .as_object_mut()
        .unwrap()
        .remove("replacement_gate_proof");
    promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
    promotion.deterministic_gates[0].status = crate::agent_task_gate::AgentTaskGateStatus::Failed;
    promotion.deterministic_gates[0].exit_code = 1;
    promotion.normalize_gate_outcome();
    store
        .record_promotion(run, serde_json::to_value(&promotion).unwrap())
        .unwrap();
    let promotion = if green {
        regate_with_gates(
            run,
            VerifyGateOptions {
                verify: vec!["test \"$(cat tracked.txt)\" = promoted".into()],
                ..Default::default()
            },
            "operator authorizes candidate-only replacement",
        )
        .unwrap()
    } else {
        promotion
    };
    assert!(aggregate.outcomes[0].artifacts.is_empty());
    assert!(aggregate.outcomes[0].candidate.is_some());
    assert_eq!(
        aggregate.outcomes[0].status,
        crate::agent_task::AgentTaskOutcomeStatus::CandidateRecoverable
    );
    (options, promotion)
}

pub(super) struct PublishCandidate(pub(super) std::sync::Mutex<CaptureBackend>);
impl crate::agent_task_service::CookRecoveryPerformer for PublishCandidate {
    fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
        panic!("must publish")
    }
    fn retry(&self, _: &str) -> Result<(Value, i32)> {
        panic!("must not retry")
    }
    fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
        panic!("must not reconcile")
    }
    fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
        panic!("must not adopt")
    }
    fn publish(
        &self,
        run: &str,
        _: &crate::agent_task_service::CookPublishRequest,
        preflight: bool,
    ) -> Result<(Value, i32)> {
        assert!(!preflight);
        let value = test_publish_with_review_inputs(
            run,
            &Default::default(),
            false,
            &mut *self.0.lock().unwrap(),
        )?;
        Ok((value, 0))
    }
}

#[test]
fn multi_attempt_candidate_recoverable_recover_publishes_candidate_sha() {
    with_corrected_gate_failure(false, |options, target| {
        let promotion = persisted_promotion_for_attempt(&options.identity.initial_run_id)
            .unwrap()
            .unwrap();
        let (superseded, promotion) = make_multi_attempt(&options, &promotion, &target, false, 2);
        let (options, promotion) = make_multi_attempt(&superseded, &promotion, &target, true, 3);
        // Every attempt of a Cook projects the Cook's one step, a superseded
        // attempt included: its status names `recover <cook>`.
        let plan =
            crate::agent_task_service::plan_cook_recovery(&options.identity.cook_id).unwrap();
        for run in [
            &superseded.identity.initial_run_id,
            &options.identity.initial_run_id,
        ] {
            let projected = crate::orchestration::project_record(
                &agent_task_lifecycle::exact_record(run).unwrap(),
                None,
                None,
            )
            .unwrap()
            .recovery
            .unwrap();
            assert_eq!(
                projected.step,
                plan.step.action_name().unwrap_or("none"),
                "{run}"
            );
        }
        let sha = promotion.provenance["candidate_commit"]["candidate_sha"]
            .as_str()
            .unwrap();
        assert_eq!(
            homeboy_test_support::git::output(
                &target,
                &[
                    "rev-parse",
                    &format!(
                        "refs/homeboy/candidates/{}",
                        options.identity.initial_run_id
                    )
                ]
            ),
            sha
        );
        assert!(promotion
            .deterministic_gates
            .iter()
            .all(|gate| gate.exit_code == 0));
        let origin = publication_origin(&target);
        let performer = PublishCandidate(std::sync::Mutex::new(CaptureBackend {
            hydrate_run_id: Some(options.identity.initial_run_id.clone()),
            commit_real: true,
            push_real: true,
            ..Default::default()
        }));
        let (report, exit) = crate::agent_task_service::recover_cook(
            &options.identity.cook_id,
            Default::default(),
            &performer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );
        assert_eq!(report.result.unwrap()["status"], "draft_published");
        let backend = performer.0.lock().unwrap();
        assert!(backend.created);
        assert!(backend.draft, "passing gates do not verify a repro");
        assert!(backend.body.contains("Pi"), "{}", backend.body);
        assert_published_candidate(&target, origin.path(), &backend, &promotion);
    });
}

pub(super) fn publication_origin(target: &Path) -> tempfile::TempDir {
    let origin = tempfile::tempdir().unwrap();
    homeboy_core::git::run_git_trimmed(origin.path(), &["init", "--bare", "-b", "main"]).unwrap();
    homeboy_core::git::run_git_trimmed(
        target,
        &[
            "remote",
            "set-url",
            "origin",
            origin.path().to_str().unwrap(),
        ],
    )
    .unwrap();
    homeboy_core::git::run_git_trimmed(target, &["push", "origin", "main", "fix/8058"]).unwrap();
    origin
}

pub(super) fn assert_published_candidate(
    target: &Path,
    origin: &Path,
    backend: &CaptureBackend,
    promotion: &AgentTaskPromotionReport,
) {
    let published =
        homeboy_core::git::run_git_trimmed(origin, &["rev-parse", "refs/heads/fix/8058"]).unwrap();
    assert_eq!(backend.pushed_sha.as_deref(), Some(published.as_str()));
    assert_eq!(
        homeboy_core::git::run_git_trimmed(
            target,
            &["rev-parse", &format!("{published}^{{tree}}")]
        )
        .unwrap(),
        promotion.candidate.as_ref().unwrap().tree_sha
    );
    assert_eq!(
        homeboy_core::git::run_git_trimmed(target, &["rev-parse", &format!("{published}^")])
            .unwrap(),
        promotion.verified_base.as_ref().unwrap().sha
    );
}

#[test]
fn publication_failure_recover_publishes_same_candidate_without_provider_execution() {
    with_own_green_gates(|options, target| {
        let run = &options.identity.initial_run_id;
        let promotion = persisted_promotion_for_attempt(run).unwrap().unwrap();
        let sha = promotion.provenance["candidate_commit"]["candidate_sha"]
            .as_str()
            .unwrap()
            .to_string();
        let before_head = homeboy_test_support::git::output(&target, &["rev-parse", "HEAD"]);
        let before_runtime = test_lifecycle_store()
            .read_record(run)
            .unwrap()
            .provider_runtime();
        let mut failed = CaptureBackend {
            hydrate_run_id: Some(run.clone()),
            commit_error: true,
            ..Default::default()
        };
        test_publish_with_review_inputs(run, &Default::default(), false, &mut failed)
            .expect_err("injected publication failure");
        assert!(!failed.created);
        // Model a retained amendment written before publication normalized it.
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
        recipe.gate_policy["amendments"] = serde_json::json!([{
            "recorded_at": "2026-12-21T00:00:00Z",
            "reason": "Replace the check.\n\n- Keep `<!-- marker -->` intact.",
            "old_commands": [INVALID_GATE],
            "new_commands": ["test \"$(cat tracked.txt)\" = promoted"],
        }]);
        recipes.persist_recipe(&recipe).unwrap();
        let performer = PublishCandidate(std::sync::Mutex::new(CaptureBackend {
            hydrate_run_id: Some(run.clone()),
            committed_sha: Some(sha.clone()),
            ..Default::default()
        }));
        let (report, exit) =
            crate::agent_task_service::recover_cook(run, Default::default(), &performer).unwrap();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );
        let backend = performer.0.lock().unwrap();
        assert!(backend.created);
        assert!(
            backend
                .body
                .contains("Replace the check. - Keep `&lt;!-- marker -->` intact."),
            "{}",
            backend.body
        );
        assert_eq!(
            homeboy_test_support::git::output(&target, &["rev-parse", "HEAD"]),
            before_head
        );
        let after = persisted_promotion_for_attempt(run).unwrap().unwrap();
        assert_eq!(after.provenance["candidate_commit"]["candidate_sha"], sha);
        assert_eq!(
            serde_json::to_value(
                test_lifecycle_store()
                    .read_record(run)
                    .unwrap()
                    .provider_runtime()
            )
            .unwrap(),
            serde_json::to_value(before_runtime).unwrap()
        );
    });
}

#[test]
fn multi_attempt_substantive_adopt_uses_terminal_execution_lineage() {
    with_corrected_gate_failure(false, |options, target| {
        let promotion = persisted_promotion_for_attempt(&options.identity.initial_run_id)
            .unwrap()
            .unwrap();
        let (options, promotion) = make_multi_attempt(&options, &promotion, &target, true, 2);
        let sha = promotion.provenance["candidate_commit"]["candidate_sha"]
            .as_str()
            .unwrap();
        // The candidate commit, not destination HEAD or any patch evidence.
        assert_ne!(
            homeboy_test_support::git::output(&target, &["rev-parse", "HEAD"]),
            sha
        );
        let mut backend = CaptureBackend {
            hydrate_run_id: Some(options.identity.initial_run_id.clone()),
            committed_sha: Some(sha.to_string()),
            ..Default::default()
        };
        let result = adopt_cook_candidate(
            &options.identity.cook_id,
            sha,
            AgentTaskCandidateAdoptionOptions {
                executor: Some(Arc::new(UnusedExecutor)),
                backend: Some(&mut backend),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(result.exit_code, 0, "{result:#?}");
        assert_eq!(result.value.status.as_str(), "draft_published");
        assert!(backend.created);
        assert!(backend.draft, "candidate adoption does not verify a repro");
        assert!(backend.body.contains("Pi"), "{}", backend.body);
        let stored = persisted_promotion_for_attempt(&options.identity.initial_run_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.provenance["candidate_commit"]["candidate_sha"], sha);
        assert!(stored.provenance.get("cook_follow_up").is_none());
    });
}

#[test]
fn adoption_supersedes_deferred_and_pending_status_with_passing_candidate_proof() {
    for status in [
        AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
        AgentTaskPromotionStatus::VerificationPending,
    ] {
        with_corrected_gate_candidate(|options, _, mut promotion| {
            let sha = promotion.provenance["candidate_commit"]["candidate_sha"]
                .as_str()
                .unwrap()
                .to_string();
            // A status alone must never fabricate a passing verdict.
            let mut unverified = promotion.clone();
            unverified.status = status;
            unverified.deterministic_gates.clear();
            unverified.normalize_gate_outcome();
            assert_eq!(unverified.status, status);
            let mut deferred = promotion.clone();
            deferred.status =
                AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable);
            deferred.deterministic_gates[0].status =
                crate::agent_task_gate::AgentTaskGateStatus::Deferred;
            deferred.normalize_gate_outcome();
            assert_eq!(
                deferred.status,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
            );

            promotion.status = status;
            test_lifecycle_store()
                .record_promotion(
                    &options.identity.initial_run_id,
                    serde_json::to_value(&promotion).unwrap(),
                )
                .unwrap();
            let mut backend = CaptureBackend {
                hydrate_run_id: Some(options.identity.initial_run_id.clone()),
                ..Default::default()
            };
            let result = adopt_cook_candidate(
                &options.identity.cook_id,
                &sha,
                AgentTaskCandidateAdoptionOptions {
                    executor: Some(Arc::new(UnusedExecutor)),
                    backend: Some(&mut backend),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(result.exit_code, 0, "{result:#?}");
            assert_eq!(result.value.status.as_str(), "draft_published");
            assert!(backend.created);
            assert!(
                backend.draft,
                "passing candidate proof is not a verified repro"
            );
            assert_eq!(
                result.value.attempts[0].promotion.as_ref().unwrap().status,
                AgentTaskPromotionStatus::Applied
            );
        });
    }
}

#[test]
fn replacement_gates_recover_attaches_proof_to_candidate_sha_without_artifacts() {
    with_corrected_gate_failure(false, |options, target| {
        let promotion = persisted_promotion_for_attempt(&options.identity.initial_run_id)
            .unwrap()
            .unwrap();
        let (options, promotion) = make_multi_attempt(&options, &promotion, &target, false, 2);
        let candidate = promotion.provenance["candidate_commit"].clone();
        let (report, exit) = crate::agent_task_service::recover_cook(
            &options.identity.cook_id,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                regate_inputs: crate::agent_task_service::CookRegateInputs {
                    gates: Some(VerifyGateOptions {
                        verify: vec!["test \"$(cat tracked.txt)\" = promoted".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );
        let stored = persisted_promotion_for_attempt(&options.identity.initial_run_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.provenance["candidate_commit"], candidate);
        assert!(stored.provenance.get("replacement_gate_proof").is_some());
        assert_eq!(stored.deterministic_gates[0].exit_code, 0);
    });
}

/// The candidate's own continuation gates, green and bound to its
/// fingerprint, with no operator replacement proof. The provider runtime
/// failed but recorded its concrete model.
pub(super) fn with_own_green_gates(test: impl FnOnce(CookRequest, std::path::PathBuf)) {
    with_corrected_gate_failure(false, |options, target| {
        let store = test_lifecycle_store();
        let run_id = &options.identity.initial_run_id;
        let mut own = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        let candidate = own.candidate.as_ref().unwrap();
        let checkout = serde_json::json!({
            "schema": "homeboy/agent-task-gate-candidate-checkout/v1",
            "commit": candidate.candidate_sha,
            "tree": candidate.tree_sha,
        });
        let mut gate = crate::agent_task_gate::run_gate_command(
            &target,
            0,
            "test \"$(cat tracked.txt)\" = promoted",
        )
        .unwrap();
        gate.candidate_checkout = Some(serde_json::from_value(checkout.clone()).unwrap());
        own.provenance["candidate_checkout"] = checkout;
        own.deterministic_gates = vec![gate];
        own.normalize_gate_outcome();
        assert_eq!(own.status, AgentTaskPromotionStatus::Applied);
        store
            .record_promotion(run_id, serde_json::to_value(&own).unwrap())
            .unwrap();
        let record = store.read_record(run_id).unwrap();
        assert_eq!(
            record.lifecycle.execution.state,
            RunExecutionState::CandidateRecoverable
        );
        assert_eq!(
            record.provider_runtime()[0].state,
            ProviderRuntimeState::Failed
        );
        test(options, target);
    });
}

pub(super) fn continue_terminal(
    cook_id: &str,
    run_id: &str,
    backend: &mut CaptureBackend,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    let recipe_store = CookRecipeStore::from_current_data_root().unwrap();
    let lifecycle_store = test_lifecycle_store();
    let runtime = CookRuntime::with_finalizer(
        Arc::new(UnusedExecutor),
        &recipe_store,
        &lifecycle_store,
        |store, options, run_id, promotion| {
            publish_cook_candidate(
                run_id,
                CookPublication::Automatic(options, promotion),
                backend,
                CookStores {
                    recipe: &recipe_store,
                    lifecycle: store,
                },
            )
        },
        &noop_cook_progress_observer,
    );
    CookService::advance(
        cook_id,
        run_id,
        &accepted_detached_dispatcher,
        runtime.replay_keeping_recorded_transport(),
    )
}

#[test]
fn a_timed_out_attempt_finished_by_the_continuation_worker_reports_the_timeout() {
    assert_claimed_attempt_failure(
        crate::agent_task::AgentTaskOutcomeStatus::Timeout,
        "provider exceeded timeout_ms=50",
    );
}

#[test]
fn a_failed_attempt_finished_by_the_continuation_worker_reports_its_own_failure() {
    assert_claimed_attempt_failure(
        crate::agent_task::AgentTaskOutcomeStatus::Failed,
        "provider exited without a result",
    );
}

fn assert_claimed_attempt_failure(status: crate::agent_task::AgentTaskOutcomeStatus, cause: &str) {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook = "cook-continuation-provider-failure";
        let mut options = batch_cook_options(cook, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook}-attempt-1");
        options.retry_policy.max_attempts = 2;
        let plan = &mut options.identity.initial_plan;
        plan.options.timeout_ms = Some(50);
        plan.tasks[0].limits.timeout_ms = Some(50);
        plan.options.execution_budget = AgentTaskExecutionBudget::new(2, 1, 0);
        let run = &options.identity.initial_run_id;
        persist_initial_recipe(&options).unwrap();
        crate::agent_task_service::materialize_initial_cook_attempt(&options).unwrap();
        let plan = &options.identity.initial_plan;
        let mut aggregate = review_form_aggregate(plan);
        let outcome = &mut aggregate.outcomes[0];
        outcome.status = status;
        outcome.summary = Some(cause.into());
        agent_task_lifecycle::record_run_aggregate(run, plan, &aggregate).unwrap();
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        recipes.enqueue_terminal_continuation(cook, run).unwrap();
        let claim = recipes.claim_continuation_for(cook, run).unwrap().unwrap();
        let store = test_lifecycle_store();
        assert_eq!(
            agent_task_lifecycle::CookRunState::of(&store.read_record(run).unwrap()).phase,
            agent_task_lifecycle::CookRunPhase::Continuing
        );
        let mut report = None;
        let exit = recipes
            .consume_claimed_with_dispatcher(claim, &accepted_detached_dispatcher, |cook, run| {
                let result = continue_terminal(cook, run, &mut CaptureBackend::default())?;
                let exit = (result.exit_code, result.value.disposition);
                report = Some(result.value);
                Ok(exit)
            })
            .unwrap();
        assert_eq!(exit, 1);
        let report = report.unwrap();
        assert_eq!(report.status, CookStatus::ProviderFailure, "{report:?}");
        let reason = report.stop_reason.as_deref().unwrap();
        assert!(reason.contains(cause), "{reason}");
        assert!(store
            .read_record(run)
            .unwrap()
            .controller_failure()
            .is_none());
        let planned = crate::agent_task_service::plan_cook_recovery(cook)
            .unwrap()
            .step;
        if status == crate::agent_task::AgentTaskOutcomeStatus::Timeout {
            assert_eq!(
                report.terminal_failure_classification.as_deref(),
                Some("provider_timeout")
            );
            assert!(planned.is_none(), "{planned:?}");
            assert_eq!(
                report.failure_context.unwrap().recovery_step,
                Some(planned.clone())
            );
            assert!(
                planned
                    .next_action("homeboy", run)
                    .command
                    .ends_with("--timeout-ms 100"),
                "{planned:?}"
            );
            let performer = PublishCandidate(Default::default());
            let (preflight, exit) = crate::agent_task_service::recover_cook(
                run,
                crate::agent_task_service::CookRecoveryRequest {
                    preflight: true,
                    overrides: crate::agent_task_service::CookRecoveryOverrides {
                        timeout_ms: Some(100),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &performer,
            )
            .unwrap();
            assert_eq!(exit, 0, "{preflight:?}");
            assert_eq!(recipes.load_recipe(cook).unwrap().attempts.len(), 1);
        }
    });
}

pub(super) fn accepted_detached_dispatcher(
    _: &Value,
) -> Result<Option<Arc<dyn AgentTaskCookAttemptDispatcher>>> {
    Ok(Some(Arc::new(AcceptedDetachedAttemptDispatcher)))
}

#[test]
fn live_continuation_is_visible_and_recovery_leaves_its_claim_untouched() {
    with_own_green_gates(|options, _| {
        let (cook, run) = (&options.identity.cook_id, &options.identity.initial_run_id);
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        recipes.enqueue_terminal_continuation(cook, run).unwrap();
        let pending = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(
            pending.step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );
        let _claim = recipes.claim_continuation_for(cook, run).unwrap().unwrap();
        let store = test_lifecycle_store();
        let before = store.read_record(run).unwrap();
        let status = crate::orchestration::run_from_current_environment(cook).unwrap();
        assert_eq!(
            status.state,
            homeboy_control_plane_contract::ControlPlaneState::Running
        );
        assert_eq!(status.phase.as_deref(), Some("continuing"));
        assert_eq!(status.owner.unwrap().id, std::process::id().to_string());
        let performer = PublishCandidate(std::sync::Mutex::new(CaptureBackend::default()));
        let (report, exit) =
            crate::agent_task_service::recover_cook(cook, Default::default(), &performer).unwrap();
        assert_eq!(exit, 0);
        assert!(report.step.is_none());
        assert_eq!(
            report.result.unwrap()["next_action"],
            format!("homeboy agent-task status {cook} --watch")
        );
        let after = store.read_record(run).unwrap();
        assert_eq!(before.cook_continuation(), after.cook_continuation());
        assert_eq!(before.cook_delivery(), after.cook_delivery());
        assert!(!performer.0.lock().unwrap().created);
    });
}

/// #19676: a live continuation owner that stopped recording progress reads as
/// gating, diagnoses as stalled, and recover fences it so the abandoned
/// claim's continuation resumes from the gated candidate.
#[test]
fn stalled_continuation_owner_is_fenced_so_recovery_takes_it_over() {
    with_own_green_gates(|options, _| {
        let (cook, run) = (&options.identity.cook_id, &options.identity.initial_run_id);
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        recipes.enqueue_terminal_continuation(cook, run).unwrap();
        let _claim = recipes.claim_continuation_for(cook, run).unwrap().unwrap();
        let store = test_lifecycle_store();
        agent_task_lifecycle::record_promotion_gate_start_in_store(
            &store,
            run,
            "npm test",
            agent_task_lifecycle::PromotionGatePosition {
                ordinal: Some(2),
                total: 3,
            },
        )
        .unwrap();
        let mut stale_owner = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let silent_since = (chrono::Utc::now() - chrono::Duration::minutes(20)).to_rfc3339();
        agent_task_lifecycle::rewrite_record_for_test(run, |record| {
            let mut continuation = record.cook_continuation().cloned().unwrap();
            if let Some(agent_task_lifecycle::CookContinuationStage::Claimed {
                owner_pid, ..
            }) = continuation.work.as_mut().map(|work| &mut work.stage)
            {
                *owner_pid = stale_owner.id();
            }
            record.set_cook_continuation_for_test(Some(continuation));
            let progress = record
                .promotion_progress_mut(&agent_task_lifecycle::SealedWrite::for_test())
                .unwrap();
            progress.updated_at = Some(silent_since.clone());
            progress.phase_started_at = Some(silent_since.clone());
            record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
                agent_task_lifecycle::RunOwnerRole::Promotion,
                stale_owner.id(),
                None,
            ));
        })
        .unwrap();

        let status = crate::orchestration::run_from_current_environment(cook).unwrap();
        assert_eq!(status.phase.as_deref(), Some("gating"));
        let progress = status.progress.unwrap_or_default();
        assert!(progress.contains("gate 2/3 npm test"), "{progress}");
        assert!(progress.contains("stalled"), "{progress}");

        let fenced = agent_task_lifecycle::fence_stalled_cook_continuation_in_store(&store, run)
            .unwrap()
            .expect("stalled continuation fenced");
        assert_eq!(
            fenced.reason,
            agent_task_lifecycle::CookStallReason::NoProgress
        );
        // The fence may already have reaped its child.
        let _ = stale_owner.wait();

        let record = store.read_record(run).unwrap();
        let progress = record.promotion_progress().unwrap();
        assert!(!progress.active);
        assert_eq!(
            progress
                .detail
                .as_deref()
                .map(|detail| detail.starts_with(&format!(
                    "stalled continuation owner fenced by recover: {}",
                    fenced.message
                ))),
            Some(true),
            "{progress:?}"
        );
        assert!(crate::agent_task_service::cook_recipe::abandoned_cook_continuation(&record));
        assert_eq!(
            crate::agent_task_service::plan_cook_recovery(cook)
                .unwrap()
                .step,
            CookRecoveryStep::Continue { rearm: false }
        );
    });
}

/// #20227: the continuation deadline is enforced, not advisory. The daemon
/// sweep fences a live owner whose pass outlived its execution deadline and
/// settles the Cook recoverable with a `deadline_exceeded` failure that keeps
/// the candidate and names the one `recover` command, which rearms it.
#[test]
fn live_owner_past_the_continuation_deadline_is_fenced_and_settles_recoverable() {
    with_own_green_gates(|options, _| {
        let (cook, run) = (&options.identity.cook_id, &options.identity.initial_run_id);
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        recipes.enqueue_terminal_continuation(cook, run).unwrap();
        let _claim = recipes.claim_continuation_for(cook, run).unwrap().unwrap();
        let store = test_lifecycle_store();
        agent_task_lifecycle::record_promotion_gate_start_in_store(
            &store,
            run,
            "npm test",
            agent_task_lifecycle::PromotionGatePosition {
                ordinal: Some(1),
                total: 1,
            },
        )
        .unwrap();
        let mut live_owner = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let started = (chrono::Utc::now()
            - chrono::Duration::seconds(
                agent_task_lifecycle::DEFAULT_COOK_CONTINUATION_DEADLINE_SECONDS as i64 + 600,
            ))
        .to_rfc3339();
        agent_task_lifecycle::rewrite_record_for_test(run, |record| {
            let mut continuation = record.cook_continuation().cloned().unwrap();
            if let Some(agent_task_lifecycle::CookContinuationStage::Claimed {
                owner_pid, ..
            }) = continuation.work.as_mut().map(|work| &mut work.stage)
            {
                *owner_pid = live_owner.id();
            }
            record.set_cook_continuation_for_test(Some(continuation));
            // Still making progress: only the deadline is exceeded.
            record
                .promotion_progress_mut(&agent_task_lifecycle::SealedWrite::for_test())
                .unwrap()
                .started_at = Some(started.clone());
            record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
                agent_task_lifecycle::RunOwnerRole::Promotion,
                live_owner.id(),
                None,
            ));
        })
        .unwrap();
        let before = store.read_record(run).unwrap();
        assert!(before.candidate().is_some());
        let verdict = agent_task_lifecycle::cook_continuation_stall(&before).expect("verdict");
        assert_eq!(
            verdict.reason,
            agent_task_lifecycle::CookStallReason::DeadlineExceeded
        );

        crate::agent_task_service::reconcile::enforce_cook_continuation_deadlines(&store).unwrap();
        // The fence may already have reaped its child.
        let _ = live_owner.wait();

        let record = store.read_record(run).unwrap();
        assert_eq!(record.candidate(), before.candidate(), "candidate retained");
        assert!(!record.promotion_progress().unwrap().active);
        let failure = &record.controller_failure().unwrap().diagnostic;
        assert_eq!(failure["error_code"], "deadline_exceeded", "{failure}");
        assert_eq!(failure["next_action"], verdict.next_action.as_str());
        assert_eq!(failure["candidate_retained"], true);
        assert!(matches!(
            record.cook_continuation_work().map(|work| &work.stage),
            Some(agent_task_lifecycle::CookContinuationStage::Failed { diagnostic })
                if diagnostic.starts_with("deadline_exceeded: ")
        ));
        assert!(agent_task_lifecycle::cook_continuation_stall(&record).is_none());
        // Recover resumes delivery of the retained, gated candidate.
        let step = crate::agent_task_service::plan_cook_recovery(cook)
            .unwrap()
            .step;
        assert!(
            matches!(
                step,
                CookRecoveryStep::Publish | CookRecoveryStep::Continue { .. }
            ),
            "{step:?}"
        );
        // Enforcement is idempotent: a settled Cook has no deadline left.
        assert!(
            agent_task_lifecycle::enforce_cook_continuation_deadline_in_store(&store, run)
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn terminal_continuation_reverifies_same_tree_without_regating() {
    with_own_green_gates(|options, target| {
        let (cook, run) = (&options.identity.cook_id, &options.identity.initial_run_id);
        let store = test_lifecycle_store();
        let history = || {
            store
                .read_record(run)
                .unwrap()
                .cook_delivery()
                .artifacts()
                .promotions
                .clone()
        };
        let before = history();
        let candidate = persisted_promotion_for_attempt(run)
            .unwrap()
            .unwrap()
            .candidate
            .unwrap();
        let git = |args: &[&str]| homeboy_test_support::git::output(&target, args);
        let base_tree = git(&["rev-parse", &format!("{}^{{tree}}", candidate.base_sha)]);
        let live = git(&[
            "commit-tree",
            &base_tree,
            "-p",
            &candidate.base_sha,
            "-m",
            "empty target advance",
        ]);
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        recipes.enqueue_terminal_continuation(cook, run).unwrap();
        let claim = recipes.claim_continuation_for(cook, run).unwrap().unwrap();
        let mut backend = CaptureBackend {
            hydrate_run_id: Some(run.clone()),
            committed_sha: Some(candidate.candidate_sha.clone()),
            live_base: Some(live.clone()),
            ..Default::default()
        };
        let exit = crate::agent_task_gate::execution_start::with_fresh_dispatch_guard(
            Some(Error::invalid_argument(
                "gate",
                "unexpected fresh gate dispatch",
            )),
            || {
                recipes.consume_claimed_with_dispatcher(
                    claim,
                    &accepted_detached_dispatcher,
                    |cook, run| {
                        continue_terminal(cook, run, &mut backend)
                            .map(|result| (result.exit_code, result.value.disposition))
                    },
                )
            },
        )
        .unwrap();
        assert_eq!(exit, 0);
        assert_eq!(backend.create_count, 1);
        let pushed = backend.pushed_sha.as_deref().unwrap();
        assert_eq!(git(&["rev-parse", &format!("{pushed}^")]), live);
        assert_eq!(
            git(&["rev-parse", &format!("{pushed}^{{tree}}")]),
            candidate.tree_sha
        );
        assert_eq!(history(), before);
        assert!(recipes.claim_continuation_for(cook, run).unwrap().is_none());
    });
}

/// #16441: a refused publication is deterministic, so a terminal continuation
/// whose green, bound gates cannot publish ends there, naming the refusal,
/// instead of scheduling another generation that re-runs the same gates.
#[test]
fn refused_publication_ends_the_terminal_continuation_without_regating() {
    with_own_green_gates(|options, _| {
        let (cook_id, run_id) = (&options.identity.cook_id, &options.identity.initial_run_id);
        let store = test_lifecycle_store();
        // A recoverable candidate without its producing runtime's recovery
        // proof cannot publish.
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.tasks.clear();
            record.provider_handles_for_test().clear();
            record.provider_executions_for_test().clear();
        })
        .unwrap();
        let promotions = || {
            store
                .read_record(run_id)
                .unwrap()
                .cook_delivery()
                .artifacts()
                .promotions
                .clone()
        };
        let before = promotions();
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        recipes
            .enqueue_terminal_continuation(cook_id, run_id)
            .unwrap();
        let claim = recipes
            .claim_continuation_for(cook_id, run_id)
            .unwrap()
            .unwrap();
        let mut backend = CaptureBackend {
            hydrate_run_id: Some(run_id.clone()),
            ..Default::default()
        };
        let exit = recipes
            .consume_claimed_with_dispatcher(
                claim,
                &accepted_detached_dispatcher,
                |cook_id, run_id| {
                    continue_terminal(cook_id, run_id, &mut backend)
                        .map(|result| (result.exit_code, result.value.disposition))
                },
            )
            .unwrap();

        assert_eq!(exit, 1);
        assert_eq!(backend.create_count, 0);
        let record = store.read_record(run_id).unwrap();
        let continuation = record.cook_continuation_work().unwrap();
        assert_eq!(continuation.generation, 0, "{continuation:?}");
        let agent_task_lifecycle::CookContinuationStage::Failed { diagnostic } =
            &continuation.stage
        else {
            panic!("{continuation:?}");
        };
        assert!(
            diagnostic.starts_with("publish_refused: ")
                && diagnostic.contains("publication refused:"),
            "{diagnostic}"
        );
        let blocker = record
            .cook_delivery()
            .delivery()
            .and_then(|delivery| delivery.blocker)
            .unwrap();
        assert_eq!(
            blocker.code,
            crate::agent_task_service::CookDeliveryBlockerCode::PublishRefused
        );
        // No gate ran again, and nothing is left to claim.
        assert_eq!(promotions(), before);
        assert!(recipes
            .claim_continuation_for(cook_id, run_id)
            .unwrap()
            .is_none());
    });
}

/// #17494: one stopped-Cook state per case, each read back through the public
/// recovery entry points. Every state names exactly one step that makes
/// progress, and performing it changes durable state rather than reporting a
/// no-op.
#[derive(Clone, Copy, Debug)]
enum WedgedCook {
    /// The candidate is applied but a Lab gate deferred.
    DeferredGateBeforePublish,
    /// A deferred-gate candidate that was published anyway: the receipt is
    /// the delivery, whatever gate status the attempt last recorded.
    PublishedAfterDeferredGate,
    /// A provider liveness timeout left the attempt candidate-recoverable
    /// before any terminal continuation was scheduled.
    ContinuationNotScheduled,
    /// A terminal Cook whose driver exited still claims its destination.
    WedgedTerminalDriver,
}

/// Admits the continuation step and, standing in for the daemon's
/// execution-step adapter, continues by claiming the continuation the
/// admitted step prepared, as the CLI handler does; every other step is
/// refused.
struct ClaimingContinuation;
impl ClaimingContinuation {
    fn execute_admitted_continuation(&self, run: &str) -> Result<(Value, i32)> {
        crate::agent_task_service::prepare_admitted_recovery_continuation(run)?;
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let cook = recipes
            .load_recipe_for_attempt(run, None)
            .unwrap()
            .unwrap()
            .cook_id;
        let claimed = recipes
            .claim_continuation_for(&cook, run)
            .unwrap()
            .is_some();
        Ok((
            serde_json::json!({ "claimed": claimed }),
            i32::from(!claimed),
        ))
    }
}
impl crate::agent_task_service::CookRecoveryPerformer for ClaimingContinuation {
    fn admit_step(
        &self,
        report: &crate::agent_task_service::CookRecoveryReport,
        overrides: &crate::agent_task_service::CookRecoveryOverrides,
    ) -> Result<Option<Value>> {
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Continue { rearm: false }
        );
        assert!(overrides.is_empty());
        Ok(Some(serde_json::json!({ "status": "admitted" })))
    }
    fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
        panic!("recovery performs, it does not preflight")
    }
    fn retry(&self, _: &str) -> Result<(Value, i32)> {
        panic!("must not retry")
    }
    fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
        panic!("must not reconcile")
    }
    fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
        panic!("must not adopt")
    }
    fn publish(
        &self,
        run: &str,
        _: &crate::agent_task_service::CookPublishRequest,
        _: bool,
    ) -> Result<(Value, i32)> {
        panic!("publication of {run} is refused in this state; it is not a next step")
    }
}

fn wedge(case: WedgedCook, options: &CookRequest) {
    let run = &options.identity.initial_run_id;
    let store = test_lifecycle_store();
    match case {
        WedgedCook::PublishedAfterDeferredGate => {
            wedge(WedgedCook::DeferredGateBeforePublish, options);
            agent_task_lifecycle::rewrite_record_for_test(run, |record| {
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/finalization",
                    serde_json::json!({
                        "status": "review_ready",
                        "pr_url": "https://example.test/pr/7",
                    }),
                );
            })
            .unwrap();
        }
        WedgedCook::DeferredGateBeforePublish => {
            let mut promotion = persisted_promotion_for_attempt(run).unwrap().unwrap();
            promotion.status =
                AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable);
            promotion.deterministic_gates[0].status =
                crate::agent_task_gate::AgentTaskGateStatus::Deferred;
            promotion.deterministic_gates[0].exit_code = 0;
            promotion.normalize_gate_outcome();
            store
                .record_promotion(run, serde_json::to_value(&promotion).unwrap())
                .unwrap();
        }
        WedgedCook::ContinuationNotScheduled => {
            agent_task_lifecycle::rewrite_record_for_test(run, |record| {
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotion",
                    Value::Null,
                );
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotions",
                    serde_json::json!([]),
                );
                record.set_cook_continuation_for_test(None);
            })
            .unwrap();
        }
        WedgedCook::WedgedTerminalDriver => {}
    }
}

#[test]
fn every_wedged_cook_state_has_one_progressing_recovery_step() {
    use crate::agent_task_service::CookRecoveryStep;
    for case in [
        WedgedCook::DeferredGateBeforePublish,
        WedgedCook::PublishedAfterDeferredGate,
        WedgedCook::ContinuationNotScheduled,
        WedgedCook::WedgedTerminalDriver,
    ] {
        // Only the terminal driver's candidate was verified; every other
        // state replaces or erases the recorded gate verdict.
        let fixture = |test: &dyn Fn(CookRequest)| match case {
            WedgedCook::WedgedTerminalDriver => with_own_green_gates(|options, _| test(options)),
            _ => with_corrected_gate_failure(false, |options, _| test(options)),
        };
        fixture(&|options| {
            wedge(case, &options);
            let cook = &options.identity.cook_id;
            let run = &options.identity.initial_run_id;
            let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
            // Status, diagnose and the Cook verdict read this projection: it
            // names exactly the step `recover` performs, or none.
            let projected = crate::orchestration::project_record(
                &agent_task_lifecycle::exact_record(run).unwrap(),
                None,
                None,
            )
            .unwrap()
            .recovery
            .expect("every Cook projects its recovery step");
            assert_eq!(
                projected.step,
                plan.step.action_name().unwrap_or("none"),
                "{case:?}: {plan:?}"
            );
            assert_eq!(
                projected.command.contains("agent-task recover"),
                !plan.step.is_none() && plan.step.action_name() != Some("adopt"),
                "{case:?}: {projected:?}"
            );
            match case {
                WedgedCook::PublishedAfterDeferredGate => {
                    assert!(plan.step.is_none(), "{case:?}: {plan:?}");
                    assert!(
                        format!("{:?}", plan.step).contains("https://example.test/pr/7"),
                        "{plan:?}"
                    );
                }
                WedgedCook::DeferredGateBeforePublish => {
                    // The recipe's own gates re-run before anything publishes.
                    assert_eq!(plan.status, "gate_environment_unavailable", "{case:?}");
                    assert_eq!(plan.step, CookRecoveryStep::Regate, "{case:?}");
                    // The operator alternative is admitted for the same state.
                    let (report, exit) = crate::agent_task_service::recover_cook(
                        cook,
                        crate::agent_task_service::CookRecoveryRequest {
                            regate: true,
                            regate_inputs: crate::agent_task_service::CookRegateInputs {
                                gates: Some(VerifyGateOptions {
                                    verify: vec!["test \"$(cat tracked.txt)\" = promoted".into()],
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                        &ReplacementOnlyRecoveryPerformer,
                    )
                    .unwrap();
                    assert_eq!(exit, 0, "{case:?}: {report:#?}");
                    let stored = persisted_promotion_for_attempt(run).unwrap().unwrap();
                    assert!(stored.finalization_eligible(), "{case:?}");
                    // The verified candidate publishes in the same recovery (#17691).
                    let result = report.result.unwrap();
                    assert_eq!(result["status"], "review_ready", "{case:?}: {result:#}");
                }
                WedgedCook::ContinuationNotScheduled => {
                    assert_eq!(
                        plan.step,
                        CookRecoveryStep::Continue { rearm: false },
                        "{case:?}: {plan:?}"
                    );
                    let (report, exit) = crate::agent_task_service::recover_cook(
                        cook,
                        Default::default(),
                        &ClaimingContinuation,
                    )
                    .unwrap();
                    assert_eq!(exit, 0, "{case:?}: {report:#?}");
                    assert_eq!(report.status, "admitted", "{case:?}");
                    let (result, exit) = ClaimingContinuation
                        .execute_admitted_continuation(&report.run_id)
                        .unwrap();
                    assert_eq!(exit, 0, "{case:?}: {result:#}");
                    assert_eq!(result["claimed"], true, "{case:?}");
                }
                WedgedCook::WedgedTerminalDriver => {
                    // Liveness is the kernel driver lock, observed from another
                    // controller. While a driver holds it, recovery names no
                    // step (as diagnose reports a running Cook); once it exits,
                    // the same Cook names its progressing step again.
                    let recipes = CookRecipeStore::from_current_data_root().unwrap();
                    let (held, release) = std::sync::mpsc::channel();
                    let (done, wait) = std::sync::mpsc::channel::<()>();
                    let driver = std::thread::spawn({
                        let recipes = recipes.clone();
                        let cook = cook.clone();
                        move || {
                            let _guard = recipes.try_acquire_cook_driver(&cook).unwrap().unwrap();
                            held.send(()).unwrap();
                            wait.recv().unwrap();
                        }
                    });
                    release.recv().unwrap();
                    let live = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
                    assert!(live.step.is_none(), "{case:?}: {live:?}");
                    done.send(()).unwrap();
                    driver.join().unwrap();
                    assert!(recipes.foreign_cook_driver(cook).unwrap().is_none());
                    let released = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
                    assert_eq!(released.step, plan.step, "{case:?}");
                    assert!(!released.step.is_none(), "{case:?}: {released:?}");
                }
            }
        });
    }
}

/// #17508: recovery step selection and the publication guard apply one
/// passing verdict to an applied candidate's gates. A gate the base also
/// fails does not verify the candidate (#19943), so like a real failure it
/// selects a regate, never publication; a green gate set publishes.
#[test]
fn applied_candidate_gate_verdicts_select_a_completing_recovery_step() {
    use crate::agent_task_gate::{
        AgentTaskGateFailureClassification, AgentTaskGateFailureEvidence, AgentTaskGateStatus,
    };
    use crate::agent_task_service::CookRecoveryStep;
    with_own_green_gates(|options, target| {
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let own = persisted_promotion_for_attempt(run).unwrap().unwrap();
        // Record the verified gate plus a second one with the given verdict.
        let record_second = |second: AgentTaskGateStatus| {
            let mut promotion = own.clone();
            let mut gate = promotion.deterministic_gates[0].clone();
            gate.id = format!("{}-second", gate.id);
            gate.status = second;
            if second != AgentTaskGateStatus::Succeeded {
                gate.exit_code = 1;
                gate.failure_evidence = Some(AgentTaskGateFailureEvidence {
                    classification: AgentTaskGateFailureClassification::CandidateCode,
                    summary: "second gate failed".to_string(),
                    command: gate.command.join(" "),
                    exit_code: 1,
                    stdout_tail: String::new(),
                    stderr_tail: String::new(),
                    failed_tests: Vec::new(),
                    agent_feedback: String::new(),
                    diagnostics: Vec::new(),
                });
            }
            promotion.deterministic_gates.push(gate);
            promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
            promotion.normalize_gate_outcome();
            test_lifecycle_store()
                .record_promotion(run, serde_json::to_value(&promotion).unwrap())
                .unwrap();
            promotion
        };

        // A failed or baseline-red gate never selects publication; a regate
        // with operator gates is admitted for it.
        record_second(AgentTaskGateStatus::Failed);
        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_ne!(plan.step, CookRecoveryStep::Publish, "failed: {plan:?}");
        let (report, exit) = crate::agent_task_service::recover_cook(
            cook,
            crate::agent_task_service::CookRecoveryRequest {
                preflight: true,
                regate: true,
                regate_inputs: crate::agent_task_service::CookRegateInputs {
                    gates: Some(VerifyGateOptions {
                        verify: vec!["test \"$(cat tracked.txt)\" = promoted".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "failed: {report:#?}");
        assert_eq!(report.step, CookRecoveryStep::Regate, "failed");

        let promotion = record_second(AgentTaskGateStatus::Succeeded);
        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(plan.step, CookRecoveryStep::Publish, "green: {plan:?}");
        let origin = publication_origin(&target);
        let performer = PublishCandidate(std::sync::Mutex::new(CaptureBackend {
            hydrate_run_id: Some(run.clone()),
            commit_real: true,
            push_real: true,
            ..Default::default()
        }));
        let (report, exit) =
            crate::agent_task_service::recover_cook(cook, Default::default(), &performer).unwrap();
        assert_eq!(exit, 0, "green: {report:#?}");
        assert_eq!(report.step, CookRecoveryStep::Publish);
        assert_eq!(report.result.unwrap()["status"], "draft_published");
        let backend = performer.0.lock().unwrap();
        assert!(backend.created);
        assert!(backend.draft, "no verified repro");
        assert_published_candidate(&target, origin.path(), &backend, &promotion);
        // Every gate's verdict stays recorded as evidence.
        let stored = persisted_promotion_for_attempt(run).unwrap().unwrap();
        assert_eq!(
            stored.deterministic_gates[1].status,
            AgentTaskGateStatus::Succeeded
        );
    });
}

fn cancel_candidate_continuation(cook: &str, run: &str) {
    let recipes = CookRecipeStore::from_current_data_root().unwrap();
    recipes.enqueue_terminal_continuation(cook, run).unwrap();
    let store = test_lifecycle_store();
    agent_task_lifecycle::cancel_run_in_store(&store, cook, None).unwrap();
    let status = crate::orchestration::run_exact_from_current_environment(run).unwrap();
    assert_eq!(
        status.blocker.unwrap().code.as_deref(),
        Some("cook_continuation_cancelled")
    );
}

#[test]
fn a_recovered_cancelled_cook_reports_its_new_result() {
    use crate::agent_task_service::{recover_cook, CookRecoveryStep};

    with_own_green_gates(|options, target| {
        let (cook, run) = (&options.identity.cook_id, &options.identity.initial_run_id);
        let _origin = publication_origin(&target);
        cancel_candidate_continuation(cook, run);
        let performer = PublishCandidate(std::sync::Mutex::new(CaptureBackend {
            hydrate_run_id: Some(run.clone()),
            commit_real: true,
            push_real: true,
            ..Default::default()
        }));
        let (report, exit) = recover_cook(cook, Default::default(), &performer).unwrap();
        assert_eq!(report.step, CookRecoveryStep::Publish);
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(report.result.unwrap()["status"], "draft_published");
        let status = crate::orchestration::run_exact_from_current_environment(run).unwrap();
        assert_eq!(status.publication.unwrap().state, "draft_published");
        assert!(status.blocker.is_none(), "{:?}", status.blocker);
        let store = test_lifecycle_store();
        super::super::finish_cook_terminal(&store, cook).unwrap();
        // The normal terminal path attempts delivery even without a transport.
        assert!(
            agent_task_lifecycle::cook_terminal_notification_outcome(cook)
                .unwrap()
                .is_some()
        );
    });

    with_corrected_gate_failure(false, |options, _| {
        use crate::agent_task_service::{CookRecoveryRequest, CookRegateInputs};

        let (cook, run) = (&options.identity.cook_id, &options.identity.initial_run_id);
        cancel_candidate_continuation(cook, run);
        let request = CookRecoveryRequest {
            regate: true,
            regate_inputs: CookRegateInputs {
                gates: Some(VerifyGateOptions {
                    verify: vec!["test \"$(cat tracked.txt)\" = base".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let store = test_lifecycle_store();
        let operation =
            crate::agent_task_service::cook_promotion::replacement_gate_operation_key(run);
        let agent_task_lifecycle::ClaimOutcome::Acquired(lease) = store
            .claim_cook_operation(run, &operation, std::time::Duration::from_secs(60))
            .unwrap()
        else {
            panic!("fixture must hold the replacement gate lease");
        };
        let (report, exit) =
            recover_cook(cook, request.clone(), &ReplacementOnlyRecoveryPerformer).unwrap();
        assert_eq!(exit, 1, "{report:#?}");
        assert!(store
            .read_record(run)
            .unwrap()
            .cook_continuation_cancellation()
            .is_some());

        lease
            .fail(serde_json::json!({"code": "fixture_lease_released"}))
            .unwrap();
        let (report, exit) =
            recover_cook(cook, request, &ReplacementOnlyRecoveryPerformer).unwrap();
        assert_eq!(report.step, CookRecoveryStep::Regate);
        assert_eq!(exit, 1, "{report:#?}");
        assert_eq!(
            report.failure.unwrap()["code"],
            "agent_task.regate_gates_not_passing"
        );
        let status = crate::orchestration::run_exact_from_current_environment(run).unwrap();
        let blocker = status.blocker.unwrap();
        assert_ne!(blocker.code.as_deref(), Some("cook_continuation_cancelled"));
        assert!(blocker.message.contains("gate"), "{blocker:?}");
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        assert!(!recipes
            .rearm_verified_terminal_continuation(cook, run)
            .unwrap());
    });
}

/// Retries the way the retry handler does when nothing can be reserved: it
/// reports `retry_not_scheduled` and leaves durable state unchanged.
struct UnscheduledRetry(std::sync::atomic::AtomicUsize);
impl crate::agent_task_service::CookRecoveryPerformer for UnscheduledRetry {
    fn retry(&self, run: &str) -> Result<(Value, i32)> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok((
            serde_json::json!({ "latest_run_id": run, "status": "retry_not_scheduled" }),
            0,
        ))
    }
    fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
        panic!("recovery performs, it does not preflight")
    }
    fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
        panic!("must not reconcile")
    }
    fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
        panic!("must not adopt")
    }
}

/// #17650: a step that left its durable state unchanged is not performed
/// again. The next `recover`, its preflight and the status planner all name
/// the same typed `blocked` step and its blocker; `--replace --reason` performs it once
/// more after the operator resolved the blocker.
#[test]
fn cook_recovery_blocks_a_repeated_non_progressing_step_on_every_surface() {
    use crate::agent_task_service::{CookRecoveryRequest, CookRecoveryStep};
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-recover-no-progress", 3);
        let cook = &options.identity.cook_id;
        let performer = UnscheduledRetry(Default::default());
        let performed = || performer.0.load(std::sync::atomic::Ordering::SeqCst);

        let (first, _) =
            crate::agent_task_service::recover_cook(cook, Default::default(), &performer).unwrap();
        assert_eq!(
            first.step,
            CookRecoveryStep::Retry {
                replaces_checkpoint: false
            },
            "{first:#?}"
        );
        assert_eq!(performed(), 1);

        let (second, exit) =
            crate::agent_task_service::recover_cook(cook, Default::default(), &performer).unwrap();
        assert_eq!(exit, 1, "{second:#?}");
        let CookRecoveryStep::Blocked {
            repeated, blocker, ..
        } = &second.step
        else {
            panic!("a repeated non-progressing step must be blocked: {second:#?}");
        };
        assert_eq!(repeated, "retry");
        assert!(blocker.contains("retry_not_scheduled"), "{blocker}");
        assert_eq!(
            second.failure.as_ref().unwrap()["code"],
            "agent_task.recover_blocked"
        );
        assert_eq!(performed(), 1, "the blocked step is not performed again");

        let (preflight, _) = crate::agent_task_service::recover_cook(
            cook,
            CookRecoveryRequest {
                preflight: true,
                ..Default::default()
            },
            &performer,
        )
        .unwrap();
        assert_eq!(preflight.step, second.step);
        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        let context =
            crate::agent_task_service::cook_failure_context(cook, Some(&plan.run_id), &plan.status)
                .unwrap();
        assert_eq!(context.recovery_step, Some(second.step.clone()));

        // A refreshed runner is a new environment: plain `recover` performs
        // the step again (#17873).
        let session = homeboy_core::paths::runner_sessions_dir()
            .unwrap()
            .join("lab/controller-fixture.json");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(
            &session,
            r#"{"runner_id":"lab","homeboy_build_identity":"homeboy 9.9.9+refreshed","connected_at":"2026-11-11T00:00:00Z"}"#,
        )
        .unwrap();
        let (refreshed, _) =
            crate::agent_task_service::recover_cook(cook, Default::default(), &performer).unwrap();
        assert_eq!(
            refreshed.step,
            CookRecoveryStep::Retry {
                replaces_checkpoint: false
            },
            "{refreshed:#?}"
        );
        assert_eq!(performed(), 2);

        let (unblocked, _) = crate::agent_task_service::recover_cook(
            cook,
            CookRecoveryRequest {
                unblock: true,
                ..Default::default()
            },
            &performer,
        )
        .unwrap();
        assert_eq!(
            unblocked.step,
            CookRecoveryStep::Retry {
                replaces_checkpoint: false
            }
        );
        assert_eq!(performed(), 3);
    });
}

/// A retry whose control-plane action lost its own effect lease before any
/// provider work ran.
struct LeaseConflictRetry(std::sync::atomic::AtomicUsize);

impl crate::agent_task_service::CookRecoveryPerformer for LeaseConflictRetry {
    fn retry(&self, _: &str) -> Result<(Value, i32)> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(homeboy_core::Error::validation_invalid_argument(
            "action",
            "Invalid argument 'lease_fence': control-plane effect lease is stale or terminal",
            None,
            None,
        ))
    }
    fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
        panic!("recovery performs, it does not preflight")
    }
    fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
        panic!("must not reconcile")
    }
    fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
        panic!("must not adopt")
    }
}

/// #19556: a step that failed on its own action's lease conflict leaves the
/// Cook recoverable. The next `recover` performs the step again instead of
/// reporting it as a repeated, non-progressing failure.
#[test]
fn cook_recovery_retries_a_step_that_failed_on_a_lease_conflict() {
    use crate::agent_task_service::CookRecoveryStep;
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-recover-lease-conflict", 3);
        let cook = &options.identity.cook_id;
        let performer = LeaseConflictRetry(Default::default());
        for attempt in 1..=2 {
            let (report, exit) =
                crate::agent_task_service::recover_cook(cook, Default::default(), &performer)
                    .unwrap();
            assert_eq!(exit, 1, "{report:#?}");
            assert_eq!(
                report.step,
                CookRecoveryStep::Retry {
                    replaces_checkpoint: false
                },
                "{report:#?}"
            );
            assert_eq!(
                performer.0.load(std::sync::atomic::Ordering::SeqCst),
                attempt
            );
        }
        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(
            plan.step,
            CookRecoveryStep::Retry {
                replaces_checkpoint: false
            },
            "{plan:#?}"
        );
    });
}

/// A second gate Homeboy added to the declared verify gate, whose failure
/// carries `status` and the given evidence.
fn push_added_gate(
    promotion: &mut AgentTaskPromotionReport,
    status: crate::agent_task_gate::AgentTaskGateStatus,
    setup: Vec<crate::agent_task_gate::AgentTaskGateSetupEvidence>,
) {
    use crate::agent_task_gate::{
        AgentTaskGateFailureClassification, AgentTaskGateFailureEvidence,
    };
    let mut gate = promotion.deterministic_gates[0].clone();
    gate.id = "gate-2".to_string();
    gate.status = status;
    gate.exit_code = 1;
    gate.setup = setup;
    gate.failure_evidence = Some(AgentTaskGateFailureEvidence {
        classification: AgentTaskGateFailureClassification::CandidateCode,
        summary: "added gate failed during setup".to_string(),
        command: gate.command.join(" "),
        exit_code: 1,
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        failed_tests: Vec::new(),
        agent_feedback: String::new(),
        diagnostics: Vec::new(),
    });
    promotion.deterministic_gates.push(gate);
    promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
}

/// A gate whose `promotion.gate_setup` step stalled (`composer
/// install stopped making progress`) never reached a verdict. It classifies as
/// `gate_environment_unavailable` and recovery re-runs the gates instead of
/// counting a required-gate failure or publishing over it.
#[test]
fn cook_recovery_classifies_stalled_gate_setup_as_gate_environment_unavailable() {
    use crate::agent_task_gate::AgentTaskGateStatus;
    use crate::agent_task_service::CookRecoveryStep;
    use homeboy_core::deps::{DependencyHydrationStatus, DependencyHydrationTermination};
    with_own_green_gates(|options, _| {
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let mut promotion = persisted_promotion_for_attempt(run).unwrap().unwrap();
        let stall = homeboy_core::deps::DependencyHydrationOutcome {
            schema: "homeboy/dependency-hydration-outcome/v1".to_string(),
            workspace: "destination_gate_workspace".to_string(),
            package_root: ".".to_string(),
            provider_id: "composer".to_string(),
            command: vec!["sh".into(), "-c".into(), "composer install".into()],
            cwd: "/workspace".to_string(),
            reason: "no_progress".to_string(),
            download_cache: Default::default(),
            download_auth: Default::default(),
            install_attempts: 1,
            output_cache: None,
            termination: DependencyHydrationTermination::NoProgress,
            status: DependencyHydrationStatus::Failed,
            exit_code: None,
            stdout: "Downloading phpstan/phpstan (2.3.0)".to_string(),
            stderr: String::new(),
            missing_outputs: Vec::new(),
        };
        push_added_gate(&mut promotion, AgentTaskGateStatus::Failed, vec![stall]);
        assert!(!promotion.finalization_eligible());
        test_lifecycle_store()
            .record_promotion(run, serde_json::to_value(&promotion).unwrap())
            .unwrap();

        let stored = persisted_promotion_for_attempt(run).unwrap().unwrap();
        assert_eq!(
            stored.deterministic_gates[1].status,
            AgentTaskGateStatus::Unavailable
        );
        assert!(stored.deterministic_gates[1].failure_evidence.is_none());
        assert_eq!(
            stored.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        );
        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(plan.step, CookRecoveryStep::Regate, "{plan:?}");
    });
}

#[path = "candidate_continuation/pre_apply.rs"]
mod pre_apply;

/// #21251: the push landed but no PR was opened. `recover` opens the one PR
/// for the commit this Cook pushed, and only for it: a head anyone else moved
/// or whose owner is unproven is refused and left as it is.
#[test]
fn recover_after_a_push_without_a_pr_publishes_only_the_cooks_own_commit() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum After {
        Nothing,
        /// The process died between the push and the next durable write.
        PublisherDied,
        BaseAdvanced,
        BaseContainsIt,
        SomeonePushedOnTop,
        SomeoneRewroteTheHead,
        PushRecordLost,
    }
    use After::*;
    for (after, refusal) in [
        (Nothing, None),
        (PublisherDied, None),
        (BaseAdvanced, None),
        (BaseContainsIt, Some("already contains the Cook changes")),
        (SomeonePushedOnTop, Some("no record of pushing")),
        (SomeoneRewroteTheHead, Some("no longer contains")),
        (PushRecordLost, Some("no record of pushing")),
    ] {
        with_own_green_gates(|options, target| {
            let run = &options.identity.initial_run_id;
            let origin = publication_origin(&target);
            let remote =
                |args: &[&str]| homeboy_core::git::run_git_trimmed(origin.path(), args).unwrap();
            let head = "refs/heads/fix/8058";
            remote(&["update-ref", "-d", head]);
            let backend = |fails: bool| CaptureBackend {
                hydrate_run_id: Some(run.clone()),
                commit_real: true,
                push_real: true,
                lost_after_push: fails && after == PublisherDied,
                create_error: fails,
                ..Default::default()
            };
            let mut failed = backend(true);
            test_publish_with_review_inputs(run, &Default::default(), false, &mut failed)
                .expect_err("no PR was opened");
            let pushed = failed.pushed_sha.clone().unwrap();
            assert_eq!(remote(&["rev-parse", head]), pushed);

            let commit_on = |parent: Option<&str>| {
                let tree = format!("{}^{{tree}}", parent.unwrap_or("main"));
                let mut args = vec!["-c", "user.name=Other", "-c", "user.email=o@example.com"];
                args.extend(["commit-tree", &tree, "-m", "someone else"]);
                args.extend(parent.iter().flat_map(|parent| ["-p", *parent]));
                remote(&args)
            };
            match after {
                Nothing | PublisherDied => {}
                BaseAdvanced => {
                    remote(&["update-ref", "refs/heads/main", &commit_on(Some("main"))]);
                }
                BaseContainsIt => {
                    remote(&["update-ref", "refs/heads/main", &pushed]);
                }
                SomeonePushedOnTop => {
                    remote(&["update-ref", head, &commit_on(Some(&pushed))]);
                }
                SomeoneRewroteTheHead => {
                    remote(&["update-ref", head, &commit_on(None)]);
                }
                PushRecordLost => {
                    test_lifecycle_store()
                        .rewrite_record_for_test(run, |record| {
                            let delivery = record.cook_delivery_for_test();
                            assert!(delivery.artifacts_mut().push.take().is_some());
                        })
                        .unwrap();
                }
            }
            let live = remote(&["rev-parse", head]);

            let performer = PublishCandidate(std::sync::Mutex::new(backend(false)));
            let (report, exit) = crate::agent_task_service::recover_cook(
                &options.identity.cook_id,
                Default::default(),
                &performer,
            )
            .unwrap();
            let backend = performer.0.lock().unwrap();
            assert_eq!(remote(&["rev-parse", head]), live, "{after:?}");
            if let Some(refusal) = refusal {
                assert_ne!(exit, 0, "{after:?}");
                assert_eq!(backend.create_count, 0, "{after:?}");
                let failure = report.failure.unwrap().to_string();
                assert!(failure.contains(refusal), "{after:?}: {failure}");
                return;
            }
            assert_eq!(exit, 0, "{after:?}: {report:#?}");
            assert_eq!(backend.create_count, 1, "{after:?}");
            // The receipt replaces the push record as the one owner proof.
            let record = test_lifecycle_store().read_record(run).unwrap();
            assert!(record.cook_delivery().artifacts().push.is_none());
            assert_eq!(
                crate::agent_task_service::cook_recovery::published_head_sha(&record),
                Some(pushed)
            );
        });
    }
}
