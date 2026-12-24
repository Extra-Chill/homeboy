use super::*;
use crate::agent_task_service::{
    recover_cook, CookExternalProof, CookPublishRequest, CookRecoveryPerformer,
    CookRecoveryRequest, CookRecoveryStep, CookRegateInputs,
};
use serde_json::json;

#[derive(Default)]
struct PublishingRecovery(std::cell::RefCell<CaptureBackend>);

impl CookRecoveryPerformer for PublishingRecovery {
    fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
        panic!("override must not continue the provider")
    }

    fn retry(&self, _: &str) -> Result<(Value, i32)> {
        panic!("override must not retry the provider")
    }

    fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
        panic!("unexpected reconciliation")
    }

    fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
        panic!("unexpected candidate adoption")
    }

    fn publish(
        &self,
        run_id: &str,
        request: &CookPublishRequest,
        preflight: bool,
    ) -> Result<(Value, i32)> {
        let mut backend = self.0.borrow_mut();
        backend.hydrate_run_id = Some(run_id.into());
        let value = test_publish_with_review_inputs(run_id, request, preflight, &mut *backend)?;
        Ok((value, 0))
    }
}

fn record_failed_gate(run: &str, target: &Path, command: &str) -> AgentTaskPromotionReport {
    let mut failed = persisted_promotion_for_attempt(run).unwrap().unwrap();
    failed.deterministic_gates =
        vec![crate::agent_task_gate::run_gate_command(target, 0, command).unwrap()];
    failed.normalize_gate_outcome();
    test_lifecycle_store()
        .record_promotion(run, serde_json::to_value(&failed).unwrap())
        .unwrap();
    failed
}

