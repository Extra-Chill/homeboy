use super::*;
use serde_json::json;

struct RearmCandidate(CookRequest);
impl RearmCandidate {
    /// The admitted rearm step, as the daemon's execution-step adapter
    /// performs it through the Cook continuation handler.
    fn execute_admitted_rearm(&self, run: &str) -> Result<(Value, i32)> {
        use crate::agent_task_service::CookRecoveryPerformer;
        self.preflight_continue_cook(run, true)?;
        let recipes = CookRecipeStore::from_current_data_root()?;
        let store = test_lifecycle_store();
        let claim = crate::agent_task_service::cook_recipe::claim_continuation_for_recovery_and_clear_failure_in_store(
            &recipes, &store, &self.0.identity.cook_id, run,
        )?.expect("rearmed claim");
        let promotion = promote_or_load_attempt_in_store(&store, &self.0, run)?;
        claim.complete()?;
        Ok((serde_json::to_value(promotion).unwrap(), 0))
    }
}
impl crate::agent_task_service::CookRecoveryPerformer for RearmCandidate {
    fn admit_step(
        &self,
        report: &crate::agent_task_service::CookRecoveryReport,
        _: &crate::agent_task_service::CookRecoveryOverrides,
    ) -> Result<Option<Value>> {
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Continue { rearm: true }
        );
        Ok(Some(json!({"status": "admitted"})))
    }
    fn preflight_continue_cook(&self, run: &str, rearm: bool) -> Result<(Value, i32)> {
        assert!(rearm);
        crate::agent_task_service::cook_recipe::preflight_continuation_claim(
            &self.0.identity.cook_id,
            run,
            rearm,
        )?;
        Ok((json!({}), 0))
    }
    fn retry(&self, _: &str) -> Result<(Value, i32)> {
        panic!("no provider retry")
    }
    fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
        panic!("no reconcile")
    }
    fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
        panic!("no adoption")
    }
}