#[test]
fn candidate_recoverable_verbs_do_not_cycle() {
    use crate::agent_task_finalization::{PublicationTarget, PublicationTargetKind, TargetMove};
    use homeboy_core::gate::{HomeboyGateKind, HomeboyGateResult, HomeboyGateStatus};

    super::candidate_continuation::with_own_green_gates(|options, _| {
        let run = options.identity.initial_run_id.as_str();
        let promotion = persisted_promotion_for_attempt(run).unwrap().unwrap();
        let store = test_lifecycle_store();
        let candidate = promotion.candidate.as_ref().unwrap();
        let target = PublicationTarget {
            kind: PublicationTargetKind::BaseBranch,
            branch: "main".into(),
            live_sha: Some("moved-target".into()),
            ahead: Some(0),
            behind_by: Some(1),
        };
        let gate =
            |status| HomeboyGateResult::new("gate-1", "tests", HomeboyGateKind::Command, status);
        let recover = |request: CookRecoveryRequest| {
            recover_cook(
                run,
                CookRecoveryRequest {
                    preflight: true,
                    ..request
                },
                &PublishingRecovery::default(),
            )
        };
        let regate = || {
            recover(CookRecoveryRequest {
                regate: true,
                regate_inputs: CookRegateInputs {
                    placement: Some(
                        homeboy_control_plane_contract::ControlPlaneGatePlacement::Lab {
                            runner_id: "lab".into(),
                        },
                    ),
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        for (verdict, expected) in [
            (
                TargetMove::Unverifiable {
                    blocked: vec![gate(HomeboyGateStatus::Blocked)
                        .summary("origin did not supply additional pinned commits")],
                },
                CookRecoveryStep::Reverify,
            ),
            (
                TargetMove::Red {
                    gates: vec![gate(HomeboyGateStatus::Failed)],
                },
                CookRecoveryStep::RepairTarget,
            ),
            (
                TargetMove::Conflict {
                    tip: "moved-target".into(),
                    paths: vec!["tracked.txt".into()],
                },
                CookRecoveryStep::RepairTarget,
            ),
        ] {
            let error = verdict
                .refusal(&target, &candidate.candidate_sha, run)
                .unwrap();
            store
                .record_cook_delivery_blocker(
                    run,
                    crate::agent_task_service::CookDeliveryBlocker::from_target_move(&error)
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(
                store.read_record(run).unwrap().state(),
                homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable
            );
            let plan = crate::agent_task_service::plan_cook_recovery(run).unwrap();
            assert_eq!(plan.step, expected);
            let publish = |evidence: Option<&str>, verify_ci| {
                recover(CookRecoveryRequest {
                    publish: CookPublishRequest {
                        publish: true,
                        evidence: evidence.map(str::to_owned),
                        verify_ci,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            };
            let refusal = publish(None, false).unwrap_err();
            if expected == CookRecoveryStep::Reverify {
                let suggested = plan.step.next_action("homeboy", run).command;
                assert_eq!(refusal.details["next_command"], suggested);
                assert_eq!(regate().unwrap().1, 0);
                for (evidence, verify_ci) in [(Some("Live acceptance passed"), false), (None, true)]
                {
                    let (report, exit) = publish(evidence, verify_ci).unwrap();
                    assert_eq!(exit, 0, "{report:?}");
                    assert_eq!(report.step, CookRecoveryStep::Publish);
                }
                let replacement = recover(CookRecoveryRequest {
                    regate: true,
                    regate_inputs: CookRegateInputs {
                        gates: Some(VerifyGateOptions {
                            verify: vec!["true".into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .unwrap_err();
                assert_eq!(replacement.details["next_command"], suggested);
            } else {
                assert_eq!(
                    refusal.details["next_command"],
                    format!("homeboy agent-task recover {run}")
                );
                let (report, exit) = recover(Default::default()).unwrap();
                assert_eq!(exit, 0, "{report:?}");
                assert_eq!(report.step, CookRecoveryStep::RepairTarget);
                for error in [
                    regate().unwrap_err(),
                    publish(Some("Live acceptance passed"), false).unwrap_err(),
                    publish(None, true).unwrap_err(),
                ] {
                    assert_eq!(
                        error.details["next_command"],
                        refusal.details["next_command"]
                    );
                }
            }
        }
    });
}

#[test]
fn regate_host_placement_denial_preserves_latest_promotion() {
    use homeboy_control_plane_contract::ControlPlaneGatePlacement;

    with_corrected_gate_failure(false, |options, target| {
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let failed = record_failed_gate(run, &target, "exit 1");
        let temp = tempfile::tempdir().unwrap();
        let policy = temp.path().join("policy.json");
        std::fs::write(&policy, r#"{"placement":{"local":"denied"}}"#).unwrap();
        let _policy = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::placement_policy::HOST_POLICY_PATH_ENV,
            &policy,
        );

        let error = crate::agent_task_service::with_recovery_step_submit_for_test(
            |_| panic!("a policy-denied regate must not submit a step job"),
            || {
                recover_cook(
                    cook,
                    CookRecoveryRequest {
                        regate: true,
                        regate_inputs: CookRegateInputs {
                            placement: Some(ControlPlaneGatePlacement::Local),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    &crate::recovery_action::ControlPlaneRecoveryPerformer,
                )
            },
        )
        .unwrap_err();
        assert_eq!(
            error.code,
            homeboy_core::ErrorCode::PlacementLocalDeniedByHost
        );
        assert!(error.message.contains("local execution is denied"));
        // A gate with no Lab runner is refused where it would execute, so a
        // step admitted without a placement cannot run it here (#20972).
        let error =
            crate::agent_task_gate::run_gate_command(&target, 0, "touch gate-ran").unwrap_err();
        assert_eq!(
            error.code,
            homeboy_core::ErrorCode::PlacementLocalDeniedByHost
        );
        assert!(!target.join("gate-ran").exists());
        assert_eq!(
            serde_json::to_value(persisted_promotion_for_attempt(run).unwrap().unwrap()).unwrap(),
            serde_json::to_value(failed).unwrap()
        );
    });
}

#[test]
fn gate_failed_operator_override_publishes_the_same_candidate_and_records_proof() {
    with_corrected_gate_failure(false, |options, target| {
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let failed = record_failed_gate(run, &target, "exit 1");
        let gate_id = &failed.deterministic_gates[0].id;
        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(plan.status, "gate_failed");
        assert_eq!(plan.step, CookRecoveryStep::Repair);
        let state = agent_task_lifecycle::CookRunState::of(
            &test_lifecycle_store().read_record(run).unwrap(),
        );
        assert!(state.recoverable);

        let recovery = PublishingRecovery::default();
        let (regate, external) = CookRecoveryStep::candidate_regate_actions(cook);
        for evidence in [None, Some("Looks good locally".into())] {
            let error = recover_cook(
                cook,
                CookRecoveryRequest {
                    publish: CookPublishRequest {
                        publish: true,
                        evidence,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &recovery,
            )
            .unwrap_err();
            assert_eq!(
                error.details["next_command"],
                regate.as_ref().unwrap_or(&external).as_str()
            );
            assert!(error.message.contains(&external));
        }

        // Simulate the gate executor's report; run the passing check against
        // the same candidate, but do not record it before operator recovery.
        let mut proof = failed.clone();
        let command = "test \"$(cat tracked.txt)\" = promoted";
        let candidate = failed.candidate.as_ref().unwrap();
        let checkout = json!({"schema": "homeboy/agent-task-gate-candidate-checkout/v1", "commit": candidate.candidate_sha, "tree": candidate.tree_sha});
        let mut passed = crate::agent_task_gate::run_gate_command(&target, 0, command).unwrap();
        passed.candidate_checkout = Some(serde_json::from_value(checkout.clone()).unwrap());
        proof.deterministic_gates = vec![passed.clone()];
        proof.command_evidence =
            serde_json::from_value(json!([{"command": passed.command, "exit_code": 0}])).unwrap();
        proof.provenance["candidate_checkout"] = checkout;
        proof.normalize_gate_outcome();
        let digest = homeboy_engine_primitives::content_hash::sha256_hex(
            &serde_json::to_vec(&proof).unwrap(),
        );
        let reason = "Runner lacks egress; checked the exact candidate locally";
        let proof = CookExternalProof {
            promotion: Box::new(proof),
            authorization: reason.into(),
            operator: "fixture-operator".into(),
            report_sha256: digest.clone(),
        };
        let mut wrong_candidate = proof.clone();
        wrong_candidate
            .promotion
            .candidate
            .as_mut()
            .unwrap()
            .candidate_sha = "different".into();
        let request = |proof| CookRecoveryRequest {
            regate: true,
            regate_inputs: CookRegateInputs {
                external_proof: Some(proof),
                ..Default::default()
            },
            ..Default::default()
        };
        let (rejected, exit) = recover_cook(cook, request(wrong_candidate), &recovery).unwrap();
        assert_ne!(exit, 0, "{rejected:?}");
        assert!(!recovery.0.borrow().created);
        let (report, exit) = recover_cook(cook, request(proof), &recovery).unwrap();
        assert_eq!(exit, 0, "{report:?}");
        assert_eq!(report.step, CookRecoveryStep::Regate);
        let record = test_lifecycle_store().read_record(run).unwrap();
        let receipt =
            crate::agent_task_service::recorded_finalization_receipt(record.cook_delivery())
                .unwrap();
        assert_eq!(
            receipt["operator_override"],
            json!({
                "operator": "fixture-operator", "reason": reason, "report_sha256": digest,
                "candidate_sha": candidate.candidate_sha, "gate_ids": [gate_id],
            })
        );
        let backend = recovery.0.borrow();
        assert_eq!(backend.create_count, 1);
        for evidence in [
            gate_id.as_str(),
            "fixture-operator",
            reason,
            &digest,
            &candidate.candidate_sha,
        ] {
            assert!(
                backend.body.contains(evidence),
                "missing {evidence}: {}",
                backend.body
            );
        }
        assert_eq!(
            CookRecipeStore::from_current_data_root()
                .unwrap()
                .load_recipe(cook)
                .unwrap()
                .attempts
                .len(),
            1
        );
    });
}

#[test]
fn infrastructure_only_operator_override_publishes_with_evidence() {
    assert_infrastructure_draft_publication(false);
}

#[test]
fn lab_transport_only_operator_override_publishes_a_draft_for_ci() {
    assert_infrastructure_draft_publication(true);
}

fn assert_infrastructure_draft_publication(lab_transport: bool) {
    with_corrected_gate_failure(false, |options, target| {
        let run = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        let mut aggregate = store.read_aggregate(run).unwrap();
        aggregate.outcomes[0].outputs = review_form_aggregate(&options.identity.initial_plan)
            .outcomes[0]
            .outputs
            .clone();
        store
            .record_run_aggregate(run, &options.identity.initial_plan, &aggregate)
            .unwrap();
        let (failed, gate_id) = if lab_transport {
            (
                persist_lab_transport_unavailable_fixture(run, &target),
                "gate-2",
            )
        } else {
            (
                record_failed_gate(
                    run,
                    &target,
                    r#"echo 'homeboy-gate-test-artifact {"reference":"homeboy://run/test/artifact/diagnosis","contents":"{\"cause\":\"recipe_run_no_executions\",\"category\":\"infrastructure\",\"executed_tests\":0}"}'; exit 1"#,
                ),
                "gate-0",
            )
        };
        assert!(failed.infrastructure_only_blocking_gates());
        assert_eq!(
            crate::agent_task_service::plan_cook_recovery(run)
                .unwrap()
                .step,
            CookRecoveryStep::Regate
        );
        let recovery = PublishingRecovery::default();
        let evidence = if lab_transport {
            "Lab verification was unavailable; defer verification to the PR's required CI checks"
        } else {
            "The candidate passed the review suite on the controller"
        };
        let (report, exit) = recover_cook(
            run,
            CookRecoveryRequest {
                publish: CookPublishRequest {
                    publish: true,
                    evidence: Some(evidence.into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &recovery,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:?}");
        assert_eq!(report.status, "draft_published");
        let record = store.read_record(run).unwrap();
        let receipt =
            crate::agent_task_service::recorded_finalization_receipt(record.cook_delivery())
                .unwrap();
        assert_eq!(receipt["operator_acceptance"]["evidence"], evidence);
        assert_eq!(
            receipt["operator_acceptance"]["infrastructure_gates"],
            json!([{"id": gate_id, "classification": "environment"}])
        );
        let backend = recovery.0.borrow();
        assert!(backend.body.contains(&format!(
            "Infrastructure waiver: gate(s) {gate_id} overridden by"
        )));
        assert!(backend.body.contains(evidence));
    });
}