#[test]
fn recover_gates_formless_candidate_before_requiring_publication_title() {
    use crate::agent_task_service::{
        recover_cook, CookPublishRequest, CookRecoveryRequest, CookRecoveryStep,
    };

    for title in [None, Some("fix(cook): Publish the recovered candidate")] {
        homeboy_core::test_support::with_isolated_home(|home| {
            let mut options =
                batch_cook_options("cook-19891", Arc::new(AcceptedDetachedAttemptDispatcher));
            let target = home.path().join("candidate");
            options.workspace.to_worktree = target.display().to_string();
            options.workspace.source_worktree_path = Some(target.clone());
            options.finalization.no_finalize = false;
            options.finalization.head = Some("fix/8058".into());
            options.finalization.title.clear();
            options.gates.verify = vec!["test \"$(cat candidate.txt)\" = new".into()];
            options.identity.initial_plan.metadata["cook_goal"] = json!("Recover the candidate");
            options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".into());
            let (cook, run) = (&options.identity.cook_id, &options.identity.initial_run_id);
            persist_initial_recipe(&options).unwrap();
            crate::agent_task_service::materialize_initial_cook_attempt(&options).unwrap();
            seed_candidate_commit_aggregate(run, &options.identity.initial_plan, &target);
            let store = test_lifecycle_store();
            let mut aggregate = store.read_aggregate(run).unwrap();
            let outcome = &mut aggregate.outcomes[0];
            outcome.status = crate::agent_task::AgentTaskOutcomeStatus::CandidateRecoverable;
            outcome.outputs = Value::Null;
            let base = outcome.candidate.as_ref().unwrap().base_sha.clone();
            aggregate.totals.succeeded = 0;
            aggregate.totals.recoverable_candidates = 1;
            store
                .record_run_aggregate(run, &options.identity.initial_plan, &aggregate)
                .unwrap();
            agent_task_lifecycle::rewrite_record_for_test(run, |record| {
                *record.provider_executions_for_test() =
                    vec![agent_task_lifecycle::ProviderExecutionEntry {
                        model: Some("fixture-model".to_string()),
                        ..agent_task_lifecycle::ProviderExecutionEntry::for_test(
                            run,
                            "provider",
                            1,
                            agent_task_lifecycle::ProviderExecutionState::Failed,
                        )
                    }];
            })
            .unwrap();
            homeboy_core::git::run_git_trimmed(&target, &["reset", "--hard", &base]).unwrap();
            homeboy_core::git::run_git_trimmed(&target, &["branch", "-M", "main"]).unwrap();
            homeboy_core::git::run_git_trimmed(&target, &["checkout", "-b", "fix/8058"]).unwrap();
            homeboy_core::git::run_git_trimmed(
                &target,
                &["remote", "add", "origin", target.to_str().unwrap()],
            )
            .unwrap();
            let origin = publication_origin(&target);
            let recipes = CookRecipeStore::from_current_data_root().unwrap();
            recipes.enqueue_terminal_continuation(cook, run).unwrap();
            recipes
                .claim_continuation_for(cook, run)
                .unwrap()
                .unwrap()
                .fail("interrupted before gating")
                .unwrap();
            assert!(persisted_promotion_for_attempt(run).unwrap().is_none());

            let performer = RearmCandidate(options.clone());
            let (report, exit) = recover_cook(
                cook,
                CookRecoveryRequest {
                    publish: CookPublishRequest {
                        title: title.map(str::to_owned),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &performer,
            )
            .unwrap();
            assert_eq!(exit, 0, "{report:?}");
            assert_eq!(report.step, CookRecoveryStep::Continue { rearm: true });
            let claim = crate::agent_task_service::cook_recipe::claim_continuation_for_recovery_and_clear_failure_in_store(
                &recipes, &store, cook, run,
            ).unwrap().unwrap();
            let mut backend = CaptureBackend {
                hydrate_run_id: Some(run.clone()),
                commit_real: true,
                push_real: true,
                ..Default::default()
            };
            let result = continue_terminal(cook, run, &mut backend);
            drop(claim);
            let promotion = persisted_promotion_for_attempt(run)
                .unwrap()
                .unwrap_or_else(|| panic!("no promotion: {result:?}"));
            assert_eq!(promotion.deterministic_gates.len(), 1, "{result:?}");
            assert_eq!(promotion.deterministic_gates[0].exit_code, 0);
            assert!(promotion.finalization_eligible());
            if let Some(title) = title {
                let result = result.unwrap();
                assert_eq!(result.exit_code, 0, "{:?}", result.value);
                assert_eq!(backend.title, title);
                assert_eq!(backend.create_count, 1);
                assert_published_candidate(&target, origin.path(), &backend, &promotion);
            } else {
                assert_eq!(backend.create_count, 0);
                let failure = match result {
                    Err(error) => error.message,
                    Ok(result) => {
                        assert_ne!(result.exit_code, 0);
                        format!("{:?}", result.value.failure_context)
                    }
                };
                assert!(failure.contains("--title"), "{failure}");
            }
        });
    }
}

#[test]
fn recover_rearms_gate_feedback_promotion_refused_before_apply() {
    with_corrected_gate_candidate(|mut options, target, promotion| {
        options.workspace.to_worktree = target.display().to_string();
        let run = options.identity.initial_run_id.clone();
        let store = test_lifecycle_store();
        let candidate = promotion.provenance["candidate_commit"].clone();
        let mut aggregate = store.read_aggregate(&run).unwrap();
        aggregate.outcomes[0].gate_feedback_baseline =
            Some(serde_json::from_value(candidate.clone()).unwrap());
        store
            .record_run_aggregate(&run, &options.identity.initial_plan, &aggregate)
            .unwrap();
        store
            .rewrite_record_for_test(&run, |record| {
                record.cook_delivery_for_test().artifacts_mut().promotion = None;
            })
            .unwrap();
        std::fs::write(target.join("tracked.txt"), "operator residue\n").unwrap();
        let refusal = promote_or_load_attempt_in_store(&store, &options, &run).unwrap_err();
        let diagnostic = crate::agent_task_service::cook::bounded_error_diagnostic(&refusal);
        agent_task_lifecycle::record_cook_controller_failure_in_store(&store, &run, &diagnostic)
            .unwrap();
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        recipes
            .enqueue_terminal_continuation(&options.identity.cook_id, &run)
            .unwrap();
        recipes
            .claim_continuation_for(&options.identity.cook_id, &run)
            .unwrap()
            .unwrap()
            .fail(&refusal.message)
            .unwrap();
        homeboy_test_support::git::output(
            &target,
            &["reset", "--hard", candidate["base_sha"].as_str().unwrap()],
        );
        options.gates.verify = vec!["test \"$(cat tracked.txt)\" = promoted".into()];
        let performer = RearmCandidate(options.clone());
        let plan =
            crate::agent_task_service::plan_cook_recovery(&options.identity.cook_id).unwrap();
        assert_eq!(
            plan.step,
            crate::agent_task_service::CookRecoveryStep::Continue { rearm: true }
        );
        let projected =
            crate::orchestration::project_record(&store.read_record(&run).unwrap(), None, None)
                .unwrap()
                .recovery
                .unwrap();
        assert_eq!(projected.step, plan.step.action_name().unwrap());
        let (preflight, exit) = crate::agent_task_service::recover_cook(
            &options.identity.cook_id,
            crate::agent_task_service::CookRecoveryRequest {
                preflight: true,
                ..Default::default()
            },
            &performer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{preflight:?}");
        assert_eq!(preflight.step, plan.step);
        let (report, exit) = crate::agent_task_service::recover_cook(
            &options.identity.cook_id,
            Default::default(),
            &performer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:?}");
        assert_eq!(report.status, "admitted");
        let (result, exit) = performer.execute_admitted_rearm(&report.run_id).unwrap();
        assert_eq!(exit, 0, "{result:?}");
        assert_eq!(result["status"], "applied");
        assert!(!result["deterministic_gates"].as_array().unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(target.join("tracked.txt")).unwrap(),
            "promoted\n"
        );
        assert!(
            crate::agent_task_service::cook_recipe::preflight_continuation_claim(
                &options.identity.cook_id,
                &run,
                false
            )
            .is_err()
        );
        assert!(
            crate::agent_task_service::cook_recipe::preflight_continuation_claim(
                &options.identity.cook_id,
                &run,
                true
            )
            .is_err()
        );
    });
}
