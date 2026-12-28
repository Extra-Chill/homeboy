//! Tests for the cook orchestration service (`super::cook`). Split from the
//! cook god file via #[path]; logically remains `cook::tests` so `super::`
//! paths are unchanged.

#[test]
fn detached_cook_lab_staging_failure_finishes_after_driver_exit() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let mut config = homeboy_core::defaults::load_config();
        let mut manifest: homeboy_extension_contract::ExtensionManifest = serde_json::from_value(
            serde_json::json!({
                "name": "Test transport", "version": "1.0.0",
                "notification_transports": [{
                    "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                    "id": "test.cook",
                    "command": homeboy_core::test_support::confirming_transport_command()
                }]
            }),
        ).unwrap();
        manifest.id = "cook-terminal-test".into();
        homeboy_core::config::save(&manifest).unwrap();
        config.notifications.default_transport = Some("test.cook".into());
        homeboy_core::defaults::save_config(&config).unwrap();
        let store = test_lifecycle_store();
        let cook_id = "cook-detached-staging-failure";
        let attempt_id = "cook-detached-staging-attempt-1";
        let plan = crate::agent_task_scheduler::AgentTaskPlan::new("staging-failure", Vec::new());
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook_id)
            .unwrap();
        agent_task_lifecycle::submit_plan(&plan, Some(attempt_id)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(&store, cook_id, 1, attempt_id).unwrap();
        let observations = store.open_observation_initialized().unwrap();
        assert_eq!(
            serde_json::to_value(observations.get_run(cook_id).unwrap().unwrap().status).unwrap(),
            "running"
        );
        // No Cook driver remains to consume the staging controller's failure.
        let error = homeboy_core::Error::internal_io("staging failed", None);
        let fail = || {
            agent_task_lifecycle::record_pre_execution_failure_in_store(
                &store,
                attempt_id,
                &plan,
                "lab_staging_controller",
                &error,
            )
            .unwrap()
        };
        fail();
        let outcome = agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)
            .unwrap()
            .unwrap();
        assert_eq!(outcome["status"], "delivered");
        fail();
        assert_eq!(
            agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)
                .unwrap()
                .unwrap(),
            outcome
        );
        assert!(
            !agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &store,
                cook_id,
                "duplicate"
            )
            .unwrap()
        );
        for id in [cook_id, attempt_id] {
            assert_eq!(
                serde_json::to_value(observations.get_run(id).unwrap().unwrap().status).unwrap(),
                "fail",
                "{id}"
            );
        }
    });
}

use super::super::cook_adoption::{
    adopt_cook_candidate, candidate_adoption_source_in_store, resolve_adoption_target,
    resolve_adoption_target_with_attempt_in_stores, AgentTaskCandidateAdoptionOptions,
};
use super::super::cook_pre_execution::recover_recipe_attempt_with_stores;
use super::super::cook_promotion::{
    canonical_cook_recovery_run_id, cook_finalization_options,
    cook_finalization_options_with_stores, cook_report, mark_replacement_gate_execution_started,
    mark_replacement_gate_job_submitted, persisted_promotion_for_attempt,
    persisted_promotion_for_attempt_in_store, promote_attempt_in_store,
    promote_or_load_attempt_in_store, publish_cook_candidate, AgentTaskSuppliedReviewForm,
    CookPublication, CookReportInput, CookStores,
};
use super::super::execution_step::execution_step_fixtures::{
    current_intent, kill_test_child_at_marker, step_harness, terminal_delivery, QueuedRunTransport,
};
use crate::agent_task::WorkspaceEvidence;
use homeboy_control_plane_contract::ControlPlaneState;
use homeboy_core::error::posix_quote_arg;
use homeboy_lifecycle_contract::RunExecutionState;

use super::super::cook_recipe::{load_recipe, persist_initial_recipe};
use super::*;
use crate::agent_task::{
    AgentTaskExecutor, AgentTaskLimits, AgentTaskPolicy, AgentTaskRequest, AgentTaskSourceRef,
    AgentTaskWorkspace, AgentTaskWorkspaceMode,
};
use crate::agent_task_finalization::{
    AgentTaskPrDurableGateProof, AgentTaskPrFinalizationBackend, AgentTaskPrRef,
    AgentTaskPublicationBinding, AgentTaskPublicationGitTracking,
    RealAgentTaskPrFinalizationBackend,
};
use crate::agent_task_lifecycle;
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
use crate::agent_task_scheduler::{
    AgentTaskExecutorAdapter, AgentTaskProviderRotationEntry, AgentTaskProviderRotationPolicy,
    AgentTaskScheduler,
};
use homeboy_core::run_lifecycle_record::{
    ProviderRuntimeLifecycle, ProviderRuntimeState, RunExecutionLifecycle, RunLifecycleRecord,
};
use homeboy_lab_contract::lab::transport_failure::{
    preacceptance_transport_error, LabJobAcceptanceDisposition, LabTransportOperation,
};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};

/// The tests below drive the store-rooted entry points. Resolving the store
/// once here keeps the ambient lookup in one place and lets the ambient
/// wrappers be deleted (#7505).
fn test_publication_stores<'a>(
    recipe: &'a CookRecipeStore,
    lifecycle: &'a AgentTaskLifecycleStore,
) -> CookStores<'a> {
    CookStores { recipe, lifecycle }
}

fn test_publish_with_review_inputs(
    run_id: &str,
    request: &crate::agent_task_service::CookPublishRequest,
    preflight: bool,
    backend: &mut impl AgentTaskPrFinalizationBackend,
) -> Result<Value> {
    test_publish_recovery(run_id, request, preflight, backend, &mut |args| {
        panic!("unexpected tracker call {args:?}")
    })
}

fn test_publish_recovery(
    run_id: &str,
    request: &crate::agent_task_service::CookPublishRequest,
    preflight: bool,
    backend: &mut impl AgentTaskPrFinalizationBackend,
    tracker: &mut dyn FnMut(&[&str]) -> Result<String>,
) -> Result<Value> {
    publish_cook_candidate(
        run_id,
        CookPublication::Recovery {
            request,
            preflight,
            tracker,
        },
        backend,
        test_publication_stores(
            &CookRecipeStore::from_current_data_root()?,
            &test_lifecycle_store(),
        ),
    )
}

fn test_lifecycle_store() -> AgentTaskLifecycleStore {
    AgentTaskLifecycleStore::from_environment().expect("lifecycle store")
}

/// A Cook report over the isolated home's stores.
fn ambient_cook_report(input: CookReportInput<'_>) -> AgentTaskRunResult<AgentTaskCookReport> {
    let lifecycle_store = test_lifecycle_store();
    let recipe_store =
        super::super::cook_recipe::CookRecipeStore::for_lifecycle_store(&lifecycle_store);
    cook_report(&recipe_store, &lifecycle_store, input)
}

#[test]
fn deferred_materialization_binds_nested_component_without_replacing_repository_root() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let repository = tempfile::tempdir().expect("materialized repository");
        homeboy_core::test_support::run_git_fixture_command(repository.path(), &["init", "-q"]);
        homeboy_core::test_support::run_git_fixture_command(
            repository.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/blocks-engine.git",
            ],
        );
        let component_path = repository.path().join("packages/php-transformer");
        std::fs::create_dir_all(&component_path).expect("nested component");
        let registrations = home.path().join(".config/homeboy/components");
        std::fs::create_dir_all(&registrations).expect("component registrations");
        std::fs::write(
            registrations.join("php-transformer.json"),
            serde_json::json!({
                "local_path": component_path,
                "remote_url": "https://github.com/example/blocks-engine.git"
            })
            .to_string(),
        )
        .expect("register nested component");

        let attached_checkout = tempfile::tempdir().expect("project attachment checkout");
        std::fs::write(
            attached_checkout.path().join("homeboy.json"),
            serde_json::json!({
                "id": "php-transformer",
                "remote_url": "https://github.com/example/attached-project.git"
            })
            .to_string(),
        )
        .expect("portable project attachment identity");
        homeboy_core::project::save(&homeboy_core::project::Project {
            id: "attached-site".to_string(),
            components: vec![homeboy_core::project::ProjectComponentAttachment {
                id: "php-transformer".to_string(),
                local_path: attached_checkout.path().display().to_string(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .expect("register same-id project attachment");
        assert_eq!(
            homeboy_core::component::registered_by_id("php-transformer")
                .expect("project-scoped lookup")
                .expect("attachment")
                .local_path,
            attached_checkout.path().display().to_string(),
        );

        let mut plan = AgentTaskPlan::new(
            "deferred-component",
            vec![AgentTaskRequest {
                schema: crate::agent_task::AGENT_TASK_REQUEST_SCHEMA.to_string(),
                task_id: "task-a".to_string(),
                group_key: Some("blocks-engine".to_string()),
                parent_plan_id: None,
                executor: AgentTaskExecutor {
                    backend: "fixture".to_string(),
                    selector: None,
                    runtime_selection: None,
                    required_capabilities: Vec::new(),
                    secret_env: Vec::new(),
                    model: None,
                    config: Value::Null,
                },
                instructions: "run".to_string(),
                inputs: Value::Null,
                source_refs: Vec::new(),
                workspace: AgentTaskWorkspace::default(),
                component_contracts: Vec::new(),
                policy: AgentTaskPolicy::default(),
                limits: AgentTaskLimits::default(),
                expected_artifacts: Vec::new(),
                artifact_declarations: Vec::new(),
                output_declarations: Vec::new(),
                runtime_tools: Vec::new(),
                metadata: Value::Null,
                provider_readiness_routing: None,
                cook_baseline: None,
            }],
        );
        plan.group_key = Some("blocks-engine".to_string());
        bind_materialized_cook_component_workspace(
            &mut plan,
            repository.path(),
            Some("php-transformer"),
        )
        .expect("bind deferred component workspace");

        assert!(plan.tasks[0].workspace.root.is_none());
        assert_eq!(
            plan.tasks[0].executor.config["component_cwd"],
            "packages/php-transformer"
        );
        assert_eq!(
            plan.metadata["gate_workspace"]["component_cwd"],
            "packages/php-transformer"
        );
        assert_eq!(
            plan.metadata["gate_workspace"]["requested_cwd"],
            repository.path().display().to_string()
        );

        #[cfg(unix)]
        {
            let alias_parent = tempfile::tempdir().expect("alias parent");
            let alias = alias_parent.path().join("checkout");
            std::os::unix::fs::symlink(repository.path(), &alias).expect("repository alias");
            let mut aliased = plan.clone();
            bind_materialized_cook_component_workspace(
                &mut aliased,
                &alias,
                Some("php-transformer"),
            )
            .expect("canonical containment accepts a repository-root alias");
            assert_eq!(
                aliased.metadata["gate_workspace"]["requested_cwd"],
                alias.display().to_string()
            );
            assert_eq!(
                aliased.metadata["gate_workspace"]["component_cwd"],
                "packages/php-transformer"
            );

            let outside = tempfile::tempdir().expect("outside workspace");
            std::os::unix::fs::symlink(outside.path(), repository.path().join("escaped-component"))
                .expect("escaping component alias");
            let mut escaped = plan.clone();
            escaped.metadata["cook_repository_identity"] = serde_json::json!({
                "component_cwd": "escaped-component"
            });
            let before = serde_json::to_value(&escaped).expect("plan snapshot");
            assert!(bind_materialized_cook_component_workspace(
                &mut escaped,
                repository.path(),
                Some("php-transformer")
            )
            .is_err());
            assert_eq!(
                serde_json::to_value(&escaped).expect("unchanged plan"),
                before
            );
        }

        let mut stale = plan.clone();
        stale.metadata["cook_repository_identity"] = serde_json::json!({
            "repository_name": "blocks-engine",
            "component_id": "removed-transformer",
            "component_registered": true,
            "provenance": "--repo:configured-component"
        });
        let error = bind_materialized_cook_component_workspace(&mut stale, repository.path(), None)
            .expect_err("stale component registration must fail closed");
        assert!(error.message.contains("no longer registered"));

        let mut unattested = plan.clone();
        unattested.metadata["cook_repository_identity"] = serde_json::json!({
            "repository_name": "standalone-repository",
            "component_id": "removed-transformer"
        });
        bind_materialized_cook_component_workspace(&mut unattested, repository.path(), None)
            .expect("a component label without registration evidence grants no binding authority");

        let mut unregistered = plan.clone();
        unregistered.metadata["cook_repository_identity"] = serde_json::json!({
            "repository_name": "standalone-repository",
            "component_id": "standalone-repository",
            "component_registered": false,
            "provenance": "--cwd:git-remote:origin"
        });
        bind_materialized_cook_component_workspace(&mut unregistered, repository.path(), None)
            .expect("an attested standalone repository uses its root workspace");
    });
}

fn with_strict_config_lock(test: impl FnOnce()) {
    homeboy_core::config::with_strict_config_lock_for_test(test);
}

/// `agent_task_lifecycle::submit_plan` against an explicitly injected store.
///
/// The ambient wrapper resolves its store from the process environment and
/// admits through `paths::controller_runtimes_store()`, which stays
/// process-global by design. A hermetic test must not enqueue against the
/// operator's real admission queue, so runtime admission is supplied as stub
/// evidence exactly as the rooted proofs in `agent_task_lifecycle::tests` do.
/// Only the store and that admission edge change; the plan and the requested
/// run identity are passed through untouched (#7505).
fn submit_plan_in_test_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    plan: &AgentTaskPlan,
    requested_run_id: Option<&str>,
) -> Result<agent_task_lifecycle::AgentTaskRunRecord> {
    agent_task_lifecycle::submit_plan_with_runtime_admission_in_store(
        lifecycle_store,
        plan,
        requested_run_id,
        None,
        None,
        |_| Ok(serde_json::json!({})),
    )
}

#[test]
fn deepest_typed_error_follows_explicit_causes_only() {
    let envelope = |code: &str, details: Value| {
        serde_json::json!({
            "schema": "homeboy/command-result/v3",
            "success": false,
            "error": { "code": code, "message": format!("{code} message"), "details": details }
        })
    };
    for (case, diagnostic, expected) in [
        (
            "deepest nested cause wins",
            serde_json::json!({
                "cause": envelope(
                    "promotion.rejected",
                    serde_json::json!({
                        "cause": envelope("gate.failed", serde_json::json!({ "field": "verify" }))
                    }),
                )
            }),
            Some(serde_json::json!({
                "code": "gate.failed",
                "field": "verify",
                "message": "gate.failed message"
            })),
        ),
        (
            "sibling envelopes are not causes",
            serde_json::json!({
                "cause": envelope("promotion.rejected", Value::Null),
                "provider_response": envelope("unrelated", Value::Null),
            }),
            Some(serde_json::json!({
                "code": "promotion.rejected",
                "field": null,
                "message": "promotion.rejected message"
            })),
        ),
        (
            "JSON strings are untrusted transcript text",
            serde_json::json!({
                "cause": r#"{"schema":"homeboy/command-result/v3","success":false,"error":{"code":"untrusted","message":"provider transcript"}}"#
            }),
            None,
        ),
    ] {
        assert_eq!(deepest_typed_error(&diagnostic), expected, "{case}");
    }
}

/// Seed a terminal aggregate whose last outcome carries a valid AI-authored
/// review form under `outputs["review_form"]`, so cook finalization (which now
/// sources reviewer prose from the form) can proceed.
/// A valid AI-authored review form, for tests whose cook flow reaches
/// finalization (which now sources reviewer prose from the form).
fn test_review_form() -> crate::agent_task_review_dossier::AiFilledReviewForm {
    crate::agent_task_review_dossier::AiFilledReviewForm {
        used_for: String::new(),
        evidence: Vec::new(),
        evidence_required: false,
        template_checks: Vec::new(),
        pr_title: "fix(agent-task): guard the reload render path".to_string(),
        summary: "Close the issue by guarding the reload path.".to_string(),
        what_changed: vec!["Add a null guard in the render path.".to_string()],
        completion: Some(crate::agent_task_review_dossier::AiReviewCompletion::Complete),
        incomplete_reason: String::new(),
        delivery: Vec::new(),
        no_change: None,
    }
}

fn supplied_test_review_form() -> AgentTaskSuppliedReviewForm {
    AgentTaskSuppliedReviewForm {
        form: test_review_form(),
        tool: "review-fixture-tool".to_string(),
        model: "openai/gpt-5.6-sol".to_string(),
        operator: "fixture-operator".to_string(),
    }
}

/// The `outputs` object carrying a valid review form under `review_form`.
fn test_review_form_outputs() -> Value {
    serde_json::json!({ "review_form": test_review_form() })
}

#[test]
fn durable_cook_inspection_reports_an_unsupported_run_schema() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = batch_cook_options(
            "unsupported-durable-cook-schema",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        let run_id = "unsupported-durable-cook-schema-attempt-1";
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id)).unwrap();
        agent_task_lifecycle::inject_raw_record_metadata_for_corruption_test(run_id, |metadata| {
            metadata["agent_task_run"]["schema"] = serde_json::json!("homeboy/agent-task-run/v999");
        })
        .unwrap();

        let error = agent_task_lifecycle::reconcile_status(run_id)
            .expect_err("unsupported durable record schema must be diagnosable");
        assert!(error
            .message
            .contains("unsupported durable agent-task run schema"));
        assert!(error.message.contains("homeboy/agent-task-run/v999"));
    });
}

fn seed_review_form_aggregate(run_id: &str, plan: &AgentTaskPlan) {
    let aggregate = review_form_aggregate(plan);
    agent_task_lifecycle::record_run_aggregate(run_id, plan, &aggregate).unwrap();
}

fn review_form_aggregate(plan: &AgentTaskPlan) -> crate::agent_task_scheduler::AgentTaskAggregate {
    use crate::agent_task::{AgentTaskOutcome, AgentTaskOutcomeStatus};
    use crate::agent_task_scheduler::{AgentTaskAggregate, AgentTaskAggregateTotals};
    let form = test_review_form();
    let task = plan.tasks.first().expect("review form plan has one task");
    AgentTaskAggregate {
        schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
        plan_id: plan.plan_id.clone(),
        totals: AgentTaskAggregateTotals {
            succeeded: 1,
            ..Default::default()
        },
        outcomes: vec![AgentTaskOutcome {
            task_id: task.task_id.clone(),
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("provider dispatched once".to_string()),
            outputs: serde_json::json!({ "review_form": form }),
            metadata: serde_json::json!({ "model": task.executor.model() }),
            ..Default::default()
        }],
        events: Vec::new(),
        artifact_lineage: Vec::new(),
        child_runs: Vec::new(),
        artifact_bindings: Vec::new(),
        queue: Default::default(),
    }
}

#[test]
fn startup_without_output_liveness_is_projected_without_becoming_a_timeout() {
    let plan = compile_options("startup-without-output-report")
        .identity
        .initial_plan;
    let mut aggregate = review_form_aggregate(&plan);
    aggregate.outcomes[0].status = crate::agent_task::AgentTaskOutcomeStatus::Timeout;
    aggregate.outcomes[0].failure_classification =
        Some(crate::agent_task::AgentTaskFailureClassification::Timeout);
    aggregate.outcomes[0].diagnostics = vec![
        crate::agent_task::AgentTaskDiagnostic {
            class: "agent_task.provider_timeout".to_string(),
            message: "provider exceeded timeout_ms=1200000".to_string(),
            data: serde_json::json!({ "timeout_ms": 1_200_000 }),
        },
        crate::agent_task::AgentTaskDiagnostic {
            class: "agent_task.provider_rotation_exhausted".to_string(),
            message: "an earlier provider rotation exhausted".to_string(),
            data: serde_json::json!({}),
        },
    ];
    let mut startup_outcome = aggregate.outcomes[0].clone();
    startup_outcome.status = crate::agent_task::AgentTaskOutcomeStatus::Failed;
    startup_outcome.failure_classification =
        Some(crate::agent_task::AgentTaskFailureClassification::Stalled);
    startup_outcome.diagnostics = vec![crate::agent_task::AgentTaskDiagnostic {
        class: "agent_task.provider_liveness_timeout".to_string(),
        message: "provider produced no observable progress before the liveness boundary"
            .to_string(),
        data: serde_json::json!({
            "provider": "generic-provider",
            "deadline": "liveness",
            "liveness_timeout_ms": 300_000,
            "timeout_ms": 1_230_000,
            "stdout_bytes": 0,
            "stderr_bytes": 0,
            "runtime_progress_events": 0,
            "workspace_progress_events": 0,
        }),
    }];
    aggregate.outcomes.push(startup_outcome);
    let mut report = ambient_cook_report(CookReportInput {
        cook_id: "startup-without-output-report".to_string(),
        status: CookStatus::ProviderFailure,
        disposition: CookDisposition::Terminal,
        attempts: Vec::new(),
        finalization: None,
        stop_reason: None,
        exit_code: 1,
        invocation_latest_run_id: Some("startup-without-output-run"),
    });
    report.value.failure_context = Some(AgentTaskCookFailureContext {
        recovery_step: None,
        cook_id: "startup-without-output-report".to_string(),
        latest_run_id: "startup-without-output-run".to_string(),
        selected_run_id: None,
        selected_task_id: None,
        selected_candidate_sha: None,
        promotion_provenance: None,
        durable_recipe_ref: "homeboy://agent-task/cooks/startup-without-output-report/recipe"
            .to_string(),
        lifecycle_state: "Failed".to_string(),
        phase: "provider".to_string(),
        reason_code: "failed".to_string(),
        diagnostic: None,
        blocking_claim: None,
        provider_budget_consumed: true,
        provider_executions_consumed: 1,
        recovery_legal: false,
        recovery_reason: "generic".to_string(),
        legal_actions: Vec::new(),
        next_actions: Vec::new(),
    });

    make_provider_timeout_actionable(
        None,
        &mut report,
        &aggregate,
        &plan,
        "startup-without-output-run",
        Some(AgentTaskExecutionBudget::new(1, 1, 0)),
        false,
    );
    make_provider_rotation_actionable(None, &mut report, &aggregate, "startup-without-output-run");
    make_startup_without_output_actionable(
        None,
        &mut report,
        &aggregate,
        "startup-without-output-run",
    );

    assert_eq!(report.value.status.as_str(), "provider_failure");
    assert_eq!(
        report.value.terminal_failure_classification.as_deref(),
        Some("provider_startup_without_output")
    );
    assert_ne!(
        report.value.terminal_failure_classification.as_deref(),
        Some("provider_timeout")
    );
    let context = report
        .value
        .failure_context
        .expect("startup diagnostic context");
    assert_eq!(
        context.diagnostic.expect("diagnostic")["data"]["timeout_ms"],
        1_230_000
    );
    assert_eq!(
        context
            .legal_actions
            .iter()
            .map(|action| action.action.as_str())
            .collect::<Vec<_>>(),
        vec!["status", "diagnose"]
    );
    assert!(context
        .legal_actions
        .iter()
        .all(|action| !action.command.contains("--timeout-ms")));
}

#[test]
fn earlier_startup_liveness_diagnostic_does_not_overwrite_later_terminal_failure() {
    let plan = compile_options("later-terminal-failure")
        .identity
        .initial_plan;
    let mut aggregate = review_form_aggregate(&plan);
    aggregate.outcomes[0].status = crate::agent_task::AgentTaskOutcomeStatus::Failed;
    aggregate.outcomes[0].failure_classification =
        Some(crate::agent_task::AgentTaskFailureClassification::Stalled);
    aggregate.outcomes[0].diagnostics = vec![crate::agent_task::AgentTaskDiagnostic {
        class: "agent_task.provider_liveness_timeout".to_string(),
        message: "provider produced no observable progress before the liveness boundary"
            .to_string(),
        data: serde_json::json!({
            "deadline": "liveness",
            "stdout_bytes": 0,
            "stderr_bytes": 0,
            "runtime_progress_events": 0,
            "workspace_progress_events": 0,
        }),
    }];
    let mut later_failure = aggregate.outcomes[0].clone();
    later_failure.status = crate::agent_task::AgentTaskOutcomeStatus::Failed;
    later_failure.failure_classification =
        Some(crate::agent_task::AgentTaskFailureClassification::ExecutionFailed);
    later_failure.diagnostics.clear();
    aggregate.outcomes.push(later_failure);
    let mut report = ambient_cook_report(CookReportInput {
        cook_id: "later-terminal-failure".to_string(),
        status: CookStatus::ProviderFailure,
        disposition: CookDisposition::Terminal,
        attempts: Vec::new(),
        finalization: None,
        stop_reason: Some("later provider execution failed".to_string()),
        exit_code: 1,
        invocation_latest_run_id: Some("later-terminal-failure-run"),
    });
    report.value.terminal_phase = Some("provider".to_string());
    report.value.terminal_failure_classification = Some("provider_execution_failed".to_string());

    make_startup_without_output_actionable(
        None,
        &mut report,
        &aggregate,
        "later-terminal-failure-run",
    );

    assert_eq!(report.value.terminal_phase.as_deref(), Some("provider"));
    assert_eq!(
        report.value.terminal_failure_classification.as_deref(),
        Some("provider_execution_failed")
    );
    assert_eq!(
        report.value.stop_reason.as_deref(),
        Some("later provider execution failed")
    );
}

fn seed_missing_review_form_aggregate(run_id: &str, plan: &AgentTaskPlan) {
    use crate::agent_task::{AgentTaskOutcome, AgentTaskOutcomeStatus};
    use crate::agent_task_scheduler::{AgentTaskAggregate, AgentTaskAggregateTotals};

    let task = plan.tasks.first().expect("candidate plan has one task");
    agent_task_lifecycle::record_run_aggregate(
        run_id,
        plan,
        &AgentTaskAggregate {
            schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: plan.plan_id.clone(),
            totals: AgentTaskAggregateTotals {
                succeeded: 1,
                ..Default::default()
            },
            outcomes: vec![AgentTaskOutcome {
                task_id: task.task_id.clone(),
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("candidate prepared without review form".to_string()),
                metadata: serde_json::json!({ "model": task.executor.model() }),
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        },
    )
    .unwrap();
}

fn committed_fixture_candidate(
    root: &std::path::Path,
    run_id: &str,
) -> crate::agent_task::AgentTaskCandidate {
    std::fs::create_dir_all(root).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.name", "Test"],
        vec!["config", "user.email", "test@example.test"],
    ] {
        homeboy_test_support::git::output(root, &args);
    }
    std::fs::write(root.join("candidate.txt"), "old\n").unwrap();
    homeboy_test_support::git::output(root, &["add", "."]);
    homeboy_test_support::git::output(root, &["commit", "-qm", "base"]);
    let base = homeboy_test_support::git::output(root, &["rev-parse", "HEAD"]);
    std::fs::write(root.join("candidate.txt"), "new\n").unwrap();
    crate::agent_task_scheduler::candidate_from_workspace(root, &base, run_id, None)
        .unwrap()
        .unwrap()
}

fn seed_substantive_candidate_aggregate(
    run_id: &str,
    plan: &AgentTaskPlan,
    patch_path: &std::path::Path,
    patch: &str,
) {
    use crate::agent_task::{AgentTaskOutcome, AgentTaskOutcomeStatus};
    use crate::agent_task_scheduler::{AgentTaskAggregate, AgentTaskAggregateTotals};

    let task = plan.tasks.first().expect("candidate plan has one task");
    let candidate = patch
        .starts_with("diff --git ")
        .then(|| committed_fixture_candidate(&patch_path.with_extension("repo"), run_id));
    agent_task_lifecycle::record_run_aggregate(
        run_id,
        plan,
        &AgentTaskAggregate {
            schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: plan.plan_id.clone(),
            totals: AgentTaskAggregateTotals {
                succeeded: 1,
                ..Default::default()
            },
            outcomes: vec![AgentTaskOutcome {
                schema: crate::agent_task::AGENT_TASK_OUTCOME_SCHEMA.to_string(),
                task_id: task.task_id.clone(),
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: None,
                failure_classification: None,
                artifacts: Vec::new(),
                typed_artifacts: Vec::new(),
                evidence_refs: Vec::new(),
                diagnostics: Vec::new(),
                outputs: Value::Null,
                workflow: None,
                follow_up: None,
                metadata: serde_json::json!({ "model": task.executor.model() }),
                candidate,
                provider_readiness_routing: None,
                provider_readiness_exhaustion: None,
                gate_feedback_baseline: None,
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        },
    )
    .expect("persist candidate aggregate");
}

/// Seed a succeeded attempt whose harvested result is one immutable candidate
/// commit created in a fresh fixture repository at `candidate_repo`. No patch
/// artifact is recorded: the candidate commit is the only result.
fn seed_candidate_commit_aggregate(
    run_id: &str,
    plan: &AgentTaskPlan,
    candidate_repo: &std::path::Path,
) {
    let lifecycle_store =
        AgentTaskLifecycleStore::from_environment().expect("ambient lifecycle store");
    seed_candidate_commit_aggregate_in_store(&lifecycle_store, run_id, plan, candidate_repo);
}

fn seed_candidate_commit_aggregate_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    plan: &AgentTaskPlan,
    candidate_repo: &std::path::Path,
) {
    use crate::agent_task::{AgentTaskOutcome, AgentTaskOutcomeStatus};
    use crate::agent_task_scheduler::{AgentTaskAggregate, AgentTaskAggregateTotals};

    let task = plan.tasks.first().expect("candidate plan has one task");
    let candidate = committed_fixture_candidate(candidate_repo, run_id);
    lifecycle_store
        .record_run_aggregate(
            run_id,
            plan,
            &AgentTaskAggregate {
                schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
                plan_id: plan.plan_id.clone(),
                totals: AgentTaskAggregateTotals {
                    succeeded: 1,
                    ..Default::default()
                },
                outcomes: vec![AgentTaskOutcome {
                    task_id: task.task_id.clone(),
                    status: AgentTaskOutcomeStatus::Succeeded,
                    outputs: test_review_form_outputs(),
                    metadata: serde_json::json!({ "model": task.executor.model() }),
                    candidate: Some(candidate),
                    ..Default::default()
                }],
                events: Vec::new(),
                artifact_lineage: Vec::new(),
                child_runs: Vec::new(),
                artifact_bindings: Vec::new(),
                queue: Default::default(),
            },
        )
        .expect("persist candidate aggregate");
}

#[test]
fn cook_recovery_replays_compacted_runner_result_or_falls_back() {
    use crate::agent_task_service::{CookRecoveryPerformer, CookRecoveryReport, CookRecoveryStep};
    use agent_task_lifecycle::{RunnerContinuationProvider, RunnerContinuationTestGuard};
    use homeboy_core::api_jobs::{
        JobEvent, JobEventKind, JobStatus, JobStore, RunnerJobLogSnapshot,
    };
    use serde_json::json;

    struct Runner(Result<RunnerJobLogSnapshot>, Arc<AtomicUsize>);
    impl RunnerContinuationProvider for Runner {
        fn runner_job_log_snapshot(&self, runner: &str, job: &str) -> Result<RunnerJobLogSnapshot> {
            assert_eq!(runner, "fixture-lab");
            if let Ok(snapshot) = &self.0 {
                assert_eq!(job, snapshot.job.id.to_string());
            }
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.clone()
        }
        fn is_runner_connected(&self, _: &str) -> bool {
            true
        }
        fn run_continuation_exec(&self, _: &str, _: &str, _: &[String], _: &str) -> Result<i32> {
            unreachable!("replay only reads the runner job")
        }
    }
    #[derive(Default)]
    struct Recovery {
        continues: AtomicUsize,
        retries: AtomicUsize,
    }
    impl CookRecoveryPerformer for Recovery {
        fn admit_step(
            &self,
            report: &CookRecoveryReport,
            _: &crate::agent_task_service::CookRecoveryOverrides,
        ) -> Result<Option<Value>> {
            assert!(matches!(
                report.step,
                CookRecoveryStep::Continue { .. } | CookRecoveryStep::Regate
            ));
            let record = agent_task_lifecycle::exact_record(&report.run_id)?;
            assert!(record.candidate().is_some());
            self.continues.fetch_add(1, Ordering::SeqCst);
            Ok(Some(json!({"status": "admitted"})))
        }
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn retry(&self, run: &str) -> Result<(Value, i32)> {
            super::super::retry_admission(run)?;
            self.retries.fetch_add(1, Ordering::SeqCst);
            Ok((json!({"status": "queued"}), 0))
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
    }

    for failure in [
        None,
        Some("runner_job_not_retained"),
        Some("stdout_not_json"),
    ] {
        homeboy_core::test_support::with_isolated_home(|home| {
            // Keep the candidate local to the fixture's execution runner; this
            // test does not need the separate bundle fetch transport.
            let _runner = homeboy_core::test_support::EnvVarGuard::set(
                homeboy_core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV,
                "fixture-lab",
            );
            let cook_id = "cook-replay-compacted-result";
            let mut options =
                batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
            options.retry_policy.max_attempts = 2;
            persist_initial_recipe(&options).unwrap();
            super::super::materialize_initial_cook_attempt(&options).unwrap();
            let run_id = &options.identity.initial_run_id;
            let plan = &options.identity.initial_plan;
            let mut job = JobStore::default().create("agent-task");
            job.status = JobStatus::Succeeded;
            job.target_runner_id = Some("fixture-lab".into());
            job.event_count = 1;
            let job_id = job.id.to_string();
            agent_task_lifecycle::record_detached_lab_run(
                agent_task_lifecycle::DetachedLabRunRecord {
                    run_id,
                    runner_id: "fixture-lab",
                    runner_job_id: &job_id,
                    remote_workspace: "/runner/workspace",
                    remote_command: &["homeboy".into(), "agent-task".into()],
                },
            )
            .unwrap();
            let mut event = JobEvent {
                sequence: 1,
                job_id: job.id,
                kind: JobEventKind::Result,
                timestamp_ms: 2,
                message: None,
                data: Some(json!({"exit_code": 0, "stdout": "truncated=[REDACTED]"})),
            };
            agent_task_lifecycle::project_terminal_runner_result(
                run_id,
                &RunnerJobLogSnapshot {
                    job: job.clone(),
                    events: vec![event.clone()],
                },
            )
            .unwrap();
            let before = agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.compact_runner_job_result(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                );
                record.controller_record_for_test().result_projection = None;
            })
            .unwrap();
            assert!(before.state().is_terminal());
            assert!(!before
                .runner_job_terminal()
                .unwrap()
                .has_uncompacted_result());
            assert!(super::super::runner_reported_success(&before));
            let executions = before.provider_executions_consumed();
            let store = test_lifecycle_store();
            assert!(store
                .read_record_with_aggregate_bounded(run_id)
                .unwrap()
                .1
                .is_none());

            if failure.is_none() {
                let aggregate = crate::agent_task_scheduler::AgentTaskAggregate {
                    schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.into(),
                    plan_id: plan.plan_id.clone(),
                    totals: crate::agent_task_scheduler::AgentTaskAggregateTotals {
                        succeeded: 1,
                        ..Default::default()
                    },
                    outcomes: vec![crate::agent_task::AgentTaskOutcome {
                        task_id: plan.tasks[0].task_id.clone(),
                        status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
                        candidate: Some(committed_fixture_candidate(
                            &home.path().join("replayed-candidate"),
                            run_id,
                        )),
                        outputs: test_review_form_outputs(),
                        ..Default::default()
                    }],
                    events: vec![],
                    artifact_lineage: vec![],
                    child_runs: vec![],
                    artifact_bindings: vec![],
                    queue: Default::default(),
                };
                event.data = Some(json!({"exit_code": 0, "stdout": json!({
                    "schema": "homeboy/command-result/v3", "command": "agent-task", "operation": "run-plan",
                    "success": true, "data": aggregate,
                }).to_string()}));
            }
            let snapshot = RunnerJobLogSnapshot {
                job,
                events: vec![event],
            };
            let reads = Arc::new(AtomicUsize::new(0));
            let _runner = RunnerContinuationTestGuard::install(Box::new(Runner(
                if failure == Some("runner_job_not_retained") {
                    Err(Error::new(
                        homeboy_core::ErrorCode::RunnerJobLost,
                        "the job-owning daemon did not retain the exact job",
                        json!({"runner_job_absence": "ledger_absent"}),
                    ))
                } else {
                    Ok(snapshot)
                },
                reads.clone(),
            )));
            let performer = Recovery::default();
            let replay = CookRecoveryStep::ReplayRunnerResult {
                runner_id: "fixture-lab".into(),
                runner_job_id: job_id.clone(),
            };
            let (preflight, exit) = crate::agent_task_service::recover_cook(
                cook_id,
                crate::agent_task_service::CookRecoveryRequest {
                    preflight: true,
                    ..Default::default()
                },
                &performer,
            )
            .unwrap();
            assert_eq!(exit, 0, "{preflight:#?}");
            assert_eq!(preflight.step, replay);
            assert_eq!(
                serde_json::to_value(preflight).unwrap()["step"]["kind"],
                "replay_runner_result"
            );
            assert_eq!(reads.load(Ordering::SeqCst), 0);

            let (report, exit) =
                crate::agent_task_service::recover_cook(cook_id, Default::default(), &performer)
                    .unwrap();
            assert_eq!(exit, 0, "{report:#?}");
            let (record, aggregate) = store.read_record_with_aggregate_bounded(run_id).unwrap();
            assert_eq!(record.provider_executions_consumed(), executions);
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            if let Some(reason) = failure {
                assert_eq!(
                    report.step,
                    CookRecoveryStep::Retry {
                        replaces_checkpoint: false
                    }
                );
                assert_eq!(
                    report.result.unwrap()["runner_result_replay"]["failure"]["reason"],
                    reason
                );
                assert_eq!(
                    record
                        .controller_record()
                        .result_projection
                        .as_ref()
                        .unwrap()
                        .reason,
                    reason
                );
                assert!(aggregate.is_none());
                assert_eq!(performer.retries.load(Ordering::SeqCst), 1);
                assert_eq!(performer.continues.load(Ordering::SeqCst), 0);
            } else {
                assert_eq!(report.step, replay);
                assert!(aggregate.unwrap().outcomes[0].candidate.is_some());
                assert_eq!(performer.retries.load(Ordering::SeqCst), 0);
                assert_eq!(performer.continues.load(Ordering::SeqCst), 1);
                assert!(agent_task_lifecycle::replay_runner_result_in_store(
                    &store,
                    run_id,
                    "fixture-lab",
                    &job_id
                )
                .unwrap()
                .is_none());
                assert_eq!(store.read_record(run_id).unwrap().revision, record.revision);
            }
        });
    }
}

fn no_change_side_effects(
    promotions: Arc<AtomicUsize>,
    finalizations: Arc<AtomicUsize>,
) -> CookSideEffects<'static> {
    CookSideEffects::for_test(
        move |_, _, _| {
            promotions.fetch_add(1, Ordering::SeqCst);
            unreachable!("intentional no-change without a candidate must not promote")
        },
        move |_, _, _, _| {
            finalizations.fetch_add(1, Ordering::SeqCst);
            unreachable!("intentional no-change without a candidate must not finalize")
        },
    )
}

#[test]
fn recovery_resolves_batch_child_alias_through_canonical_reader() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-batch-child-recovery";
        let child_id = "wf-cook-batch-recovery-cook-i1-n1-a1";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook_id}-attempt-1-run");
        let run_id = options.identity.initial_run_id.clone();
        persist_initial_recipe(&options).expect("persist child Cook");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
            .expect("submit child attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            child_id,
            1,
            &run_id,
        )
        .expect("index printed child identity");
        let plan = crate::agent_task_service::plan_cook_recovery(child_id).expect("resolve child");
        assert_eq!(plan.cook_id, cook_id);
        assert_eq!(plan.run_id, run_id);
    });
}

/// #15294: an attempt Homeboy proved changed nothing ends, once the attempt
/// budget is spent, as a `no_changes` Cook that quotes the provider's final
/// message. It never finalizes, and the run does not read as a recoverable
/// candidate.
#[test]
fn verified_unchanged_attempt_ends_as_no_changes_with_the_provider_message() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-15294-unchanged";
        let run_id = format!("{cook_id}-attempt-1");
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.clone();
        options.finalization.no_finalize = false;
        options.retry_policy.max_attempts = 1;
        let task = &mut options.identity.initial_plan.tasks[0];
        task.policy.write = "patch".to_string();
        task.policy.apply = "manual".to_string();
        task.expected_artifacts = vec!["patch".to_string()];
        persist_initial_recipe(&options).expect("persist Cook recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
            .expect("submit Cook attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            &run_id,
        )
        .expect("record Cook attempt");
        let mut aggregate = review_form_aggregate(&options.identity.initial_plan);
        aggregate.outcomes[0].outputs["review_form"]["summary"] = serde_json::json!(
            "I read the issue, but the baseline import never ran, so I stopped without a code change."
        );
        aggregate.outcomes[0].metadata[crate::agent_task::HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY] =
            Value::Bool(true);
        let task_id = aggregate.outcomes[0].task_id.clone();
        agent_task_lifecycle::record_run_aggregate(
            &run_id,
            &options.identity.initial_plan,
            &aggregate,
        )
        .expect("persist unchanged attempt aggregate");

        let finalizations = Arc::new(AtomicUsize::new(0));
        let finalize_count = Arc::clone(&finalizations);
        let side_effects = CookSideEffects::for_test(
            move |lifecycle_store, _, run_id| {
                let mut report = promotion(run_id);
                report.status = AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges);
                report.source.task_id = task_id.clone();
                report.changed_files.clear();
                report.deterministic_gates.clear();
                report.gate_results.clear();
                lifecycle_store.record_promotion(
                    run_id,
                    serde_json::to_value(&report).expect("serialize promotion"),
                )?;
                Ok(report)
            },
            move |_, _, _, _| {
                finalize_count.fetch_add(1, Ordering::SeqCst);
                unreachable!("an unchanged attempt must not finalize")
            },
        );
        let result = run_cook(CookContext {
            side_effects: Some(side_effects),
            ..CookContext::new(options, Arc::new(UnusedExecutor))
        })
        .expect("terminal no-change Cook");

        assert_eq!(result.value.status.as_str(), "no_changes");
        assert_eq!(result.exit_code, 1);
        assert_eq!(finalizations.load(Ordering::SeqCst), 0);
        let reason = result.value.stop_reason.as_deref().unwrap_or_default();
        assert!(reason.contains("produced no change"), "{reason}");
        assert!(reason.contains("no gates ran"), "{reason}");
        assert!(
            reason.contains("provider's final message: I read the issue"),
            "{reason}"
        );
        let observed = cook_observation_in_store(&test_lifecycle_store(), cook_id)
            .expect("observe terminal Cook");
        assert_eq!(
            observed.state(),
            homeboy_lifecycle_contract::RunExecutionState::PartialFailure
        );
    });
}

#[test]
fn cook_promotion_failure_reports_cause_and_retains_successful_candidate() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let cook_id = "cook-promotion-failure-diagnostic";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        let run_id = options.identity.initial_run_id.clone();
        persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        seed_candidate_commit_aggregate(
            &run_id,
            &options.identity.initial_plan,
            &home.path().join("candidate-repo"),
        );
        let store = test_lifecycle_store();
        let candidate = store.read_aggregate(&run_id).unwrap().outcomes[0]
            .candidate
            .clone();
        assert!(candidate.is_some());
        let field = "promotion.workspace_path";
        let result = run_cook(CookContext {
            side_effects: Some(CookSideEffects::for_test(
                |_, _, _| {
                    Err(Error::invalid_argument(
                        field,
                        "destination is not a Git worktree: token=fixture-secret",
                    ))
                },
                |_, _, _, _| panic!("rejected promotion must not finalize"),
            )),
            ..CookContext::new(options, Arc::new(UnusedExecutor))
        })
        .unwrap();

        assert_eq!(result.exit_code, 1);
        let reason = result.value.stop_reason.as_deref().unwrap();
        assert!(reason.contains(field), "{reason}");
        assert!(
            reason.contains("destination is not a Git worktree"),
            "{reason}"
        );
        assert!(
            reason.contains(&format!("agent-task recover {run_id} --preflight")),
            "{reason}"
        );
        assert!(!reason.contains("fixture-secret"), "{reason}");
        let context = result.value.failure_context.unwrap();
        assert_eq!(context.phase, "promotion");
        assert_eq!(context.diagnostic.unwrap()["deepest_cause"]["field"], field);
        assert_eq!(
            store.read_aggregate(&run_id).unwrap().outcomes[0].candidate,
            candidate
        );
    });
}

#[test]
fn finalizing_cook_applies_intentional_no_change_policy() {
    for (case, input, expected) in [
        (
            "evidence investigation",
            (true, "investigation_only", false),
            (
                0,
                "intentional_no_change",
                homeboy_lifecycle_contract::RunExecutionState::Succeeded,
            ),
        ),
        (
            "change investigation",
            (false, "investigation_only", true),
            (
                1,
                "no_candidate",
                homeboy_lifecycle_contract::RunExecutionState::PartialFailure,
            ),
        ),
        (
            "already satisfied",
            (false, "already_satisfied", true),
            (
                0,
                "intentional_no_change",
                homeboy_lifecycle_contract::RunExecutionState::Succeeded,
            ),
        ),
        (
            "blocked candidate",
            (false, "blocked", true),
            (
                1,
                "no_candidate",
                homeboy_lifecycle_contract::RunExecutionState::PartialFailure,
            ),
        ),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (result, run_id, options) =
                run_intentional_no_change_cook(input.0, input.1, input.2);
            let stop_reason = result.value.stop_reason.clone();
            assert!(
                stop_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("Retain the review evidence.")),
                "{case}: {stop_reason:?}"
            );
            assert_eq!(result.exit_code, expected.0, "{case}");
            assert_eq!(result.value.status.as_str(), expected.1, "{case}");
            let record = agent_task_lifecycle::exact_record(&run_id).unwrap();
            assert_eq!(record.state(), expected.2, "{case}: durable terminal state");
            if input.1 == "blocked" {
                assert_eq!(
                    serde_json::to_value(record.terminal_outcome()).unwrap(),
                    serde_json::json!({"kind": "agent_declined"})
                );
                assert_eq!(
                    record.agent_blocked_next_action(),
                    Some("Retain the review evidence.")
                );
            }
            if expected.0 == 0 {
                let evidence = result.value.intentional_no_change.expect(case);
                assert_eq!(
                    evidence.declaration.next_action, "Retain the review evidence.",
                    "{case}"
                );
                assert!(evidence.review_form.is_some(), "{case}");
            } else {
                let context = result.value.failure_context.expect(case);
                assert_eq!(context.reason_code, "no_candidate", "{case}");
                assert!(
                    !context
                        .next_actions
                        .iter()
                        .any(|action| action.action == "resume"),
                    "{case}: refusal is terminal"
                );
            }
            let replay = run_cook(CookContext::new(options, Arc::new(UnusedExecutor))).expect(case);
            assert_eq!(
                (replay.exit_code, replay.value.status.as_str()),
                (expected.0, expected.1),
                "{case}: restart"
            );
            assert_eq!(
                replay.value.stop_reason, stop_reason,
                "{case}: a restart keeps the recorded reason"
            );
        });
    }
}

#[cfg(unix)]
#[test]
fn promotion_owner_liveness_decides_terminal_disposition() {
    for (case, live, expected) in [
        (
            "live owner",
            true,
            ("in_flight", CookDisposition::InFlight, 0),
        ),
        (
            "dead owner",
            false,
            ("durable_failure", CookDisposition::Terminal, 1),
        ),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (result, record) = resume_cook_behind_foreign_promotion_claim(live);
            assert_eq!(result.value.status.as_str(), expected.0, "{case}");
            assert_eq!(result.value.disposition, expected.1, "{case}");
            assert_eq!(result.exit_code, expected.2, "{case}");
            assert_eq!(record.controller_failure().is_none(), live, "{case}");
        });
    }
}

/// A successful runner job proves the provider ran even when the result
/// could not be projected and the local execution row is marked failed.
#[test]
fn unprojected_successful_runner_result_does_not_rerun_the_provider() {
    for state in [RunExecutionState::Succeeded, RunExecutionState::Failed] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut options = batch_cook_options(
                "cook-runner-result-not-projected",
                Arc::new(AcceptedDetachedAttemptDispatcher),
            );
            options.retry_policy.max_attempts = 2;
            let run_id = options.identity.initial_run_id.clone();
            persist_initial_recipe(&options).unwrap();
            agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
                .unwrap();
            agent_task_lifecycle::cancel_run(&run_id, Some("runner result projected")).unwrap();
            agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
                record.set_state_for_test(state);
                record.clear_cancellation_for_test();
                record.set_runner_status_for_test(homeboy_core::api_jobs::JobStatus::Succeeded);
                record.observe_runner_job_events(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    &[homeboy_core::api_jobs::JobEvent {
                        sequence: 1,
                        job_id: uuid::Uuid::nil(),
                        kind: homeboy_core::api_jobs::JobEventKind::Result,
                        timestamp_ms: 0,
                        message: None,
                        data: Some(serde_json::json!({"exit_code": 0, "stdout": "{unparseable"})),
                    }],
                );
            })
            .unwrap();
            let record = agent_task_lifecycle::reconcile_status(&run_id).unwrap();
            assert!(record.totals.is_none());

            let result = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
                .expect("Cook reports the unprojected runner result");

            assert_eq!(result.exit_code, 1);
            assert_eq!(result.value.status.as_str(), "pre_artifact_interruption");
            assert_eq!(
                result.value.terminal_phase.as_deref(),
                Some("runner_result_not_projected")
            );
            assert_eq!(result.value.latest_run_id.as_deref(), Some(run_id.as_str()));
            let recipe = super::super::load_recipe(&options.identity.cook_id).unwrap();
            assert_eq!(
                recipe.attempts.len(),
                1,
                "no successor attempt was appended"
            );
        });
    }
}

/// A resource-guard stop fails the Cook without attempting a transport retry.
#[test]
fn a_resource_guard_stop_before_the_aggregate_fails_the_attempt_without_transport_retry() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let mut options = batch_cook_options(
            "cook-resource-guard-pre-artifact",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.retry_policy.max_attempts = 2;
        let run_id = options.identity.initial_run_id.clone();
        persist_initial_recipe(&options).unwrap();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id)).unwrap();
        agent_task_lifecycle::cancel_run(&run_id, Some("runner job failed")).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
            record.set_state_for_test(RunExecutionState::Failed);
            record.clear_cancellation_for_test();
            record.set_runner_status_for_test(homeboy_core::api_jobs::JobStatus::Failed);
            record.metadata_for_test()["runner_failure_diagnostics"] = serde_json::json!({
                "exit_code": 137,
                "metrics": {
                    "isolation": "cgroup",
                    "guard_violation": {
                        "reason": "memory_limit_exceeded",
                        "message": "runner job cgroup hit its kernel limit",
                        "rss_bytes": 17_179_869_184_u64,
                        "rss_limit_bytes": 17_179_869_184_u64,
                        "process_count": 41,
                        "process_count_limit": 1024,
                        "top_processes": [
                            {"name": "rustc", "count": 30},
                            {"name": "cc", "count": 9}
                        ]
                    }
                }
            });
        })
        .unwrap();
        let record = agent_task_lifecycle::reconcile_status(&run_id).unwrap();
        assert!(record.totals.is_none());
        assert_eq!(
            pre_artifact_interruption_phase(&record),
            PreArtifactInterruptionPhase::BeforeProviderStart
        );

        let result = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("Cook reports the resource guard stop");

        assert_eq!(result.exit_code, 1);
        assert_eq!(
            result.value.terminal_phase.as_deref(),
            Some("resource_guard")
        );
        assert_eq!(
            result.value.terminal_failure_classification.as_deref(),
            Some("resource_guard.memory_limit_exceeded")
        );
        let stop_reason = result.value.stop_reason.as_deref().unwrap_or_default();
        assert!(
            stop_reason.contains("resource_guard.memory_limit_exceeded")
                && stop_reason.contains("rustc\u{d7}30, cc\u{d7}9"),
            "{stop_reason}"
        );
        assert_eq!(result.value.latest_run_id.as_deref(), Some(run_id.as_str()));
        assert_eq!(result.value.history_run_ids, vec![run_id.as_str()]);
        let recipe = super::super::load_recipe(&options.identity.cook_id).unwrap();
        assert_eq!(recipe.attempts.len(), 1, "no transport-retry replacement");
        assert!(agent_task_lifecycle::exact_record(&format!("{run_id}-transport-retry")).is_err());
    });
}

#[test]
fn pre_artifact_interruption_claim_is_restart_and_concurrent_controller_idempotent() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let mut options = batch_cook_options(
            "cook-pre-artifact-claim",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.retry_policy.max_attempts = 2;
        let run_id = options.identity.initial_run_id.clone();
        persist_initial_recipe(&options).unwrap();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id)).unwrap();
        agent_task_lifecycle::cancel_run(&run_id, Some("controller interrupted")).unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let mut controllers = Vec::new();
        for _ in 0..2 {
            let barrier = Arc::clone(&barrier);
            let cook_id = options.identity.cook_id.clone();
            let run_id = run_id.clone();
            let plan = options.identity.initial_plan.clone();
            controllers.push(std::thread::spawn(move || {
                barrier.wait();
                claim_pre_artifact_interruption_retry(&cook_id, 1, &run_id, &plan)
            }));
        }
        let results = controllers
            .into_iter()
            .map(|controller| controller.join().unwrap().unwrap())
            .collect::<Vec<_>>();
        // A concurrent observer may see the owner's fresh lease before it has
        // appended the immutable recipe entry. A restart converges through the
        // completed claim without creating a second attempt.
        let resumed = claim_pre_artifact_interruption_retry(
            &options.identity.cook_id,
            1,
            &run_id,
            &options.identity.initial_plan,
        )
        .unwrap()
        .unwrap();
        let mut stale_plan = options.identity.initial_plan.clone();
        stale_plan.metadata["captured_base"] = serde_json::json!("observed in another controller");
        let replayed_with_stale_plan = claim_pre_artifact_interruption_retry(
            &options.identity.cook_id,
            1,
            &run_id,
            &stale_plan,
        )
        .expect("completed claim uses durable receipt over a changed caller plan")
        .expect("same successor");
        assert_eq!(replayed_with_stale_plan, resumed);
        assert!(results.iter().flatten().all(|result| result == &resumed));
        assert_eq!(resumed.0, 2);
        let recipe = super::super::load_recipe(&options.identity.cook_id).unwrap();
        assert_eq!(recipe.attempts.len(), 2);
        assert_eq!(recipe.attempts[1].run_id, resumed.1);
        assert!(agent_task_lifecycle::read_aggregate(&run_id).is_err());
    });
}

#[test]
fn cook_spine_materializes_into_the_injected_stores_across_split_recipe_and_lifecycle_roots() {
    let recipe_context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_context = homeboy_core::test_support::HermeticTestContext::new();
    assert_ne!(recipe_context.data_dir(), lifecycle_context.data_dir());

    let recipe_store = CookRecipeStore::new(recipe_context.path_roots());
    let lifecycle_store = AgentTaskLifecycleStore::new(lifecycle_context.path_roots());

    let cook_id = "split-root-spine-cook";
    let run_id = "split-root-spine-run";
    let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    options.identity.initial_run_id = run_id.to_string();
    // The candidate-group preflight is the first purely local boundary the spine
    // reaches after materialization, so an ambiguous candidate group stops this
    // Cook exactly there. Everything past it — the runtime generation pin, the
    // dispatch loop's controller-plan and attempt writes — still reaches
    // process-global lifecycle state and is not part of this seam yet (#7505).
    let mut sibling = options.identity.initial_plan.tasks[0].clone();
    sibling.task_id = "sibling".to_string();
    options.identity.initial_plan.tasks.push(sibling);

    let error = run_cook_spine(
        CookStores {
            recipe: &recipe_store,
            lifecycle: &lifecycle_store,
        },
        options,
        Arc::new(UnusedExecutor),
        &mut CookSideEffects::new(|_, _, _, _| Ok(serde_json::json!({}))),
        None,
        false,
        false,
    )
    .expect_err("the spine stops at its candidate-group preflight");
    assert_eq!(error.details["field"], "group_key");

    // The recipe landed under the recipe root.
    assert!(recipe_store.recipe_exists(cook_id));
    assert_eq!(
        recipe_store
            .load_recipe(cook_id)
            .expect("read recipe in the recipe root")
            .attempts[0]
            .run_id,
        run_id
    );

    // The run record and the Cook index landed under the lifecycle root.
    assert_eq!(
        lifecycle_store
            .read_cook_index(cook_id)
            .expect("read cook index in the lifecycle root")
            .latest_run_id,
        run_id
    );
    assert_eq!(
        lifecycle_store
            .read_record(run_id)
            .expect("read run record in the lifecycle root")
            .run_id,
        run_id
    );
    assert!(lifecycle_store
        .run_dir(run_id)
        .starts_with(lifecycle_context.data_dir()));
    assert!(lifecycle_store
        .cook_dir(cook_id)
        .starts_with(lifecycle_context.data_dir()));

    // The negatives: neither root holds the other's durable state, so the
    // injected pair — not an ambient root — decided where every write went.
    let recipe_root_lifecycle_store = AgentTaskLifecycleStore::new(recipe_context.path_roots());
    assert!(!recipe_root_lifecycle_store
        .record_exists(run_id)
        .expect("no run record in the recipe root"));
    assert!(!recipe_root_lifecycle_store.cook_index_exists(cook_id));
    let lifecycle_root_recipe_store = CookRecipeStore::new(lifecycle_context.path_roots());
    assert!(!lifecycle_root_recipe_store.recipe_exists(cook_id));
}

/// Seed a Cook attempt whose provider ran once and whose gate-green candidate
/// was promoted, ready for a finalization that the moving base blocks.
fn seed_moving_base_attempt(
    cook_id: &str,
    run_id: &str,
) -> (CookRequest, AgentTaskPromotionReport) {
    seed_moving_base_attempt_with(cook_id, run_id, |_| {})
}

/// [`seed_moving_base_attempt`] with the recipe adjusted before it persists.
fn seed_moving_base_attempt_with(
    cook_id: &str,
    run_id: &str,
    configure: impl FnOnce(&mut CookRequest),
) -> (CookRequest, AgentTaskPromotionReport) {
    use crate::agent_task::{AgentTaskOutcome, AgentTaskOutcomeStatus};
    use crate::agent_task_scheduler::{
        AgentTaskAggregate, AgentTaskAggregateTotals, AgentTaskProgressEvent,
    };

    let mut options = batch_cook_options(
        cook_id,
        Arc::new(RecordingDetachedAttemptDispatcher {
            dispatches: Arc::new(AtomicUsize::new(0)),
        }),
    );
    options.identity.initial_run_id = run_id.to_string();
    options.finalization.no_finalize = false;
    options.provider_transport.provider_invocation =
        Some(homeboy_core::command_invocation::CommandInvocation {
            argv: vec!["fixture-provider".to_string()],
            ..Default::default()
        });
    options.gates = VerifyGateOptions {
        verify: vec!["public gate".to_string()],
        private_verify: vec!["private gate".to_string()],
        private_gate_reveal: crate::agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence,
        ..Default::default()
    };
    options.workspace.to_worktree = "homeboy@8058".to_string();
    configure(&mut options);
    persist_initial_recipe(&options).expect("persist moving-base recipe");
    agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id)).unwrap();
    agent_task_lifecycle::record_cook_attempt_in_store(
        &test_lifecycle_store(),
        &options.identity.cook_id,
        1,
        run_id,
    )
    .expect("index moving-base attempt");
    agent_task_lifecycle::record_run_aggregate(
        run_id,
        &options.identity.initial_plan,
        &AgentTaskAggregate {
            schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: options.identity.initial_plan.plan_id.clone(),
            totals: AgentTaskAggregateTotals {
                succeeded: 1,
                ..Default::default()
            },
            outcomes: vec![AgentTaskOutcome {
                task_id: "provider".to_string(),
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("provider dispatched once".to_string()),
                outputs: test_review_form_outputs(),
                metadata: serde_json::json!({ "model": "fixture-model" }),
                ..Default::default()
            }],
            events: vec![AgentTaskProgressEvent {
                task_id: "provider".to_string(),
                state: ControlPlaneState::Succeeded,
                attempt: 1,
                message: None,
            }],
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        },
    )
    .unwrap();
    let mut applied = promotion(run_id);
    applied.provenance["candidate"] =
        serde_json::json!({"kind":"git","fingerprint":{"tree":"before"}});
    agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&applied).unwrap())
        .unwrap();
    agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
        record.set_provider_execution_for_test(
            crate::agent_task_lifecycle::ProviderExecutionState::Succeeded,
        );
    })
    .unwrap();
    (options, applied)
}

fn delivery_of(run_id: &str) -> crate::agent_task_service::CookDelivery {
    agent_task_lifecycle::reconcile_status(run_id)
        .unwrap()
        .cook_delivery()
        .delivery()
        .expect("cook delivery record")
}

/// The root waits for terminal disposition; the attempt reports its own state.
#[test]
fn cook_root_waits_for_terminal_disposition_without_masking_attempt_state() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-observation-verification";
        let run_id = "cook-observation-verification-attempt-1";
        let (options, applied) = seed_moving_base_attempt(cook_id, run_id);
        let lifecycle_store = test_lifecycle_store();
        lifecycle_store
            .submit_plan_with_runtime_admission(&options.identity.initial_plan, cook_id, |_| {
                Ok(serde_json::json!({}))
            })
            .unwrap();
        let mut pending = applied.clone();
        pending.status = AgentTaskPromotionStatus::VerificationPending;
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(pending).unwrap())
            .unwrap();
        let report = run_cook(CookContext {
            side_effects: Some(CookSideEffects::for_test(
                move |store, _, id| {
                    let record = store.read_record(id).unwrap();
                    assert_eq!(
                        record.state(),
                        homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable
                    );
                    assert_eq!(store.read_aggregate(id).unwrap().totals.succeeded, 1);
                    assert_eq!(
                        super::super::recorded_promotion_report(record.cook_delivery())
                            .unwrap()
                            .unwrap()["status"],
                        "verification_pending"
                    );
                    let observation = store.open_observation_initialized().unwrap();
                    let root = observation.get_run(cook_id).unwrap().unwrap();
                    assert_eq!(root.status, "running");
                    assert!(root.finished_at.is_none());
                    let attempt = observation.get_run(run_id).unwrap().unwrap();
                    assert_eq!(attempt.status, "fail");
                    assert!(attempt.finished_at.is_some());
                    assert!(observation.phase_spans(cook_id).unwrap().spans.is_empty());
                    agent_task_lifecycle::record_promotion(
                        id,
                        serde_json::to_value(&applied).unwrap(),
                    )
                    .unwrap();
                    Ok(applied.clone())
                },
                |_, _, _, _| {
                    let receipt = serde_json::json!({"status":"review_ready", "run_id":run_id, "pr_url":"https://github.com/example/repo/pull/1"});
                    agent_task_lifecycle::record_cook_finalization_in_store(
                        &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
                        run_id,
                        receipt.clone(),
                    )?;
                    Ok(receipt)
                },
            )),
            ..CookContext::new(options, Arc::new(UnusedExecutor))
        })
        .unwrap();
        assert_eq!(report.exit_code, 0, "{report:#?}");
        let observation = lifecycle_store.open_observation_initialized().unwrap();
        for id in [cook_id, run_id] {
            let row = observation.get_run(id).unwrap().unwrap();
            assert_eq!(row.status, "pass");
            assert!(row.finished_at.is_some());
        }
        let spans = observation.phase_spans(cook_id).unwrap();
        assert_eq!(
            spans.spans.iter().filter(|span| span.id == "cook").count(),
            1
        );
    });
}

/// #20241: red gates on the last attempt end the Cook as `gate_failed`
/// naming the gate and its exit code. Finalization is never called, the
/// outcome is not a controller failure, and the Cook leaves `list --active`.
#[test]
fn red_gates_end_the_cook_gate_failed_without_finalizing_or_staying_active() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-20241-red-gates";
        let run_id = "cook-20241-red-gates-attempt-1";
        let (options, mut red) = seed_moving_base_attempt(cook_id, run_id);
        red.gate_results = vec![homeboy_core::gate::HomeboyGateResult::new(
            "gate-1",
            "gate-1",
            homeboy_core::gate::HomeboyGateKind::Command,
            homeboy_core::gate::HomeboyGateStatus::Failed,
        )
        .evidence(serde_json::json!({
            "exit_code": 101,
            "stderr": "thread 'runner::session' panicked at src/runner.rs:7",
        }))];
        let report = run_cook(CookContext {
            side_effects: Some(CookSideEffects::for_test(
                move |store, _, id| {
                    store.record_promotion(id, serde_json::to_value(&red).unwrap())?;
                    Ok(red.clone())
                },
                |_, _, _, _| panic!("red gates must never reach finalization"),
            )),
            ..CookContext::new(options, Arc::new(UnusedExecutor))
        })
        .expect("red gates are a Cook outcome, not a controller error");

        assert_eq!(report.value.status.as_str(), "gate_failed", "{report:#?}");
        assert_eq!(report.value.disposition, CookDisposition::Terminal);
        assert_eq!(report.exit_code, 1);
        let reason = report.value.stop_reason.as_deref().unwrap_or_default();
        assert!(reason.contains("gate-1"), "{reason}");
        assert!(reason.contains("exit 101"), "{reason}");
        assert!(
            !reason.contains("stopped after durable creation"),
            "{reason}"
        );

        let lifecycle_store = test_lifecycle_store();
        let attempt = lifecycle_store.read_record(run_id).unwrap();
        // The refusal keeps the red gate's output for review (#20461).
        let blocker = attempt
            .cook_delivery()
            .delivery()
            .and_then(|delivery| delivery.blocker)
            .expect("gate_failed blocker");
        assert!(
            blocker
                .output
                .as_deref()
                .is_some_and(|output| output.contains("panicked at src/runner.rs:7")),
            "{blocker:#?}"
        );
        assert!(attempt.controller_failure().is_none());
        assert!(attempt.state().is_terminal(), "{:?}", attempt.state());
        assert!(cook_observation_in_store(&lifecycle_store, cook_id)
            .unwrap()
            .state()
            .is_terminal());
        let active =
            super::super::cook_list::list_cooks(super::super::cook_list::CookListOptions {
                active: true,
                ..Default::default()
            })
            .expect("list active Cooks");
        assert_eq!(active.count, 0, "a gate-failed Cook leaves `list --active`");
    });
}

#[test]
fn terminal_cook_recovery_settles_rows_and_one_span_in_both_directions() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-terminal-recovery";
        let run_id = "cook-terminal-recovery-attempt-1";
        let (options, applied) = seed_moving_base_attempt(cook_id, run_id);
        let lifecycle_store = test_lifecycle_store();
        lifecycle_store
            .submit_plan_with_runtime_admission(&options.identity.initial_plan, cook_id, |_| {
                Ok(serde_json::json!({}))
            })
            .unwrap();
        let mut failed = applied.clone();
        failed.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
        failed.deterministic_gates[0].status = crate::agent_task_gate::AgentTaskGateStatus::Failed;
        failed.deterministic_gates[0].exit_code = 1;
        let mut origin = None;
        for (promotion, expected, exit_code) in [
            (failed.clone(), "fail", 1),
            (applied.clone(), "pass", 0),
            (applied, "pass", 0),
            (failed, "fail", 1),
        ] {
            if exit_code != 0 && origin.is_some() {
                agent_task_lifecycle::record_cook_finalization_in_store(
                    &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                        .expect("lifecycle store"),
                    run_id,
                    serde_json::json!({"status":"failed"}),
                )
                .unwrap();
            }
            agent_task_lifecycle::record_promotion(
                run_id,
                serde_json::to_value(&promotion).unwrap(),
            )
            .unwrap();
            let report = run_cook(CookContext {
                side_effects: Some(CookSideEffects::for_test(
                    move |_, _, _| Ok(promotion.clone()),
                    |_, _, _, _| {
                        let receipt = serde_json::json!({"status":"review_ready", "run_id":run_id, "pr_url":"https://github.com/example/repo/pull/1"});
                        agent_task_lifecycle::record_cook_finalization_in_store(&agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?, run_id, receipt.clone())?;
                        Ok(receipt)
                    },
                )),
                ..CookContext::new(options.clone(), Arc::new(UnusedExecutor))
            })
            .unwrap();
            assert_eq!(report.exit_code, exit_code, "{report:#?}");
            let observation = lifecycle_store.open_observation_initialized().unwrap();
            let mut ids = report.value.history_run_ids.clone();
            ids.extend(report.value.invocation_run_ids.iter().cloned());
            ids.extend([cook_id.to_string(), run_id.to_string()]);
            for id in ids {
                assert_eq!(
                    observation.get_run(&id).unwrap().unwrap().status,
                    expected,
                    "{id}"
                );
            }
            let spans = observation.phase_spans(cook_id).unwrap();
            let spans: Vec<_> = spans
                .spans
                .iter()
                .filter(|span| span.id == "cook")
                .collect();
            assert_eq!(spans.len(), 1);
            assert_eq!(
                spans[0].status == homeboy_engine_primitives::phase_timing::PhaseStatus::Failed,
                exit_code != 0
            );
            if let Some(start) = &origin {
                assert_eq!(&spans[0].started_at, start);
            } else {
                origin = Some(spans[0].started_at.clone());
            }
        }
    });
}

/// #18895: the terminal Cook outcome finalizes the native destination it
/// provisioned; a failed Cook's worktree stays preserved. #20074: a published
/// Cook's clean, fully-pushed worktree is removed at finalize, so its PR
/// branch is free to check out elsewhere.
#[test]
fn terminal_cook_finalizes_its_provisioned_destination_worktree() {
    use homeboy_core::{test_support, worktree};

    for (gate_green, local_change, disposition, removed) in [
        (true, None, "succeeded", true),
        (true, Some("dirty"), "succeeded", false),
        (true, Some("unpushed"), "succeeded", false),
        (false, None, "failed", false),
    ] {
        homeboy_core::test_support::with_isolated_home(|home| {
            let handle = "fixture@fix-issue-15775-fixture";
            let run_id = "cook-18895-attempt-1";
            let (mut options, mut promotion) = seed_moving_base_attempt("cook-18895", run_id);
            let (_repo, primary) = test_support::shared_committed_git_repo_fixture("fixture");
            let git = test_support::run_git_fixture_command;
            let remote = home.path().join("remote.git");
            git(&primary, &["init", "--bare", remote.to_str().unwrap()]);
            git(
                &primary,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            let destination = worktree::create(worktree::WorktreeCreateOptions {
                component_id: "fixture".into(),
                branch: "fix/issue-15775-fixture".into(),
                from: Some("main".into()),
                task_url: None,
                run_id: Some(run_id.into()),
                cleanup_policy: None,
                require_handoff_freshness: false,
                source_path: Some(primary.to_str().unwrap().into()),
            })
            .unwrap()
            .record;
            assert_eq!(destination.id, handle);
            let target = std::path::Path::new(&destination.worktree_path);
            std::fs::write(target.join("candidate.txt"), "candidate\n").unwrap();
            git(target, &["add", "candidate.txt"]);
            git(target, &["commit", "-m", "candidate"]);
            git(target, &["push", "-u", "origin", &destination.branch]);
            if let Some(change) = local_change {
                std::fs::write(target.join("candidate.txt"), change).unwrap();
                if change == "unpushed" {
                    git(target, &["commit", "-am", "local work"]);
                }
            }
            options.workspace.to_worktree = handle.to_string();
            if !gate_green {
                promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
                promotion.deterministic_gates[0].status =
                    crate::agent_task_gate::AgentTaskGateStatus::Failed;
                promotion.deterministic_gates[0].exit_code = 1;
            }
            let report = run_cook(CookContext {
                side_effects: Some(CookSideEffects::for_test(
                    move |_, _, _| Ok(promotion.clone()),
                    |_, _, _, _| {
                        let receipt = serde_json::json!({"status":"review_ready", "run_id":run_id, "pr_url":"https://github.com/example/repo/pull/1"});
                        agent_task_lifecycle::record_cook_finalization_in_store(&agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?, run_id, receipt.clone())?;
                        Ok(receipt)
                    },
                )),
                ..CookContext::new(options, Arc::new(UnusedExecutor))
            })
            .unwrap();
            assert_eq!(
                report.value.status.is_published(),
                gate_green,
                "{report:#?}"
            );

            let record = homeboy_core::worktree::resolve_if_present(handle)
                .unwrap()
                .expect("destination record");
            assert_eq!(record.terminal_disposition.as_deref(), Some(disposition));
            if removed {
                let operator_checkout = home.path().join("operator-checkout");
                git(
                    &primary,
                    &[
                        "worktree",
                        "add",
                        operator_checkout.to_str().unwrap(),
                        &record.branch,
                    ],
                );
                assert_eq!(record.state, worktree::TaskWorktreeState::Removed);
                assert!(!target.exists());
            } else {
                assert!(target.is_dir());
                assert_eq!(
                    record.cleanup_policy == worktree::CleanupPolicy::PreserveOnFailure,
                    !gate_green
                );
            }
        });
    }
}

#[path = "cook_tests/fixtures/publication.rs"]
mod publication;
use publication::{
    adopt_green_candidate_missing_review_form,
    adopt_green_candidate_missing_review_form_with_scope, exercise_real_git_base_advance,
    normal_cook_promotion_fixture, record_tracked_promotion_continuation,
    resume_cook_behind_foreign_promotion_claim, run_intentional_no_change_cook,
};

#[test]
fn normal_cook_promotion_uses_admitted_policy_evidence_after_policy_mutation() {
    normal_cook_promotion_fixture(false);
}

/// #19844: a Cook cancel fences a running terminal continuation: its live
/// gate is cancelled and its remaining gate never launches.
#[test]
fn cook_continuation_cancellation_stops_its_live_gate_and_launches_no_next_gate() {
    normal_cook_promotion_fixture(true);
}

/// #17675: a gate-green candidate publishes on the base its gates verified,
/// whether the base since advanced, advanced into the candidate's own file, or
/// was rewritten. Mergeability against the moved base is the PR's question:
/// delivery neither rebases nor regates, and records no blocker.
#[test]
fn a_moved_base_publishes_the_candidate_on_its_gated_base() {
    for (conflicting, rewritten) in [(false, false), (true, false), (false, true)] {
        exercise_real_git_base_advance(conflicting, rewritten);
    }
}

#[derive(Debug)]
struct AcceptedDetachedAttemptDispatcher;

impl AgentTaskCookAttemptDispatcher for AcceptedDetachedAttemptDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-detached" }))
    }

    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        agent_task_lifecycle::submit_plan(&plan, Some(run_id))?;
        agent_task_lifecycle::record_detached_lab_run(
            agent_task_lifecycle::DetachedLabRunRecord {
                run_id,
                runner_id: "fixture-lab",
                runner_job_id: "accepted-daemon-job",
                remote_workspace: "/runner/workspace",
                remote_command: &["homeboy".to_string(), "agent-task".to_string()],
            },
        )?;
        Ok(())
    }
}

#[derive(Debug)]
struct RecordingDetachedAttemptDispatcher {
    dispatches: Arc<AtomicUsize>,
}

/// Guard against a hang, not an expectation about speed: waits end as soon as
/// their event arrives. Shorter than the 120 s nextest limit, so a hang still
/// reports which event was missing.
const EVENT_HANG_GUARD: Duration = Duration::from_secs(60);

/// Wait for an event sent by a running Cook. Fails as soon as the Cook thread
/// ends without sending it.
fn await_cook_event<E, T>(
    events: &mpsc::Receiver<E>,
    cook: &std::thread::ScopedJoinHandle<'_, T>,
    expected: &str,
) -> E {
    let started = Instant::now();
    loop {
        // Read before receiving, so an event sent just before the thread ended
        // is still delivered.
        let cook_ended = cook.is_finished();
        match events.recv_timeout(Duration::from_millis(25)) {
            Ok(event) => return event,
            Err(error) => {
                assert!(!cook_ended, "Cook thread ended before: {expected}");
                assert!(
                    error == mpsc::RecvTimeoutError::Timeout
                        && started.elapsed() < EVENT_HANG_GUARD,
                    "{expected}: {error}"
                );
            }
        }
    }
}

#[derive(Debug)]
struct BlockingDetachedAttemptDispatcher {
    inner: RecordingDetachedAttemptDispatcher,
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl AgentTaskCookAttemptDispatcher for BlockingDetachedAttemptDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        self.inner.durable_recipe()
    }

    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        self.entered
            .send(())
            .expect("driver reached provider boundary");
        self.release
            .lock()
            .expect("release channel")
            .recv_timeout(EVENT_HANG_GUARD)
            .expect("release live driver");
        self.inner.dispatch_attempt(plan, run_id, baseline)
    }
}

impl AgentTaskCookAttemptDispatcher for RecordingDetachedAttemptDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-recording-detached" }))
    }

    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        agent_task_lifecycle::submit_plan(&plan, Some(run_id))?;
        agent_task_lifecycle::record_detached_lab_run(
            agent_task_lifecycle::DetachedLabRunRecord {
                run_id,
                runner_id: "fixture-lab",
                runner_job_id: "recording-daemon-job",
                remote_workspace: "/runner/workspace",
                remote_command: &["homeboy".to_string(), "agent-task".to_string()],
            },
        )?;
        Ok(())
    }
}

#[derive(Clone)]
pub(in crate::agent_task_service) struct UnusedExecutor;

impl AgentTaskExecutorAdapter for UnusedExecutor {
    fn execute(
        &self,
        _request: crate::agent_task::AgentTaskRequest,
        _context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        panic!("accepted detached attempts must remain daemon-owned")
    }
}

#[derive(Clone)]
struct ImmediateSuccessExecutor;

impl AgentTaskExecutorAdapter for ImmediateSuccessExecutor {
    fn execute(
        &self,
        request: crate::agent_task::AgentTaskRequest,
        _context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        crate::agent_task::AgentTaskOutcome {
            task_id: request.task_id,
            status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
            summary: Some("fixture provider succeeded".to_string()),
            ..Default::default()
        }
    }
}

#[derive(Clone)]
struct RecordingImmediateSuccessExecutor {
    starts: Arc<AtomicUsize>,
}

impl AgentTaskExecutorAdapter for RecordingImmediateSuccessExecutor {
    fn execute(
        &self,
        request: crate::agent_task::AgentTaskRequest,
        context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        self.starts.fetch_add(1, Ordering::SeqCst);
        ImmediateSuccessExecutor.execute(request, context)
    }
}

#[derive(Clone)]
struct TimeoutReviewFormExecutor;

impl AgentTaskExecutorAdapter for TimeoutReviewFormExecutor {
    fn execute(
        &self,
        request: crate::agent_task::AgentTaskRequest,
        _context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        assert_eq!(request.policy.write, "none");
        crate::agent_task::AgentTaskOutcome {
            task_id: request.task_id,
            status: crate::agent_task::AgentTaskOutcomeStatus::Timeout,
            summary: Some("review provider budget exhausted".to_string()),
            diagnostics: vec![crate::agent_task::AgentTaskDiagnostic {
                class: "agent_task.execution_budget_exhausted".to_string(),
                message: "review provider budget exhausted".to_string(),
                data: serde_json::json!({}),
            }],
            ..Default::default()
        }
    }
}

/// #17880: a form that fails only the title contract publishes a held draft
/// in the agent's own words, under a conventional title, without passing-gate logs or terminal escapes.
#[test]
fn cook_invalid_review_form_draft_carries_the_agent_form_not_placeholders() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().unwrap();
        let mut fixture = adopt_green_candidate_missing_review_form(
            temp.path(),
            "cook-17880-invalid-form",
            Arc::new(TimeoutReviewFormExecutor),
        );
        let run_id = fixture
            .result
            .as_ref()
            .expect("initial candidate publication")
            .value
            .latest_run_id
            .clone()
            .unwrap();
        let lifecycle = test_lifecycle_store();
        let plan = lifecycle.read_controller_plan(&run_id).unwrap();
        let mut aggregate = lifecycle.read_aggregate(&run_id).unwrap();
        aggregate.outcomes[0].outputs = serde_json::json!({"review_form": {
            "pr_title": "Preview sites: keep categories when pulling without backup",
            "summary": "Pull keeps the site's categories.",
            "what_changed": ["Restore categories after a pull without backup."],
            "completion": "complete"
        }});
        agent_task_lifecycle::record_run_aggregate(&run_id, &plan, &aggregate).unwrap();
        let mut options = batch_cook_options(
            "cook-17880-invalid-form",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.finalization.no_finalize = false;
        options.finalization.head = Some("fix/8058".to_string());
        // No operator title, as in Studio#5880: the form's title is the only one.
        options.finalization.title = String::new();
        let mut promotion = fixture.backend.synthetic_gate_proof.clone().unwrap();
        promotion.deterministic_gates[0].stdout =
            "\u{1b}[32m✓\u{1b}[39m 412 tests passed https://linear.app/private".to_string();
        // The form's prose title is not conventional, and no release type is
        // synthesized for it (#19674): publication asks for `--title`.
        let refused = publish_cook_candidate(
            &run_id,
            CookPublication::Automatic(&options, &promotion),
            &mut fixture.backend,
            test_publication_stores(
                &CookRecipeStore::from_current_data_root().unwrap(),
                &test_lifecycle_store(),
            ),
        )
        .expect_err("a non-conventional title must not be prefixed with `fix:`")
        .to_string();
        assert!(refused.contains("--title"), "{refused}");
        options.finalization.title =
            "fix(preview): keep categories when pulling without backup".to_string();
        let receipt = publish_cook_candidate(
            &run_id,
            CookPublication::Automatic(&options, &promotion),
            &mut fixture.backend,
            test_publication_stores(
                &CookRecipeStore::from_current_data_root().unwrap(),
                &test_lifecycle_store(),
            ),
        )
        .expect("an invalid form still publishes the green candidate as a draft");
        assert_eq!(receipt["status"], "draft_published");
        assert!(fixture.backend.draft);
        assert_eq!(
            fixture.backend.title,
            "fix(preview): keep categories when pulling without backup"
        );
        let body = &fixture.backend.body;
        assert!(
            body.contains("Pull keeps the site's categories.")
                && body.contains("Restore categories"),
            "{body}"
        );
        assert!(
            !body.contains('\u{1b}') && !body.contains("linear.app"),
            "{body}"
        );
        assert!(
            body.contains("Review form unavailable:")
                && body.contains("pr_title must be a conventional commit subject"),
            "{body}"
        );
    });
}

/// The provider-shaped review timeout from #17361: supervision kills the
/// review after `timeout_ms` and classifies it as a provider timeout.
#[derive(Clone)]
struct SupervisedReviewTimeoutExecutor;

impl AgentTaskExecutorAdapter for SupervisedReviewTimeoutExecutor {
    fn execute(
        &self,
        request: crate::agent_task::AgentTaskRequest,
        _context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        assert_eq!(request.policy.write, "none");
        crate::agent_task::AgentTaskOutcome {
            task_id: request.task_id,
            status: crate::agent_task::AgentTaskOutcomeStatus::Timeout,
            failure_classification: Some(
                crate::agent_task::AgentTaskFailureClassification::Timeout,
            ),
            summary: Some("timeout: provider exceeded timeout_ms=900000".to_string()),
            diagnostics: vec![crate::agent_task::AgentTaskDiagnostic {
                class: "agent_task.provider_timeout".to_string(),
                message: "provider exceeded timeout_ms=900000".to_string(),
                data: serde_json::json!({ "timeout_ms": 900000 }),
            }],
            ..Default::default()
        }
    }
}

/// #17651: a review that times out on a candidate that passed every
/// deterministic gate publishes that candidate as a draft marked
/// a review-form gap; it neither re-requests the form nor ends the Cook.
#[test]
fn cook_delivery_review_timeout_publishes_gate_green_candidate_marked_review_unavailable() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().unwrap();
        let fixture = adopt_green_candidate_missing_review_form(
            temp.path(),
            "cook-17651-review-timeout",
            Arc::new(SupervisedReviewTimeoutExecutor),
        );
        assert_eq!(fixture.backend.title, "fix(cook): batch cook");
        let result = fixture
            .result
            .expect("a review timeout must not end the Cook");
        assert_eq!(result.exit_code, 0, "{:?}", result.value);
        assert_eq!(result.value.status.as_str(), "draft_published");
        assert!(fixture.backend.draft);
        assert!(
            fixture.backend.body.contains("Review form unavailable: missing review_form output; completion not assessed; deterministic gates passed"),
            "{}",
            fixture.backend.body
        );
        assert!(fixture.backend.pushed && fixture.backend.created);
        // The draft publishes exactly the gated candidate's tree.
        let published = fixture
            .backend
            .committed_sha
            .as_deref()
            .expect("published commit");
        let tree = |sha: &str| {
            homeboy_core::git::run_git(
                &temp.path().join("target"),
                &["rev-parse", &format!("{sha}^{{tree}}")],
                "read tree",
            )
            .unwrap()
        };
        assert_eq!(tree(published), tree(&fixture.candidate));
    });
}

#[derive(Clone)]
struct ReviewFormOnlyExecutor;

impl AgentTaskExecutorAdapter for ReviewFormOnlyExecutor {
    fn execute(
        &self,
        request: crate::agent_task::AgentTaskRequest,
        _context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        assert!(
            request.policy.permits_workspace_read_tool(),
            "the form-only remediation must be able to inspect the authenticated candidate"
        );
        assert_eq!(request.policy.write, "none");
        crate::agent_task::AgentTaskOutcome {
            task_id: request.task_id,
            status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
            summary: Some("review form emitted without modifying the candidate".to_string()),
            outputs: test_review_form_outputs(),
            metadata: serde_json::json!({ "model": request.executor.model() }),
            ..Default::default()
        }
    }
}

#[derive(Clone)]
struct TerminalSuccessExecutor;

impl AgentTaskExecutorAdapter for TerminalSuccessExecutor {
    fn execute(
        &self,
        request: crate::agent_task::AgentTaskRequest,
        _context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        crate::agent_task::AgentTaskOutcome {
            task_id: request.task_id,
            status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
            summary: Some("terminal retry fixture succeeded".to_string()),
            ..Default::default()
        }
    }
}

#[derive(Debug)]
struct BatchAttemptDispatcher {
    barrier: Arc<Barrier>,
    entered: Arc<AtomicUsize>,
    fail: bool,
}

#[derive(Debug)]
struct AdmissionFailingAttemptDispatcher {
    message: &'static str,
    runtime_recovery: Option<agent_task_lifecycle::AgentTaskLabRuntimeRecovery>,
    phase: &'static str,
    retryable: bool,
}

#[derive(Debug)]
struct RetryableTransportFailingAttemptDispatcher {
    dispatches: Arc<AtomicUsize>,
    runner_jobs_created: Arc<AtomicUsize>,
}

/// Detached dispatcher that accepts the attempt and records the workspace
/// root it was handed, like Lab staging which reads it after return (#15815).
#[derive(Debug)]
struct BaselineCapturingDetachedDispatcher {
    roots: Arc<Mutex<Vec<String>>>,
}

impl AgentTaskCookAttemptDispatcher for BaselineCapturingDetachedDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-baseline-capturing-detached" }))
    }

    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        if let Some(root) = plan.tasks[0].workspace.root.clone() {
            self.roots.lock().expect("roots").push(root);
        }
        agent_task_lifecycle::submit_plan(&plan, Some(run_id))?;
        agent_task_lifecycle::record_detached_lab_run(
            agent_task_lifecycle::DetachedLabRunRecord {
                run_id,
                runner_id: "fixture-lab",
                runner_job_id: "baseline-capturing-job",
                remote_workspace: "/runner/workspace",
                remote_command: &["homeboy".to_string(), "agent-task".to_string()],
            },
        )?;
        Ok(())
    }
}

/// Fails dispatch with each queued error in turn, then accepts the attempt.
#[derive(Debug)]
struct TransientThenAcceptedDispatcher {
    failures: Mutex<Vec<Error>>,
    dispatched_run_ids: Mutex<Vec<String>>,
}

impl AgentTaskCookAttemptDispatcher for TransientThenAcceptedDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-transient-then-accepted" }))
    }

    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        self.dispatched_run_ids
            .lock()
            .expect("run ids")
            .push(run_id.to_string());
        let mut failures = self.failures.lock().expect("failures");
        if !failures.is_empty() {
            return Err(failures.remove(0));
        }
        agent_task_lifecycle::submit_plan(&plan, Some(run_id))?;
        agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
            run_id,
            runner_id: "fixture-lab",
            runner_job_id: "accepted-daemon-job",
            remote_workspace: "/runner/workspace",
            remote_command: &["homeboy".to_string(), "agent-task".to_string()],
        })
        .map(|_| ())
    }
}

#[derive(Debug)]
struct FlakyPreparationDispatcher {
    failures_remaining: AtomicUsize,
}

#[derive(Debug)]
struct PinOrderingDispatcher {
    observed_pin_during_preparation: Arc<AtomicBool>,
}

impl AgentTaskCookAttemptDispatcher for PinOrderingDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-pin-ordering" }))
    }

    fn prepare_for_cook(&self) -> Result<()> {
        let pins = homeboy_core::paths::runtime_promotion_dir()?.join("pins");
        let pin_exists = pins.exists()
            && std::fs::read_dir(pins)
                .map(|entries| entries.flatten().next().is_some())
                .unwrap_or(false);
        self.observed_pin_during_preparation
            .store(pin_exists, Ordering::SeqCst);
        Ok(())
    }

    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        agent_task_lifecycle::submit_plan(&plan, Some(run_id))?;
        agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
            run_id,
            runner_id: "fixture-lab",
            runner_job_id: "accepted-daemon-job",
            remote_workspace: "/runner/workspace",
            remote_command: &["homeboy".to_string(), "agent-task".to_string()],
        })
        .map(|_| ())
    }
}

#[test]
fn cook_runtime_admission_projects_waiting_owner_and_rejects_duplicate_resume() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = batch_cook_options(
            "cook-runtime-admission-wait",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        let lifecycle_store = test_lifecycle_store();
        agent_task_lifecycle::submit_plan(
            &options.identity.initial_plan,
            Some(&options.identity.initial_run_id),
        )
        .expect("materialize Cook lifecycle record");
        let mut owner = runtime_admission_owner_process();
        let (event_tx, event_rx) = mpsc::channel();
        let observer = move |event: &CookProgressEvent<'_>| {
            if event.phase == "runtime_promotion_wait" {
                event_tx
                    .send((event.phase.to_string(), event.detail.map(str::to_string)))
                    .expect("report runtime admission wait");
            }
            Ok(())
        };

        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                admit_cook_runtime_generation(
                    &lifecycle_store,
                    Some(&observer),
                    &options.identity.cook_id,
                    &options.identity.initial_run_id,
                )
            });
            let (phase, detail) = await_cook_event(
                &event_rx,
                &first,
                "Cook publishes a durable runtime admission wait",
            );
            assert_eq!(phase, "runtime_promotion_wait");
            assert!(detail
                .as_deref()
                .is_some_and(|detail| detail.contains("process promotion owner")));
            let record = lifecycle_store
                .read_record(&options.identity.initial_run_id)
                .expect("read waiting Cook record");
            let progress = record.cook_progress().expect("wait progress");
            assert_eq!(progress.phase, "runtime_promotion_wait");
            assert!(progress
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("pid")));

            let duplicate = admit_cook_runtime_generation(
                &lifecycle_store,
                None,
                &options.identity.cook_id,
                &options.identity.initial_run_id,
            )
            .expect_err("a live Cook waiter refuses duplicate resume");
            assert_eq!(
                duplicate.details["queue_state"],
                "duplicate_cook_admission_refused"
            );

            let release = homeboy_core::paths::runtime_promotion_dir()
                .expect("runtime promotion directory")
                .join("runtime-admission-test-release");
            std::fs::write(release, b"release").expect("release runtime owner");
            first
                .join()
                .expect("first Cook admission joins")
                .expect("first Cook admission succeeds after release");
        });
        owner.wait().expect("runtime owner exits");
    });
}

#[test]
fn executed_attempt_waits_out_short_runtime_owner_instead_of_failing_at_zero_ms() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = batch_cook_options(
            "executed-attempt-runtime-pin-wait",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        let run_id = options.identity.initial_run_id.clone();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
            .expect("materialize Cook lifecycle record");
        agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
            record.set_provider_execution_for_test(
                crate::agent_task_lifecycle::ProviderExecutionState::Succeeded,
            );
        })
        .expect("record the consumed provider execution");
        let lifecycle_store = test_lifecycle_store();
        let mut owner = runtime_admission_owner_process();
        let release = homeboy_core::paths::runtime_promotion_dir()
            .expect("runtime promotion directory")
            .join("runtime-admission-test-release");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(release, b"release").expect("release runtime owner");
        });

        let pin = super::super::execution_step::pin_execution_generation_or_defer(
            &lifecycle_store,
            &run_id,
        )
        .expect("an executed attempt waits for a short-lived owner");
        assert!(
            pin.is_some(),
            "the executed attempt is pinned, not deferred"
        );
        let record = lifecycle_store.read_record(&run_id).expect("read record");
        assert!(
            serde_json::to_value(record.execution_scheduling()).unwrap()["runtime_deferred"]
                .is_null()
        );

        releaser.join().expect("release thread joins");
        owner.wait().expect("runtime owner exits");
    });
}

#[test]
fn cook_runtime_admission_cancellation_stops_wait_before_provider_execution() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = batch_cook_options(
            "cook-runtime-admission-cancel",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        let lifecycle_store = test_lifecycle_store();
        agent_task_lifecycle::submit_plan(
            &options.identity.initial_plan,
            Some(&options.identity.initial_run_id),
        )
        .expect("materialize Cook lifecycle record");
        let mut owner = runtime_admission_owner_process();
        let (event_tx, event_rx) = mpsc::channel();
        let observer = move |event: &CookProgressEvent<'_>| {
            if event.phase == "runtime_promotion_wait" {
                event_tx.send(()).expect("report cancellation wait");
            }
            Ok(())
        };

        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                admit_cook_runtime_generation(
                    &lifecycle_store,
                    Some(&observer),
                    &options.identity.cook_id,
                    &options.identity.initial_run_id,
                )
            });
            await_cook_event(&event_rx, &first, "Cook reaches cancellable runtime wait");
            agent_task_lifecycle::cancel_run_in_store(
                &lifecycle_store,
                &options.identity.initial_run_id,
                Some("test cancellation during runtime admission"),
            )
            .expect("cancel waiting Cook");
            let error = first
                .join()
                .expect("cancelled Cook admission joins")
                .expect_err("cancelled Cook does not acquire a generation pin");
            assert_eq!(
                error.details["queue_state"],
                "cancelled_waiting_for_admission_lock"
            );
            assert_eq!(
                lifecycle_store
                    .read_record(&options.identity.initial_run_id)
                    .expect("cancelled Cook record")
                    .state(),
                RunExecutionState::Cancelled
            );
            let release = homeboy_core::paths::runtime_promotion_dir()
                .expect("runtime promotion directory")
                .join("runtime-admission-test-release");
            std::fs::write(release, b"release").expect("release runtime owner");
        });
        owner.wait().expect("runtime owner exits");
    });
}

fn runtime_admission_owner_process() -> std::process::Child {
    let mut child = Command::new(std::env::current_exe().expect("resolve test executable"))
        .args([
            "--ignored",
            "--exact",
            "agent_task_service::cook::tests::runtime_admission_owner_process_child",
        ])
        .spawn()
        .expect("start runtime admission owner");
    // The lease directory appears before the owner holds the admission lock, so
    // wait for the owner to report that acquisition finished.
    let ready = homeboy_core::paths::runtime_promotion_dir()
        .expect("runtime promotion directory")
        .join("runtime-admission-test-ready");
    let started = Instant::now();
    while !ready.exists() {
        assert!(
            child.try_wait().expect("inspect runtime owner").is_none(),
            "runtime admission owner exited before acquiring the lease"
        );
        assert!(
            started.elapsed() < EVENT_HANG_GUARD,
            "runtime admission owner did not acquire lease"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    child
}

#[test]
#[ignore = "invoked by runtime Cook admission test"]
fn runtime_admission_owner_process_child() {
    let _lease = homeboy_core::runtime_promotion::acquire("process promotion owner", "controller")
        .expect("runtime owner acquires lease");
    let promotion_dir =
        homeboy_core::paths::runtime_promotion_dir().expect("runtime promotion directory");
    std::fs::write(promotion_dir.join("runtime-admission-test-ready"), b"ready")
        .expect("report acquired runtime lease");
    let release = promotion_dir.join("runtime-admission-test-release");
    while !release.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl AgentTaskCookAttemptDispatcher for FlakyPreparationDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-flaky-preparation" }))
    }

    fn prepare_for_cook(&self) -> Result<()> {
        if self.failures_remaining.fetch_sub(1, Ordering::SeqCst) > 0 {
            return Err(Error::new(
                homeboy_core::ErrorCode::RunnerControllerDisconnected,
                "fixture runner is unavailable",
                Value::Null,
            )
            .with_retryable(true));
        }
        Ok(())
    }

    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        agent_task_lifecycle::submit_plan(&plan, Some(run_id))?;
        agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
            run_id,
            runner_id: "fixture-lab",
            runner_job_id: "accepted-daemon-job",
            remote_workspace: "/runner/workspace",
            remote_command: &["homeboy".to_string(), "agent-task".to_string()],
        })
        .map(|_| ())
    }
}

impl AgentTaskCookAttemptDispatcher for AdmissionFailingAttemptDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-admission-failure" }))
    }

    fn pre_execution_failure_phase(&self) -> &'static str {
        self.phase
    }

    fn dispatch_attempt(
        &self,
        _plan: AgentTaskPlan,
        _run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        let mut error = Error::validation_invalid_argument(
            "controller_admission",
            self.message,
            Some("fixture controller diagnostics".to_string()),
            None,
        );
        if let Some(recovery) = &self.runtime_recovery {
            error.details["lab_handoff_runtime_recovery"] =
                serde_json::to_value(recovery).expect("runtime recovery serializes");
        }
        if self.retryable {
            // Only runner-side mechanics earn a transport retry (#18454).
            error.code = homeboy_core::ErrorCode::RunnerControllerDisconnected;
            error = error.with_retryable(true);
        }
        Err(error)
    }
}

impl AgentTaskCookAttemptDispatcher for RetryableTransportFailingAttemptDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-retryable-transport-failure" }))
    }

    fn dispatch_attempt(
        &self,
        _plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_runner_binding_for_test(Some("fixture-lab"), None);
        })?;
        let io_error = std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "Authorization: Bearer fixture-preacceptance-secret",
        );
        let error = Error::internal_io(
            io_error.to_string(),
            Some("submit selected Lab runner job".to_string()),
        )
        .with_source(io_error)
        .with_retryable(true);
        debug_assert_eq!(self.runner_jobs_created.load(Ordering::SeqCst), 0);
        Err(preacceptance_transport_error(
            run_id,
            "fixture-lab",
            LabTransportOperation::DispatchCookAttempt,
            LabJobAcceptanceDisposition::NoJobAccepted,
            error,
        ))
    }
}

impl AgentTaskCookAttemptDispatcher for BatchAttemptDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-batch" }))
    }

    fn dispatch_attempt(
        &self,
        _plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.barrier.wait();
        if self.fail {
            return Err(Error::validation_invalid_argument(
                "dispatch",
                "fixture dispatch failure",
                None,
                None,
            ));
        }
        agent_task_lifecycle::record_detached_lab_run(
            agent_task_lifecycle::DetachedLabRunRecord {
                run_id,
                runner_id: "fixture-lab",
                runner_job_id: "fixture-job",
                remote_workspace: "/runner/workspace",
                remote_command: &["homeboy".to_string(), "agent-task".to_string()],
            },
        )?;
        Ok(())
    }
}

fn batch_cook_options(
    cook_id: &str,
    dispatcher: Arc<dyn AgentTaskCookAttemptDispatcher>,
) -> CookRequest {
    CookRequest {
        identity: CookIdentity {
            cook_id: cook_id.to_string(),
            initial_run_id: format!("{cook_id}-run"),
            initial_plan: AgentTaskPlan::new(
                cook_id,
                vec![AgentTaskRequest {
                    schema: crate::agent_task::AGENT_TASK_REQUEST_SCHEMA.to_string(),
                    task_id: "provider".to_string(),
                    group_key: None,
                    parent_plan_id: None,
                    executor: AgentTaskExecutor {
                        backend: "fixture".to_string(),
                        selector: None,
                        runtime_selection: None,
                        required_capabilities: Vec::new(),
                        secret_env: Vec::new(),
                        model: None,
                        config: Value::Null,
                    },
                    instructions: "complete the task".to_string(),
                    inputs: Value::Null,
                    source_refs: Vec::new(),
                    workspace: AgentTaskWorkspace::default(),
                    component_contracts: Vec::new(),
                    policy: AgentTaskPolicy::default(),
                    limits: AgentTaskLimits::default(),
                    expected_artifacts: Vec::new(),
                    artifact_declarations: Vec::new(),
                    output_declarations: Vec::new(),
                    runtime_tools: Vec::new(),
                    metadata: Value::Null,
                    provider_readiness_routing: None,
                    cook_baseline: None,
                }],
            ),
        },
        workspace: CookWorkspace {
            to_worktree: format!("fixture@{cook_id}"),
            source_worktree_path: None,
            task_base_sha: None,
            source_refs: Vec::new(),
        },
        provider_transport: CookProviderTransport {
            provider_invocation: None,
            attempt_dispatcher: Some(dispatcher),
        },
        retry_policy: CookRetryPolicy { max_attempts: 1 },
        finalization: CookFinalization {
            publish_mode: Default::default(),
            publish_incomplete_draft: false,
            no_finalize: true,
            draft_pr: false,
            base: "main".to_string(),
            head: None,
            title: "fix(cook): batch cook".to_string(),
            commit_message: "test".to_string(),
            protected_branches: Vec::new(),
        },
        gates: VerifyGateOptions::default(),
        harvest_context: Default::default(),
    }
}

pub(crate) fn compile_options(cook_id: &str) -> CookRequest {
    batch_cook_options(
        cook_id,
        Arc::new(BatchAttemptDispatcher {
            barrier: Arc::new(Barrier::new(1)),
            entered: Arc::new(AtomicUsize::new(0)),
            fail: false,
        }),
    )
}

fn compile_command(
    backend: &str,
    model: Option<&str>,
) -> crate::agent_task_dispatch_service::AgentTaskDispatchCommand {
    crate::agent_task_dispatch_service::AgentTaskDispatchCommand {
        prompt: Some("compile this Cook".to_string()),
        backend: Some(backend.to_string()),
        model: model.map(str::to_string),
        ..Default::default()
    }
}

fn compile_provider(
    id: &str,
    backend: &str,
) -> crate::agent_task_provider::AgentTaskExecutorProvider {
    serde_json::from_value(serde_json::json!({ "id": id, "backend": backend }))
        .expect("provider fixture")
}

#[test]
fn compile_cook_refuses_when_no_provider_is_ready() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let fake = crate::agent_task_provider::test_pi::FakePi::with_probes(
            "exit 1",
            "echo test-pi",
            "echo 'no models available'",
        );
        let mut provider = compile_provider("ready.provider", "ready");
        provider
            .provider_defaults
            .insert("pi".into(), fake.config());
        let mut command = compile_command("ready", Some("test/model"));
        command.core.provider_config = Some(fake.config().to_string());
        let request =
            crate::agent_task_dispatch_service::resolve_dispatch_request(command).unwrap();
        let error = crate::agent_task_provider::admit_plan_provider_dispatchability(
            &crate::agent_task_dispatch_plan::build_dispatch_plan(&request).unwrap(),
            &crate::agent_task_provider::AgentTaskProviderCatalog {
                providers: vec![provider],
                ..Default::default()
            },
            &mut crate::agent_task_provider::ProviderRuntimeReadinessCache::isolated(),
            None,
        )
        .expect_err("a model-less Pi must reject admission");
        assert!(error.to_string().contains("auth_failure"), "{error}");
    });
}

#[test]
fn compiled_cook_binds_and_executes_the_first_ready_production_provider_route() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("tempdir");
        let marker = temp.path().join("executed.json");
        let fake = crate::agent_task_provider::test_pi::FakePi::with_probes(
            &format!(
                "while [ \"$1\" != --model ]; do shift; done; printf '{{\"model\":\"%s\",\"config\":%s}}' \"$2\" \"$HOMEBOY_AGENT_TASK_EXECUTOR_CONFIG_JSON\" > '{}'; {}",
                marker.display(),
                crate::agent_task_provider::test_pi::FakePi::answer("ready fallback executed")
            ),
            "printf 'test-pi\\n'",
            "printf 'test fallback\\n'",
        );
        let provider = fake.provider();
        let catalog = crate::agent_task_provider::AgentTaskProviderCatalog {
            providers: vec![provider],
            ..Default::default()
        };
        let mut command = compile_command("pi", None);
        command.core.provider_config = Some(fake.config().to_string());
        command.core.resolved_provider_policy = Some(
            crate::agent_task_dispatch_service::ResolvedAgentTaskProviderPolicy {
                backend: "pi".to_string(),
                selector: None,
                model: None,
                rotation: Some(AgentTaskProviderRotationPolicy {
                    entries: vec![
                        AgentTaskProviderRotationEntry {
                            model: Some("test/model".to_string()),
                            ..Default::default()
                        },
                        AgentTaskProviderRotationEntry {
                            model: Some("test/fallback".to_string()),
                            provider_config: serde_json::json!({ "account": "ready-account" }),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
                rotation_starts_with_first_entry: true,
                retry: Default::default(),
                liveness_timeout_ms: None,
            },
        );
        let request =
            crate::agent_task_dispatch_service::resolve_dispatch_request(command).unwrap();
        let mut plan = crate::agent_task_provider::admit_plan_provider_dispatchability(
            &crate::agent_task_dispatch_plan::build_dispatch_plan(&request).unwrap(),
            &catalog,
            &mut crate::agent_task_provider::ProviderRuntimeReadinessCache::default(),
            None,
        )
        .expect("Cook compiles to its first ready route");
        // Transcript harvesting is separate from this route-binding regression.
        plan.tasks[0]
            .expected_artifacts
            .retain(|name| name != "transcript");
        assert_eq!(plan.tasks[0].executor.model(), Some("test/fallback"));
        assert_eq!(plan.tasks[0].executor.config["account"], "ready-account");

        let aggregate = AgentTaskScheduler::new(Arc::new(
            crate::agent_task_provider::ExtensionProviderAgentTaskExecutor::from_catalog(catalog),
        ))
        .run(plan);

        assert_eq!(
            aggregate.status(),
            RunExecutionState::Succeeded,
            "{aggregate:?}"
        );
        let executed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(marker).expect("execution marker"))
                .expect("execution identity");
        assert_eq!(executed["model"], "test/fallback");
        assert_eq!(executed["config"]["account"], "ready-account");
    });
}

#[test]
fn cook_existing_destination_head_never_becomes_origin_base() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let git = |path: &Path, args: &[&str]| {
            homeboy_core::git::run_git(path, args, "Cook base regression").unwrap()
        };
        git(&source, &["init", "--initial-branch=trunk"]);
        git(&source, &["config", "user.name", "Test"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        std::fs::write(source.join("base"), "base\n").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "base"]);
        let base = git(&source, &["rev-parse", "HEAD"]).trim().to_string();
        let remote = root.path().join("origin.git");
        git(
            root.path(),
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                remote.to_str().unwrap(),
            ],
        );
        git(
            &source,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&source, &["fetch", "origin"]);
        let destination = root.path().join("destination");
        git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                "existing",
                destination.to_str().unwrap(),
                &base,
            ],
        );
        std::fs::write(destination.join("pr-work"), "existing PR work\n").unwrap();
        git(&destination, &["add", "."]);
        git(&destination, &["commit", "-m", "existing PR work"]);
        let head = git(&destination, &["rev-parse", "HEAD"]).trim().to_string();
        git(&destination, &["push", "origin", "existing"]);
        let _capacity =
            homeboy_core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                root.path(),
            );
        let mut options = batch_cook_options(
            "cook-existing-head-base",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.provider_transport.attempt_dispatcher = None;
        options.finalization.base = "trunk".to_string();
        options.finalization.head = Some("existing".to_string());
        options.workspace.to_worktree = destination.display().to_string();
        options.workspace.source_worktree_path = Some(destination.clone());
        options.workspace.task_base_sha = Some(head.clone());
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(destination.display().to_string());
        let _report = run_cook(CookContext::new(options, Arc::new(UnusedExecutor))).unwrap();
        assert_eq!(
            git(&source, &["rev-parse", "refs/remotes/origin/trunk"]).trim(),
            base
        );
        // Defence in depth rejects even a direct attempt, without changing the ref.
        let error =
            crate::agent_task_promotion::materialize_declared_base_sha(&source, "trunk", &head)
                .unwrap_err();
        assert!(error.to_string().contains(&head), "{error}");
        assert!(error.to_string().contains(&base), "{error}");
        assert_eq!(
            git(&source, &["rev-parse", "refs/remotes/origin/trunk"]).trim(),
            base
        );
    });
}

#[test]
fn supersede_previous_candidate_exact_and_fail_closed() {
    // A cancelled Cook leaves its promoted candidate staged exactly like a
    // recoverable one; a re-cook must set both aside (#17910).
    for stopped in [
        homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
        homeboy_lifecycle_contract::RunExecutionState::Cancelled,
    ] {
        supersede_previous_candidate_from(stopped);
    }
}

fn supersede_previous_candidate_from(stopped: homeboy_lifecycle_contract::RunExecutionState) {
    homeboy_core::test_support::with_isolated_home(|_| {
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            homeboy_core::git::run_git(repo.path(), args, "test supersession").unwrap()
        };
        git(&["init", "--initial-branch=main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::write(repo.path().join("source"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "base"]);
        std::fs::write(repo.path().join("source"), "candidate\n").unwrap();
        std::fs::write(repo.path().join("added"), "evidence\n").unwrap();
        git(&["add", "."]);
        let candidate = candidate_fingerprint(repo.path().to_str().unwrap()).unwrap();
        let mut options = batch_cook_options(
            "supersede-new",
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::new(AtomicUsize::new(0)),
            }),
        );
        options.identity.initial_run_id = "supersede-new".to_string();
        let store = test_lifecycle_store();
        let mut old_plan = options.identity.initial_plan.clone();
        old_plan.plan_id = "supersede-old-plan".to_string();
        agent_task_lifecycle::submit_plan(&old_plan, Some("supersede-old")).unwrap();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some("supersede-new"))
            .unwrap();
        let promotion = serde_json::json!({
            "schema": "homeboy/agent-task-promotion-report/v1",
            "status": "applied",
            "source": {"kind": "aggregate", "task_id": "provider", "run_id": "supersede-old"},
            "to_worktree": repo.path(),
            "target": {"worktree": "test", "path": repo.path()},
            "candidate": {"base_sha": "base", "candidate_sha": "candidate", "tree_sha": "tree"},
            "changed_files": ["source", "added"],
            "deterministic_gates": [],
            "gate_results": [],
            "provenance": {"worktree_path": repo.path(), "candidate": candidate},
            "operator_notification": {"status": "completed", "message": "green"}
        });
        agent_task_lifecycle::record_promotion("supersede-old", promotion).unwrap();
        agent_task_lifecycle::rewrite_record_for_test("supersede-old", |record| {
            record.set_state_for_test(stopped);
            record.lifecycle.execution.state = record.state().into();
        })
        .unwrap();
        // Extra human edits, including partial overlap with candidate paths,
        // must leave both index and working tree untouched.
        std::fs::write(repo.path().join("source"), "human\n").unwrap();
        let dirty = git(&["status", "--porcelain"]);
        supersede_previous_cook_candidate(&store, &options, repo.path()).unwrap();
        assert_eq!(git(&["status", "--porcelain"]), dirty);
        assert!(preflight_cook_workspace_resolved_base_ancestry(
            repo.path(),
            repo.path(),
            "main",
            "main",
            "HEAD",
            false,
            None,
        )
        .is_err());
        git(&["checkout", "--", "source"]);
        std::fs::remove_file(repo.path().join("added")).unwrap();
        let dirty = git(&["status", "--porcelain"]);
        supersede_previous_cook_candidate(&store, &options, repo.path()).unwrap();
        assert_eq!(git(&["status", "--porcelain"]), dirty);
        assert!(preflight_cook_workspace_resolved_base_ancestry(
            repo.path(),
            repo.path(),
            "main",
            "main",
            "HEAD",
            false,
            None,
        )
        .is_err());
        git(&["checkout", "--", "added"]);
        supersede_previous_cook_candidate(&store, &options, repo.path()).unwrap();
        assert!(git(&["status", "--porcelain"]).is_empty());
        let new = store.read_record("supersede-new").unwrap();
        let evidence = new
            .cook_workspace_binding()
            .unwrap()
            .superseded_candidate
            .as_ref()
            .unwrap();
        assert_eq!(evidence.superseded_run_id, "supersede-old");
        let oid = &evidence.stash_oid;
        assert_eq!(git(&["show", &format!("{oid}:source")]).trim(), "candidate");
        assert_eq!(git(&["show", &format!("{oid}:added")]).trim(), "evidence");
        assert_eq!(
            store
                .read_record("supersede-old")
                .unwrap()
                .superseded_by_run_id(),
            Some("supersede-new")
        );
        options.identity.initial_run_id = "supersede-old".to_string();
        assert!(tracked_promotion_continuation_in_store(&store, &options)
            .err()
            .unwrap()
            .message
            .contains("superseded"));
    });
}

fn behind_explicit_cwd_destination() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    tempfile::TempDir,
    std::path::PathBuf,
) {
    let remote = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let git = |path: &std::path::Path, args: &[&str]| {
        let output = homeboy_test_support::git::GitFixture::new(path).execute(&args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(remote.path(), &["init", "--bare"]);
    let output = homeboy_test_support::git::GitFixture::new(&std::env::current_dir().unwrap())
        .execute(&[
            "clone",
            remote.path().to_str().unwrap(),
            source.path().to_str().unwrap(),
        ]);
    assert!(output.status.success());
    git(source.path(), &["config", "user.email", "test@example.com"]);
    git(source.path(), &["config", "user.name", "Test"]);
    git(source.path(), &["checkout", "-b", "main"]);
    std::fs::write(source.path().join("base"), "base\n").unwrap();
    git(source.path(), &["add", "base"]);
    git(source.path(), &["commit", "-m", "base"]);
    git(source.path(), &["push", "-u", "origin", "main"]);
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("candidate");
    git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "candidate",
            destination.to_str().unwrap(),
            "main",
        ],
    );
    std::fs::write(source.path().join("newer"), "newer\n").unwrap();
    git(source.path(), &["add", "newer"]);
    git(source.path(), &["commit", "-m", "advance"]);
    git(source.path(), &["push"]);
    (remote, source, root, destination)
}

/// #20169: an explicit `--cwd` checkout one commit behind its origin tip is
/// the operator's chosen base. Cook pins its HEAD, admission takes no
/// origin-tip snapshot, and promotion accepts the unmoved destination.
#[test]
fn explicit_cwd_behind_origin_pins_its_head_and_passes_destination_validation() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (_remote, _source, _root, destination) = behind_explicit_cwd_destination();
        let git = |args: &[&str]| homeboy_test_support::git::output(&destination, args);
        let head = git(&["rev-parse", "HEAD"]);
        let origin_tip = git(&["ls-remote", "origin", "refs/heads/main"])
            .split_whitespace()
            .next()
            .expect("origin tip")
            .to_string();
        assert_ne!(head, origin_tip, "fixture destination is behind origin");

        let roots = homeboy_core::paths::PathRoots::from_environment().expect("isolated roots");
        let store = CookRecipeStore::new(roots.clone());
        let lifecycle_store = AgentTaskLifecycleStore::new(roots);
        let mut options = batch_cook_options(
            "cook-explicit-cwd-behind-origin",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.workspace.to_worktree = destination.display().to_string();
        options.workspace.source_worktree_path = Some(destination.clone());
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(destination.display().to_string());
        options.identity.initial_plan.tasks[0].metadata =
            serde_json::json!({ "worktree_provision": { "kind": "explicit_cwd" } });
        store
            .persist_initial_recipe(&options)
            .expect("persist Cook recipe");
        materialize_initial_cook_attempt_with_stores(&store, &lifecycle_store, &options)
            .expect("materialize initial attempt");

        pin_and_persist_initial_cook_workspace_base(&store, &lifecycle_store, &mut options)
            .expect("pin explicit Cook base");
        assert_eq!(
            options.workspace.task_base_sha.as_deref(),
            Some(head.as_str())
        );
        assert_eq!(
            options
                .identity
                .initial_plan
                .pinned_workspace_base_sha()
                .unwrap(),
            head.as_str()
        );
        assert_eq!(
            store
                .load_recipe(&options.identity.cook_id)
                .unwrap()
                .finalization["task_base_sha"],
            head.as_str()
        );
        assert!(
            validate_cook_workspace_with_adopted_candidate(&lifecycle_store, &options, false)
                .expect("admit explicit destination")
                .is_none(),
            "the caller's checkout is the base; no origin-tip snapshot"
        );

        // The provider's candidate is built on the pinned base while the
        // destination stays on its own HEAD.
        std::fs::write(destination.join("candidate"), "candidate\n").unwrap();
        git(&["add", "candidate"]);
        git(&["commit", "-m", "candidate"]);
        let candidate = crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: options.workspace.task_base_sha.clone().unwrap(),
            candidate_sha: git(&["rev-parse", "HEAD"]),
            tree_sha: git(&["rev-parse", "HEAD^{tree}"]),
        };
        git(&["reset", "--hard", &head]);
        crate::agent_task_promotion::candidate_bundle::validate_destination(
            &destination,
            &candidate,
            None,
        )
        .expect("destination on the pinned base accepts the candidate");
    });
}

#[test]
fn pr_rework_pins_the_preview_merge_base_and_keeps_the_pr_head() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (_remote, _source, _root, destination) = behind_explicit_cwd_destination();
        let git = |args: &[&str]| homeboy_test_support::git::output(&destination, args);
        let fork = git(&["rev-parse", "HEAD"]);
        git(&["commit", "--allow-empty", "-m", "PR work"]);
        let head = git(&["rev-parse", "HEAD"]);
        // A cached tracking ref would yield the wrong boundary. Preview has
        // to use the advertised tip, and must not update the caller's refs.
        git(&["update-ref", "refs/remotes/origin/main", &head]);
        let url = "https://github.com/example/repo/pull/42";
        let preview =
            prepare_cook_workspace_base(&destination, "main", Some(url), Some("candidate"))
                .expect("preview PR rework");
        assert_eq!(preview.base_sha.as_deref(), Some(fork.as_str()));
        assert!(preview.topology.is_none(), "no snapshot at the base");
        assert_eq!(git(&["rev-parse", "origin/main"]), head);

        let roots = homeboy_core::paths::PathRoots::from_environment().expect("isolated roots");
        let store = CookRecipeStore::new(roots.clone());
        let lifecycle_store = AgentTaskLifecycleStore::new(roots);
        for (case, (kind, prepared)) in [
            ("explicit_cwd", None),
            ("direct_task_worktree", None),
            ("explicit_cwd", preview.base_sha.as_deref()),
            ("explicit_cwd", Some(head.as_str())),
        ]
        .into_iter()
        .enumerate()
        {
            let mut options = batch_cook_options(
                &format!("cook-pr-rework-{case}"),
                Arc::new(AcceptedDetachedAttemptDispatcher),
            );
            options.finalization.head = Some("candidate".into());
            options.workspace.to_worktree = destination.display().to_string();
            options.workspace.source_worktree_path = Some(destination.clone());
            let task = &mut options.identity.initial_plan.tasks[0];
            task.workspace.root = Some(destination.display().to_string());
            task.workspace.task_url = Some(url.into());
            task.metadata = serde_json::json!({ "worktree_provision": { "kind": kind } });
            options.identity.initial_plan.metadata["cook_issue_resolution"] =
                serde_json::json!({ "route": "pr_rework", "pr_url": url });
            if let Some(prepared) = prepared {
                options.identity.initial_plan.cook_prepared_base_sha = Some(prepared.to_string());
            }
            store
                .persist_initial_recipe(&options)
                .expect("persist Cook recipe");
            materialize_initial_cook_attempt_with_stores(&store, &lifecycle_store, &options)
                .expect("materialize initial attempt");
            pin_and_persist_initial_cook_workspace_base(&store, &lifecycle_store, &mut options)
                .expect("pin Cook base");
            let preflight =
                validate_cook_workspace_with_adopted_candidate(&lifecycle_store, &options, false);
            if prepared == Some(head.as_str()) {
                let error = preflight.expect_err("the PR head is not a valid main base");
                assert!(
                    error
                        .message
                        .contains("not an ancestor of the advertised tip"),
                    "{error}"
                );
            } else {
                assert_eq!(options.workspace.task_base_sha, preview.base_sha);
                assert_eq!(
                    store
                        .load_recipe(&options.identity.cook_id)
                        .unwrap()
                        .finalization["task_base_sha"],
                    fork
                );
                assert!(
                    preflight.expect("admit PR rework").is_none(),
                    "start at PR HEAD, not a snapshot"
                );
            }
            assert_eq!(git(&["rev-parse", "HEAD"]), head);
        }
    });
}

/// A Lab transport whose readiness preflight on `runner_id` fails with
/// `fail()` before any receipt exists.
struct PreflightTransportFailure {
    previous: Arc<dyn crate::agent_task_gate::placement::LabGateTransport>,
    runner_id: &'static str,
    fail: fn() -> Error,
}

impl crate::agent_task_gate::placement::LabGateTransport for PreflightTransportFailure {
    fn declared_runner(&self, command: &str) -> Result<Option<String>> {
        self.previous.declared_runner(command)
    }
    fn execute(
        &self,
        cwd: &std::path::Path,
        request: &crate::agent_task_gate::placement::LabGateRequest,
        supervision: Option<&crate::agent_task_gate::GateSupervision>,
    ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
        if request.runner_id != self.runner_id {
            return self.previous.execute(cwd, request, supervision);
        }
        Err((self.fail)())
    }
}

/// Run a Cook whose Lab readiness preflight on `runner_id` fails with
/// `fail()`; returns its status and how many provider executions started.
fn cook_through_failing_lab_preflight(
    cook_id: &str,
    runner_id: &'static str,
    fail: fn() -> Error,
) -> (String, usize) {
    homeboy_core::test_support::with_isolated_home(|_| {
        crate::agent_task_gate::placement::register_lab_gate_transport(Arc::new(
            PreflightTransportFailure {
                previous: crate::agent_task_gate::placement::active_transport(),
                runner_id,
                fail,
            },
        ));
        let (_remote, _source, root, destination) = behind_explicit_cwd_destination();
        let _capacity =
            homeboy_core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                root.path(),
            );
        let mut options = batch_cook_options(
            cook_id,
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::new(AtomicUsize::new(0)),
            }),
        );
        options.workspace.to_worktree = destination.display().to_string();
        options.workspace.source_worktree_path = Some(destination.clone());
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(destination.display().to_string());
        options.identity.initial_plan.tasks[0].metadata =
            serde_json::json!({ "worktree_provision": { "kind": "explicit_cwd" } });
        options.provider_transport.attempt_dispatcher = None;
        options.gates.gate_environment.lab_runner = Some(runner_id.to_string());
        options.gates.gate_toolchains =
            vec![crate::agent_task_gate::AgentTaskGateToolchainRequirement {
                resolve_only: false,
                command: "php".to_string(),
                probe_arguments: vec!["-v".to_string()],
            }];
        let provider_starts = Arc::new(AtomicUsize::new(0));
        let report = run_cook(CookContext::new(
            options,
            Arc::new(RecordingImmediateSuccessExecutor {
                starts: Arc::clone(&provider_starts),
            }),
        ))
        .expect("Cook reports");
        (
            report.value.status.to_string(),
            provider_starts.load(Ordering::SeqCst),
        )
    })
}

/// #18121: a Lab readiness preflight the transport never ran (here a lost
/// terminal receipt) is infrastructure, not a verdict: the Cook proceeds and
/// the gates re-observe the runner. A configuration error no retry can fix
/// still stops the Cook before a provider is paid for.
#[test]
fn lab_preflight_failure_stops_the_cook_only_for_configuration_errors() {
    fn lost_receipt() -> Error {
        Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            "Lab gate transport did not produce verified passing evidence: runner gate did not return terminal artifact evidence",
            serde_json::json!({"stage": "terminal_projection", "job_id": "job-lost", "gate_disposition": "unavailable"}),
        )
        .with_retryable(true)
    }
    fn misconfigured() -> Error {
        let mut error = Error::validation_invalid_argument(
            "secret_env",
            "Lab gate transport did not produce verified passing evidence: missing runner secret env ref for WP_CODEBOX_DB_HOST",
            None,
            None,
        );
        error.retryable = Some(false);
        error.details["pre_handoff_configuration_error"] = serde_json::json!(true);
        error
    }
    for (cook_id, runner_id, fail, stops_before_provider) in [
        (
            "cook-preflight-transport",
            "preflight-lost-receipt-lab",
            lost_receipt as fn() -> Error,
            false,
        ),
        (
            "cook-preflight-configuration",
            "preflight-misconfigured-lab",
            misconfigured,
            true,
        ),
    ] {
        let (status, provider_starts) =
            cook_through_failing_lab_preflight(cook_id, runner_id, fail);
        assert_eq!(
            status == "pre_execution_failure",
            stops_before_provider,
            "{cook_id}: status {status}"
        );
        assert_eq!(
            provider_starts,
            usize::from(!stops_before_provider),
            "{cook_id}: status {status}"
        );
    }
}

fn porcelain_status(path: &std::path::Path) -> String {
    let output =
        homeboy_test_support::git::GitFixture::new(path).execute(&["status", "--porcelain=v1"]);
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Records the local dispatch slot holders each provider start observes.
#[derive(Clone, Default)]
struct LocalDispatchLeaseObservingExecutor {
    observed: Arc<Mutex<Vec<(String, Vec<String>)>>>,
}

impl AgentTaskExecutorAdapter for LocalDispatchLeaseObservingExecutor {
    fn execute(
        &self,
        request: crate::agent_task::AgentTaskRequest,
        context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        let data_root = homeboy_core::paths::homeboy_data().expect("data root");
        let snapshot = homeboy_core::local_gate_admission::Registry::in_data_root(&data_root)
            .expect("local capacity registry")
            .snapshot();
        let holders = snapshot["holders"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|holder| holder["run_id"].as_str().map(str::to_string))
            .collect();
        self.observed
            .lock()
            .unwrap()
            .push((context.run_id.clone().unwrap_or_default(), holders));
        ImmediateSuccessExecutor.execute(request, context)
    }
}

/// #18922: local dispatch admission is the engine's, so a queued Cook retry
/// (executed through `execute_claimed_queue_record`) holds the same host slot as a fresh Cook while its
/// provider runs, and releases it when the attempt ends.
#[test]
fn queued_retry_acquires_the_local_dispatch_lease_a_fresh_cook_does() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let _load = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::host_load::TEST_LOAD_AVERAGES_ENV,
            "0,0,0",
        );
        let (_remote, _source, root, destination) = behind_explicit_cwd_destination();
        let _capacity =
            homeboy_core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                root.path(),
            );
        let local_options = |cook_id: &str| {
            let mut options =
                batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
            options.identity.initial_run_id = format!("{cook_id}-attempt-1");
            options.workspace.to_worktree = destination.display().to_string();
            options.workspace.source_worktree_path = Some(destination.clone());
            options.identity.initial_plan.tasks[0].workspace.root =
                Some(destination.display().to_string());
            options.identity.initial_plan.tasks[0].metadata =
                serde_json::json!({ "worktree_provision": { "kind": "explicit_cwd" } });
            options.provider_transport.attempt_dispatcher = None;
            options
        };
        let data_root = homeboy_core::paths::homeboy_data().expect("data root");
        let active = || {
            homeboy_core::local_gate_admission::Registry::in_data_root(&data_root)
                .expect("local capacity registry")
                .snapshot()["agents"]["active_slots"]
                .as_u64()
                .unwrap()
        };

        let fresh = LocalDispatchLeaseObservingExecutor::default();
        let options = local_options("cook-fresh-local-lease");
        let fresh_run_id = options.identity.initial_run_id.clone();
        run_cook(CookContext::new(options, Arc::new(fresh.clone()))).expect("fresh Cook reports");
        assert_eq!(
            *fresh.observed.lock().unwrap(),
            vec![(fresh_run_id.clone(), vec![fresh_run_id])]
        );
        assert_eq!(active(), 0, "the fresh attempt released its slot");

        let mut options = local_options("cook-retry-local-lease");
        options.retry_policy.max_attempts = 2;
        persist_initial_recipe(&options).expect("persist Cook recipe");
        super::super::materialize_initial_cook_attempt(&options).expect("first attempt");
        agent_task_lifecycle::record_pre_execution_failure(
            &options.identity.initial_run_id,
            &options.identity.initial_plan,
            "gate_environment.preserve",
            &Error::validation_invalid_argument(
                "CARGO_HOME",
                "required environment capability is unavailable",
                None,
                None,
            )
            .with_retryable(true),
        )
        .expect("record retryable pre-provider failure");
        let retry = agent_task_lifecycle::retry(&options.identity.initial_run_id, None)
            .expect("queue Cook retry");

        let retried = LocalDispatchLeaseObservingExecutor::default();
        let intent = current_intent(&test_lifecycle_store(), &retry.run_id);
        let executor: crate::agent_task_scheduler::SharedAgentTaskExecutor =
            Arc::new(retried.clone());
        crate::agent_task_service::execute_execution_step_reported(
            &intent.intent_id,
            executor,
            |_| Ok(None),
            &QueuedRunTransport,
        )
        .expect("the queued retry runs locally");
        assert_eq!(
            *retried.observed.lock().unwrap(),
            vec![(retry.run_id.clone(), vec![retry.run_id.clone()])]
        );
        assert_eq!(active(), 0, "the retried attempt released its slot");
    });
}

#[test]
fn controller_owned_evidence_admits_clean_worktree_through_provider_start_and_retry() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (_remote, _source, root, destination) = behind_explicit_cwd_destination();
        // Admission semantics under test, not the host volume's free space.
        let _capacity =
            homeboy_core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                root.path(),
            );
        let evidence = destination
            .parent()
            .expect("candidate parent")
            .join("provider-evidence/blobs/fixture");
        std::fs::create_dir_all(evidence.parent().expect("evidence parent"))
            .expect("evidence store");
        std::fs::write(&evidence, "{\"issue\":13739}\n").expect("write controller evidence");

        let mut options = batch_cook_options(
            "cook-evidence-fence",
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::new(AtomicUsize::new(0)),
            }),
        );
        options.workspace.to_worktree = destination.display().to_string();
        options.workspace.source_worktree_path = Some(destination.clone());
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(destination.display().to_string());
        options.identity.initial_plan.tasks[0].metadata =
            serde_json::json!({ "worktree_provision": { "kind": "explicit_cwd" } });
        options.identity.initial_plan.tasks[0].executor.config = serde_json::json!({
            "evidence_inputs": [{
                "id": "fixture",
                "path": evidence,
                "ownership": { "owner": "controller-artifact-store", "scope": "content-addressed" }
            }]
        });
        options.provider_transport.attempt_dispatcher = None;
        let provider_starts = Arc::new(AtomicUsize::new(0));
        let report = run_cook(CookContext::new(
            options.clone(),
            Arc::new(RecordingImmediateSuccessExecutor {
                starts: Arc::clone(&provider_starts),
            }),
        ))
        .expect("clean destination with controller evidence reaches provider");
        assert_ne!(report.value.status.as_str(), "pre_execution_failure");
        assert_eq!(provider_starts.load(Ordering::SeqCst), 1);
        assert!(porcelain_status(&destination).is_empty());
        assert!(!destination.join(".homeboy").exists());
        assert!(evidence.is_file());

        let mut retry = options;
        retry.identity.cook_id = "cook-evidence-fence-retry".to_string();
        retry.identity.initial_run_id = "cook-evidence-fence-retry-run".to_string();
        let retry_starts = Arc::new(AtomicUsize::new(0));
        let retry_report = run_cook(CookContext::new(
            retry,
            Arc::new(RecordingImmediateSuccessExecutor {
                starts: Arc::clone(&retry_starts),
            }),
        ))
        .expect("retry reuses controller-owned evidence");
        assert_ne!(retry_report.value.status.as_str(), "pre_execution_failure");
        assert_eq!(retry_starts.load(Ordering::SeqCst), 1);
        assert!(porcelain_status(&destination).is_empty());
        assert!(!destination.join(".homeboy").exists());
        assert!(evidence.is_file());
    });
}

#[test]
fn native_explicit_cwd_persists_its_managed_handle_and_rejects_mismatch() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let primary = tempfile::tempdir_in(home.path()).expect("primary repository");
        let target = home.path().join("native-cook-cwd");
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(cwd).execute(&args);
            assert!(output.status.success(), "git {:?} failed", args);
        };
        git(primary.path(), &["init", "--initial-branch=main"]);
        git(
            primary.path(),
            &["config", "user.email", "agent@example.test"],
        );
        git(primary.path(), &["config", "user.name", "Agent"]);
        std::fs::write(primary.path().join("tracked.txt"), "base\n").expect("write base");
        git(primary.path(), &["add", "tracked.txt"]);
        git(primary.path(), &["commit", "-m", "base"]);
        git(
            primary.path(),
            &[
                "worktree",
                "add",
                "-b",
                "fix/native-cook-cwd",
                target.to_str().expect("target path"),
            ],
        );
        homeboy_core::worktree::record_active_for_test("fixture@native-cook-cwd", &target);

        let mut options = batch_cook_options(
            "native-explicit-cwd",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.workspace.to_worktree = target.display().to_string();
        options.workspace.source_worktree_path = Some(target.clone());
        options.identity.initial_plan.tasks[0].metadata["worktree_provision"] =
            serde_json::json!({ "kind": "explicit_cwd" });

        canonicalize_cook_provider_workspace(&mut options)
            .expect("native explicit CWD is admitted through its managed handle");
        assert_eq!(options.workspace.to_worktree, "fixture@native-cook-cwd");
        let recipe = super::super::cook_recipe::persist_initial_recipe(&options)
            .expect("persist canonical Cook recipe");
        assert_eq!(
            recipe.finalization["to_worktree"],
            "fixture@native-cook-cwd"
        );

        let mut mismatch = options.clone();
        mismatch.workspace.to_worktree = "fixture@other".to_string();
        mismatch.workspace.source_worktree_path = Some(target);
        let error = canonicalize_cook_provider_workspace(&mut mismatch)
            .expect_err("different native handle must not be admitted");
        assert_eq!(error.details["field"], "to_worktree");
        assert!(error.message.contains("identify different worktrees"));
    });
}

#[test]
fn dirty_explicit_cwd_blocks_detached_provider_dispatch() {
    for (case, dirty) in [("primary checkout", false), ("dirty linked checkout", true)] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let primary = tempfile::tempdir().expect("primary repository");
            let target_root = tempfile::tempdir().expect("target root");
            let target = target_root.path().join("task");
            let git = |cwd: &std::path::Path, args: &[&str]| {
                let output = homeboy_test_support::git::GitFixture::new(cwd).execute(&args);
                assert!(output.status.success(), "git {:?} failed", args);
            };
            git(primary.path(), &["init", "--initial-branch=main"]);
            git(
                primary.path(),
                &["config", "user.email", "agent@example.test"],
            );
            git(primary.path(), &["config", "user.name", "Agent"]);
            std::fs::write(primary.path().join("tracked.txt"), "base\n").expect("write base");
            git(primary.path(), &["add", "tracked.txt"]);
            git(primary.path(), &["commit", "-m", "base"]);
            git(
                primary.path(),
                &[
                    "worktree",
                    "add",
                    "-b",
                    "fix/cwd-dispatch",
                    target.to_str().expect("target path"),
                    "HEAD",
                ],
            );
            git(
                primary.path(),
                &[
                    "remote",
                    "add",
                    "origin",
                    primary.path().to_str().expect("UTF-8 primary path"),
                ],
            );

            let dispatches = Arc::new(AtomicUsize::new(0));
            let mut options = batch_cook_options(
                "cwd-detached-dirty",
                Arc::new(RecordingDetachedAttemptDispatcher {
                    dispatches: dispatches.clone(),
                }),
            );
            let workspace = if dirty {
                &target
            } else {
                &primary.path().to_path_buf()
            };
            options.workspace.to_worktree = workspace.display().to_string();
            options.workspace.source_worktree_path = Some(workspace.clone());
            options.identity.initial_plan.tasks[0].workspace.root =
                Some(workspace.display().to_string());
            options.identity.initial_plan.tasks[0].metadata["worktree_provision"] =
                serde_json::json!({ "kind": "explicit_cwd" });
            std::fs::write(target.join("untracked.txt"), "user drift\n").expect("write drift");

            let result = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
                .expect("Cook reports admission failure");
            assert_eq!(
                result.value.status.as_str(),
                "pre_execution_failure",
                "{case}"
            );
            assert_eq!(dispatches.load(Ordering::SeqCst), 0, "{case}");
            if !dirty {
                return;
            }
            let context = result
                .value
                .failure_context
                .expect("durable recovery context");
            assert_eq!(context.cook_id, "cwd-detached-dirty");
            assert_eq!(context.latest_run_id, "cwd-detached-dirty-run");
            assert_eq!(
                context
                    .next_actions
                    .iter()
                    .map(|action| action.action.as_str())
                    .collect::<Vec<_>>(),
                vec!["commit_candidate", "review_candidate", "adopt_candidate"]
            );
            assert_eq!(
                context.next_actions[0].command,
                format!(
                    "git -C {} add -A && git -C {} commit -m {}",
                    posix_quote_arg(target.to_str().expect("UTF-8 target path")),
                    posix_quote_arg(target.to_str().expect("UTF-8 target path")),
                    posix_quote_arg("test")
                )
            );
            assert_eq!(
                context.next_actions[1].command,
                "homeboy agent-task review cwd-detached-dirty-run"
            );
            assert_eq!(
            context.next_actions[2].command,
            "homeboy agent-task recover cwd-detached-dirty --candidate-ref HEAD --adoption-model operator-finalized"
        );
        });
    }
}

#[test]
fn dirty_destination_recovery_actions_commit_review_and_adopt_through_publication() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let mut fixture = CandidateAdoptionFixture::new_without_recovery(
            "cook-13976-dirty-adopt",
            2,
            1,
            false,
            None,
        );
        std::fs::write(fixture.source.join("recovered.txt"), "operator candidate\n")
            .expect("write dirty candidate");
        let mut invalid_input = Error::validation_invalid_argument(
            "to_worktree",
            "explicit Cook checkout must be clean before its first provider execution",
            Some(fixture.source.display().to_string()),
            None,
        );
        invalid_input.details["dirty_candidate_adoption"] = serde_json::json!({
            "workspace": fixture.source,
            "reason": "first_provider_admission",
        });
        super::super::materialize_initial_cook_attempt(&fixture.options)
            .expect("materialize dirty-destination Cook attempt");
        agent_task_lifecycle::record_pre_execution_failure(
            &fixture.run_id,
            &fixture.options.identity.initial_plan,
            "cook_pre_execution",
            &invalid_input,
        )
        .expect("persist dirty-destination invalid_input failure");

        let record = agent_task_lifecycle::reconcile_status(&fixture.run_id)
            .expect("read dirty-destination failure");
        assert_eq!(
            record.runner_phase().failure()["failure_classification"],
            "invalid_input"
        );
        assert_eq!(
            record.runner_phase().failure()["candidate_adoption_recovery"]["reason"],
            "dirty_destination_first_provider_admission"
        );
        let context = ambient_cook_report(CookReportInput {
            cook_id: fixture.cook_id.clone(),
            status: CookStatus::PreExecutionFailure,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: None,
            exit_code: 1,
            invocation_latest_run_id: Some(&fixture.run_id),
        })
        .value
        .failure_context
        .expect("dirty recovery actions");
        assert_eq!(
            context
                .legal_actions
                .iter()
                .map(|action| action.action.as_str())
                .collect::<Vec<_>>(),
            vec!["commit_candidate", "review_candidate", "adopt_candidate"]
        );

        let git = |args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(&fixture.source).execute(&args);
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["add", "-A"]);
        git(&["commit", "-m", "test"]);
        fixture.candidate =
            homeboy_test_support::git::output(&fixture.source, &["rev-parse", "HEAD"]);
        std::fs::write(
            &fixture.provider,
            format!(
                "#!/bin/sh\ncat >/dev/null\ngit -C {target} fetch origin {candidate}\ngit -C {target} reset --hard --quiet FETCH_HEAD\nprintf '{{\"schema\":\"homeboy/agent-task-promotion-apply-response/v1\",\"workspace_path\":\"{target}\",\"command_evidence\":[]}}'\n",
                target = fixture.target.display(),
                candidate = fixture.candidate,
            ),
        )
        .expect("bind promotion provider to committed candidate");

        let review = agent_task_lifecycle::durable_local_read(&fixture.run_id)
            .expect("generated review action reads the durable failure");
        assert!(review.aggregate.is_some());

        let mut backend = CaptureBackend {
            hydrate_run_id: Some(fixture.run_id.clone()),
            ..Default::default()
        };
        let adopted = fixture
            .adopt(|_| Ok(None), Arc::new(ReviewFormOnlyExecutor), &mut backend)
            .expect("generated adopt action accepts the advertised recovery");

        assert_eq!(adopted.exit_code, 0, "{:#?}", adopted.value);
        assert_eq!(adopted.value.status.as_str(), "draft_published");
        assert!(adopted.value.attempts[0]
            .promotion
            .as_ref()
            .is_some_and(|promotion| promotion.finalization_eligible()));
        assert!(backend.committed && backend.pushed && backend.created);

        let record = agent_task_lifecycle::reconcile_status(&fixture.run_id)
            .expect("published recovery remains readable");
        assert_eq!(
            record.state(),
            homeboy_lifecycle_contract::RunExecutionState::Succeeded
        );
        assert_eq!(
            record.lifecycle.execution.state,
            RunExecutionState::Succeeded
        );
        assert_eq!(
            record.runner_phase().failure()["candidate_adoption_recovery"]["reason"],
            "dirty_destination_first_provider_admission",
            "the initial refusal remains authenticated adoption provenance"
        );
        assert!(candidate_adoption_source_in_store(
            &test_lifecycle_store(),
            &record,
            &fixture.options.identity.initial_plan.tasks[0]
        )
        .is_ok());
        assert!(
            record
                .candidate_adoption()
                .and_then(|attempt| attempt.remediation_run_id.as_deref())
                .is_none(),
            "gated recovery publishes without a review-only successor"
        );
    });
}

/// #21056: a Cook in flight across an upgrade left an attempt written with the
/// retired workspace layout and a finished candidate. Nothing interprets the
/// retired values: the refusal names the candidate and a command, and that
/// command gates and publishes the candidate.
#[test]
fn retired_layout_attempt_with_finished_candidate_recovers_through_adoption() {
    // Recovery, adoption and its remediation nest in one call, which
    // unoptimized frames cannot fit in a test thread's default stack.
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(retired_layout_attempt_recovers)
        .unwrap()
        .join()
        .unwrap();
}

fn retired_layout_attempt_recovers() {
    use crate::agent_task_service::{
        recover_cook, CookRecoveryPerformer, CookRecoveryRequest, CookRecoveryStep,
    };
    struct Adopter<'a>(&'a CandidateAdoptionFixture, Mutex<CaptureBackend>);
    impl CookRecoveryPerformer for Adopter<'_> {
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            panic!("a retired attempt cannot continue")
        }
        fn retry(&self, _: &str) -> Result<(Value, i32)> {
            panic!("a finished candidate must not be cooked again")
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            panic!("a finished attempt needs no reconciliation")
        }
        fn adopt(&self, run_id: &str, candidate_ref: &str) -> Result<(Value, i32)> {
            assert_eq!(
                (run_id, candidate_ref),
                (&*self.0.run_id, &*self.0.candidate)
            );
            let result = self.0.adopt(
                |_| Ok(None),
                Arc::new(ReviewFormOnlyExecutor),
                &mut self.1.lock().unwrap(),
            )?;
            Ok((
                serde_json::to_value(result.value).unwrap(),
                result.exit_code,
            ))
        }
    }

    for (finished, gate) in [(true, "true"), (true, "false"), (false, "true")] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut fixture = CandidateAdoptionFixture::new_without_recovery(
                "cook-21056-retired",
                2,
                1,
                false,
                None,
            );
            let git = |args: &[&str]| homeboy_test_support::git::output(&fixture.source, args);
            let base = git(&["rev-parse", "HEAD^"]);
            // The candidate exists only as a commit: the checkout is at its base,
            // and the candidate spans two commits.
            std::fs::write(fixture.source.join("second.txt"), "second\n").unwrap();
            git(&["add", "second.txt"]);
            git(&["commit", "-qm", "second"]);
            let candidate = git(&["rev-parse", "HEAD"]);
            let tree = git(&["rev-parse", "HEAD^{tree}"]);
            git(&["reset", "-q", "--hard", &base]);
            fixture.candidate = candidate.clone();

            // A recipe attempt is immutable, so the retired plan is its own Cook.
            fixture.cook_id = "cook-21056-in-flight".into();
            fixture.run_id = format!("{}-attempt-1", fixture.cook_id);
            fixture.options.identity.cook_id = fixture.cook_id.clone();
            fixture.options.identity.initial_run_id = fixture.run_id.clone();
            fixture.options.gates.verify = vec![gate.into()];
            // Values no reader may use: resolving any of them would fail.
            let plan = &mut fixture.options.identity.initial_plan;
            plan.metadata["cook_prepared_base_sha"] = "retired".into();
            plan.metadata["cook_workspace_base"] = serde_json::json!({"head": "retired"});
            plan.tasks[0].metadata = serde_json::json!({
                "verified_cook_baseline": {"sha": "retired"},
                "cook_initial_candidate_baseline": {"sha": "retired"},
            });
            persist_initial_recipe(&fixture.options).unwrap();
            let store = test_lifecycle_store();
            let plan = &fixture.options.identity.initial_plan;
            submit_plan_in_test_store(&store, plan, Some(&fixture.run_id)).unwrap();
            store
                .record_cook_attempt(&fixture.cook_id, 1, &fixture.run_id)
                .unwrap();
            seed_candidate_commit_aggregate(
                &fixture.run_id,
                plan,
                &fixture._temp.path().join("seed"),
            );
            let mut aggregate = store.read_aggregate(&fixture.run_id).unwrap();
            aggregate.outcomes[0].candidate =
                finished.then(|| crate::agent_task::AgentTaskCandidate {
                    base_sha: base.clone(),
                    candidate_sha: candidate.clone(),
                    tree_sha: tree,
                    excluded_dependency_paths: 0,
                });
            store
                .record_run_aggregate(&fixture.run_id, plan, &aggregate)
                .unwrap();

            let refusal =
                agent_task_lifecycle::load_plan_for_execution_in_store(&store, &fixture.run_id)
                    .unwrap_err();
            assert!(refusal.message.contains("retired evidence"));
            let step = crate::agent_task_service::plan_cook_recovery(&fixture.cook_id)
                .unwrap()
                .step;
            if !finished {
                assert!(refusal.details["candidate_sha"].is_null());
                assert!(
                    matches!(step, CookRecoveryStep::NotRecoverable { .. }),
                    "{step:?}"
                );
                return;
            }
            let command = format!("homeboy agent-task recover {}", fixture.run_id);
            assert!(refusal.message.contains(&candidate), "{refusal:?}");
            assert!(refusal.message.contains(&command), "{refusal:?}");
            assert_eq!(
                step,
                CookRecoveryStep::Adopt {
                    candidate_ref: candidate.clone()
                }
            );

            let performer = Adopter(
                &fixture,
                Mutex::new(CaptureBackend {
                    hydrate_run_id: Some(fixture.run_id.clone()),
                    ..Default::default()
                }),
            );
            let (report, exit_code) =
                recover_cook(&fixture.run_id, CookRecoveryRequest::default(), &performer).unwrap();
            assert_eq!(exit_code == 0, gate == "true", "{report:#?}");
            assert_eq!(performer.1.lock().unwrap().created, gate == "true");
            let recipe = super::super::load_recipe(&fixture.cook_id).unwrap();
            if gate == "false" {
                // Red gates remediate in a fresh attempt that carries nothing
                // retired, so the Cook is not stopped by the old layout again.
                let successor = recipe.attempts.last().unwrap();
                assert_ne!(successor.run_id, fixture.run_id);
                agent_task_lifecycle::load_plan_for_execution_in_store(&store, &successor.run_id)
                    .map(|_| ())
                    .or_else(|error| {
                        assert!(!error.message.contains("retired"), "{error:?}");
                        Ok::<_, Error>(())
                    })
                    .unwrap();
                assert!(!format!("{report:?}").contains("retired evidence"));
            }
            let promotion = persisted_promotion_for_attempt(&fixture.run_id)
                .unwrap()
                .unwrap();
            assert_eq!(promotion.changed_files, ["lib.rs", "second.txt"]);
            assert_eq!(promotion.candidate.unwrap().candidate_sha, candidate);
        });
    }
}

#[test]
fn cleared_reserve_pressure_cook_context_offers_retry() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let fixture = CandidateAdoptionFixture::new_without_recovery(
            "cook-reserve-cleared",
            2,
            1,
            false,
            None,
        );
        let error =
            homeboy_core::Error::capacity_reserve(homeboy_core::error::CapacityReserveDetails {
                filesystem: fixture
                    .source
                    .join("not-yet-materialized")
                    .display()
                    .to_string(),
                available_bytes: 0,
                reserve_bytes: 1,
                shortfall_bytes: 1,
            });
        super::super::materialize_initial_cook_attempt(&fixture.options).unwrap();
        agent_task_lifecycle::record_pre_execution_failure(
            &fixture.run_id,
            &fixture.options.identity.initial_plan,
            "worktree_capacity_admission",
            &error,
        )
        .unwrap();
        let report = ambient_cook_report(CookReportInput {
            cook_id: fixture.cook_id.clone(),
            status: CookStatus::PreExecutionFailure,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: Some(error.message),
            exit_code: 1,
            invocation_latest_run_id: Some(&fixture.run_id),
        })
        .value;
        let context = report.failure_context.unwrap();
        assert_eq!(
            context.recovery_step,
            Some(super::super::CookRecoveryStep::Retry {
                replaces_checkpoint: false
            })
        );
    });
}

#[test]
fn losing_the_cook_driver_race_never_terminalizes_the_attempt() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let fixture = CandidateAdoptionFixture::new_without_recovery(
            "cook-driver-race-loser",
            2,
            1,
            false,
            None,
        );
        super::super::materialize_initial_cook_attempt(&fixture.options)
            .expect("materialize Cook attempt");
        let store = CookRecipeStore::from_current_data_root().expect("recipe store");
        let before = agent_task_lifecycle::exact_record(&fixture.run_id).expect("attempt");
        // The live controller holds the Cook on another thread.
        let _live = store
            .try_acquire_cook_driver(&fixture.cook_id)
            .unwrap()
            .unwrap();
        let contention = std::thread::scope(|scope| {
            scope
                .spawn(|| store.cook_driver_contention(&fixture.cook_id).unwrap())
                .join()
                .unwrap()
        });

        let after = agent_task_lifecycle::record_pre_execution_failure(
            &fixture.run_id,
            &fixture.options.identity.initial_plan,
            "lab_runner_job_pre_provider",
            &contention,
        )
        .expect("contention is not recorded");

        assert_eq!(after.state(), before.state());
        assert!(!after.state().is_terminal());
        assert!(after.runner_phase().pre_execution_failure.is_none());
    });
}

#[test]
fn reserve_pressure_cook_context_forwards_only_read_only_inventory_actions() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let fixture = CandidateAdoptionFixture::new_without_recovery(
            "cook-reserve-pressure-shared-cargo",
            2,
            1,
            false,
            None,
        );
        let error =
            homeboy_core::Error::capacity_reserve(homeboy_core::error::CapacityReserveDetails {
                filesystem: "/worktrees/new-task".to_string(),
                available_bytes: 90,
                reserve_bytes: u64::MAX,
                shortfall_bytes: u64::MAX - 90,
            })
            .with_action(homeboy_core::error::ExecutableAction::new(
                "capacity.reserve.inspect_repository_artifacts",
                "inspect reclaimable artifacts across repository worktrees",
                "homeboy",
                [
                    "cleanup",
                    "artifacts",
                    "--path",
                    "/worktrees/repository",
                    "--all-worktrees",
                    "--merged-only",
                ],
                homeboy_core::error::ActionSafety::ReadOnly,
            ))
            .with_action(
                homeboy_core::error::ExecutableAction::new(
                    "capacity.reserve.apply_repository_artifacts",
                    "remove approved artifacts from merged repository worktrees",
                    "homeboy",
                    ["cleanup", "artifacts", "--apply"],
                    homeboy_core::error::ActionSafety::Mutating,
                )
                .requiring_confirmation("approve removal"),
            )
            .with_action(homeboy_core::error::ExecutableAction::new(
                "capacity.reserve.inspect_shared_cargo_targets",
                "inspect reclaimable shared Cargo target stores",
                "homeboy",
                ["cleanup", "--include", "shared-cargo-targets"],
                homeboy_core::error::ActionSafety::ReadOnly,
            ));
        super::super::materialize_initial_cook_attempt(&fixture.options)
            .expect("materialize Cook attempt");
        agent_task_lifecycle::record_pre_execution_failure(
            &fixture.run_id,
            &fixture.options.identity.initial_plan,
            "worktree_capacity_admission",
            &error,
        )
        .expect("persist capacity failure");

        let report = ambient_cook_report(CookReportInput {
            cook_id: fixture.cook_id.clone(),
            status: CookStatus::PreExecutionFailure,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: Some(error.message.clone()),
            exit_code: 1,
            invocation_latest_run_id: Some(&fixture.run_id),
        })
        .value;
        let context = report.failure_context.expect("capacity recovery context");
        assert_eq!(context.reason_code, "resource.capacity_reserve");
        assert!(report.stop_reason.unwrap().contains("/worktrees/new-task"));
        let commands = context
            .next_actions
            .iter()
            .map(|action| action.command.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            commands,
            vec![
                "homeboy cleanup artifacts --path /worktrees/repository --all-worktrees --merged-only",
                "homeboy cleanup --include shared-cargo-targets",
            ]
        );
    });
}

#[test]
fn concurrent_first_cooks_elect_one_recipe_creator_without_replacing_its_plan() {
    let ambient_lifecycle_store =
        AgentTaskLifecycleStore::from_environment().expect("ambient lifecycle store");
    let run_id = homeboy_core::test_support::with_isolated_home(|_| {
        run_concurrent_first_cooks_recipe_creator_fixture()
    });
    assert!(!ambient_lifecycle_store
        .record_exists(&run_id)
        .expect("ambient lifecycle state remains untouched"));
}

fn run_concurrent_first_cooks_recipe_creator_fixture() -> String {
    let roots = homeboy_core::paths::PathRoots::from_environment().expect("isolated roots");
    let store = CookRecipeStore::new(roots.clone());
    let lifecycle_store = AgentTaskLifecycleStore::new(roots);
    let cook_id = format!("concurrent-first-cook-{}", uuid::Uuid::new_v4());
    let dispatches = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let dispatcher = Arc::new(BlockingDetachedAttemptDispatcher {
        inner: RecordingDetachedAttemptDispatcher {
            dispatches: Arc::clone(&dispatches),
        },
        entered: entered_tx,
        release: Mutex::new(release_rx),
    });
    let mut winner = batch_cook_options(&cook_id, dispatcher.clone());
    winner.identity.initial_plan.plan_id = "creator-plan".to_string();
    let mut loser = winner.clone();
    loser.identity.initial_plan.plan_id = "loser-plan".to_string();

    let (winner_result, loser_result) = std::thread::scope(|scope| {
        let winner = scope.spawn(|| {
            run_cook(CookContext {
                store: Some(&store),
                lifecycle_store: Some(&lifecycle_store),
                side_effects: Some(CookSideEffects::new(|_, _, _, _| Ok(serde_json::json!({})))),
                ..CookContext::new(winner, Arc::new(UnusedExecutor))
            })
        });
        await_cook_event(
            &entered_rx,
            &winner,
            "first controller holds ownership at provider boundary",
        );
        let loser = scope.spawn(|| {
            run_cook(CookContext {
                store: Some(&store),
                lifecycle_store: Some(&lifecycle_store),
                side_effects: Some(CookSideEffects::new(|_, _, _, _| Ok(serde_json::json!({})))),
                ..CookContext::new(loser, Arc::new(UnusedExecutor))
            })
        });
        let loser_result = loser.join().unwrap();
        release_tx.send(()).expect("allow owner to finish handoff");
        (winner.join().unwrap(), loser_result)
    });
    assert_eq!(
        winner_result
            .expect("one controller advances the Cook")
            .value
            .status,
        CookStatus::InFlight
    );
    let contention = loser_result.expect_err("another controller cannot advance the same Cook");
    assert_eq!(contention.retryable, Some(true));
    assert!(contention.message.contains("already being driven"));
    let recipe = store.load_recipe(&cook_id).expect("creator recipe");
    let creator_options = super::super::reconstruct_options_with_dispatcher(
        &recipe,
        Some(Arc::new(AcceptedDetachedAttemptDispatcher)),
    )
    .expect("creator options");
    let record_before = lifecycle_store
        .read_record(&creator_options.identity.initial_run_id)
        .expect("running creator record");
    let plan_before = lifecycle_store
        .read_controller_plan(&creator_options.identity.initial_run_id)
        .expect("creator controller plan");
    assert_eq!(record_before.state(), RunExecutionState::Running);
    assert_eq!(plan_before.plan_id, "creator-plan");
    assert_eq!(
        recipe.attempts[0].plan.plan_id, plan_before.plan_id,
        "the recipe creator's immutable first plan must match the lifecycle plan"
    );
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    creator_options.identity.initial_run_id
}

/// Detached dispatcher that accepts the attempt and keeps the plan it was
/// handed, as the Lab receives it.
#[derive(Debug)]
struct PlanCapturingDetachedDispatcher {
    plans: Arc<Mutex<Vec<AgentTaskPlan>>>,
}

impl AgentTaskCookAttemptDispatcher for PlanCapturingDetachedDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(serde_json::json!({ "kind": "test-plan-capturing-detached" }))
    }

    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        self.plans.lock().expect("plans").push(plan.clone());
        AcceptedDetachedAttemptDispatcher.dispatch_attempt(plan, run_id, baseline)
    }
}

/// A detached engine (Lab) reads its own data root, which holds none of the
/// Cook's operator feedback. The controller hands pending feedback over in the
/// dispatched plan and acknowledges it once the handoff is accepted; the
/// executing engine projects the handed-off findings for its provider.
#[test]
fn detached_dispatch_carries_pending_operator_feedback_to_the_executing_engine() {
    use crate::agent_task_feedback::{CookFeedbackStore, FeedbackState};
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-detached-feedback";
        let plans = Arc::new(Mutex::new(Vec::new()));
        let options = batch_cook_options(
            cook_id,
            Arc::new(PlanCapturingDetachedDispatcher {
                plans: Arc::clone(&plans),
            }),
        );
        let run_id = options.identity.initial_run_id.clone();
        let mut config = homeboy_core::defaults::load_config();
        config.agent_task.prompt_templates.insert(
            "feedback".to_string(),
            "Address the operator feedback.".to_string(),
        );
        homeboy_core::defaults::save_config(&config).unwrap();
        let feedback = CookFeedbackStore::new(test_lifecycle_store().data_root());
        feedback
            .submit(
                cook_id,
                "reviewed",
                "operator",
                "review",
                "rebase onto main",
                "k1",
            )
            .unwrap();

        run_cook(CookContext {
            side_effects: Some(CookSideEffects::new(|_, _, _, _| Ok(serde_json::json!({})))),
            ..CookContext::new(options, Arc::new(UnusedExecutor))
        })
        .expect("the attempt is handed off");

        let mut request = plans.lock().unwrap()[0].tasks[0].clone();
        assert_eq!(
            request.inputs["homeboy"]["cook_feedback"][0]["text"],
            "rebase onto main"
        );
        // Retry admission still recognizes the dispatched plan as the recipe's.
        let recipe = super::super::load_recipe(cook_id).unwrap();
        assert!(super::super::execution::cook_retry_plans_match(
            &recipe.attempts[0].plan,
            &agent_task_lifecycle::load_plan(&run_id).unwrap(),
        ));
        let consumed = feedback.list(cook_id).unwrap();
        assert_eq!(consumed[0].state, FeedbackState::Consumed);
        assert_eq!(
            consumed[0].consumed_by_attempt_id.as_deref(),
            Some(run_id.as_str())
        );

        // The Lab submits the handed-off plan into its own store.
        let remote = homeboy_core::test_support::HermeticTestContext::new();
        let remote_store = AgentTaskLifecycleStore::new(remote.path_roots());
        let remote_plan = AgentTaskPlan::new(cook_id, vec![request.clone()]);
        agent_task_lifecycle::submit_plan_in_store(&remote_store, &remote_plan, Some(&run_id))
            .unwrap();
        let context = crate::agent_task_schedule::AgentTaskExecutionContext {
            plan_id: cook_id.to_string(),
            run_id: Some(run_id),
            attempt: 1,
            cancellation: Default::default(),
            lifecycle_store: Some(remote_store),
            provider_capacity_key: None,
            cook_attempt_scratch: None,
        };
        assert!(
            crate::agent_task_feedback::prepare_request(&mut request, &context)
                .unwrap()
                .is_none(),
            "the controller owns acknowledgment of handed-off feedback"
        );
        assert!(request
            .instructions
            .contains("Address the operator feedback."));
        assert!(request.instructions.contains("rebase onto main"));
        assert_eq!(
            request.inputs["homeboy"]["cook_feedback"][0]["text"],
            "rebase onto main"
        );

        // A feedback rework that arrives without its feedback fails before
        // its provider re-runs the original prompt.
        request.inputs["homeboy"]["cook_feedback"] = serde_json::json!([]);
        request.inputs["cook_loop"] = serde_json::json!({"operator_feedback": true});
        let error = crate::agent_task_feedback::prepare_request(&mut request, &context)
            .expect_err("a rework without feedback is refused");
        assert_eq!(error.details["field"], "cook_feedback");
    });
}

/// with no operator template declared, every Cook
/// projection together leaves the model-visible prompt exactly the operator's
/// prompt; the facts travel as structured request data.
#[test]
fn finalizing_request_keeps_operator_prompt_and_projects_gates_as_data() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let mut options = batch_cook_options(
            "dispatched-prompt-operator-owned",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.finalization.no_finalize = false;
        options.gates.verify = vec!["homeboy review test sample-plugin".to_string()];
        options.gates.private_verify = vec!["private-gate --token secret".to_string()];
        let original_instructions = options.identity.initial_plan.tasks[0].instructions.clone();

        project_controller_owned_gate_contract(&mut options);
        project_initial_finalizing_review_form_contract(&mut options)
            .expect("project review-form contract");
        project_attempt_prompt_template(&mut options);

        let request = &options.identity.initial_plan.tasks[0];
        assert_eq!(request.instructions, original_instructions);
        assert_eq!(
            request.inputs["homeboy"]["gates"]["verify"],
            serde_json::json!(["homeboy review test sample-plugin"])
        );
        let gates = &request.inputs["homeboy"]["gates"];
        assert_eq!(gates["owner"], "controller");
        assert_eq!(gates["private_verify_count"], 1);
        assert!(!request
            .inputs
            .to_string()
            .contains("private-gate --token secret"));
        let declaration = request
            .output_declarations
            .iter()
            .find(|declaration| declaration.name == "review_form")
            .expect("review form declaration");
        assert_eq!(
            declaration.structural_schema["properties"].get("verification"),
            None,
            "the declared review_form schema must not request agent-run verification"
        );
    });
}

#[cfg(unix)]
#[test]
fn cook_gate_env_fixtures_are_readable_in_the_provider_session() {
    use crate::agent_task_gate::{
        run_gate_command_with_policy_and_runtime_tmpdir_and_environment, AgentTaskGateRevealPolicy,
        AgentTaskGateStatus, AgentTaskGateVisibility,
    };
    use crate::agent_task_provider::{
        test_pi::FakePi, AgentTaskProviderCatalog, ExtensionProviderAgentTaskExecutor,
    };

    homeboy_core::test_support::with_isolated_home(|home| {
        let fixture = home.path().join("fixture directory");
        std::fs::create_dir(&fixture).unwrap();
        std::fs::write(fixture.join("content"), "fixture bytes").unwrap();
        let gate = r#"test "$(cat "$FOO/content")" = 'fixture bytes'"#;
        let unavailable = r#"test -f "${MISSING_FIXTURE}/content""#;
        let fake = FakePi::new(&format!(
            r#"
{gate} || exit 20
[ -z "$(find "$FOO" \( -perm -200 -o -perm -020 -o -perm -002 \) -print)" ] || exit 21
[ -z "${{MISSING_FIXTURE+x}}" ] || exit 22
IFS= read -r prompt || exit 23
printf '%s' "$prompt" | grep -F 'Not runnable in this session (unavailable gate env: MISSING_FIXTURE)' >/dev/null || exit 24
printf '%s' "$prompt" | grep -F 'it is not a blocker' >/dev/null || exit 25
{}
"#,
            FakePi::answer("fixture checked")
        ));
        let mut options =
            batch_cook_options("gate-env", Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_plan.tasks = vec![fake.request("gate-env")];
        options.gates.verify = vec![gate.into(), unavailable.into()];
        let environment = &mut options.gates.gate_environment;
        environment.variables.extend([
            ("FOO".into(), fixture.display().to_string()),
            (
                "MISSING_FIXTURE".into(),
                home.path().join("missing").display().to_string(),
            ),
        ]);
        let report = run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
            home.path(),
            0,
            gate,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            None,
            environment,
            &[],
        )
        .unwrap();
        assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");

        project_controller_owned_gate_contract(&mut options);
        let aggregate = AgentTaskScheduler::new(Arc::new(
            ExtensionProviderAgentTaskExecutor::from_catalog(AgentTaskProviderCatalog {
                providers: vec![fake.provider()],
                version: None,
            }),
        ))
        .run(options.identity.initial_plan);
        // The test's isolated data root must be removable even though the
        // fixture snapshot is deliberately sealed during the provider run.
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(
                crate::agent_task_gate::data_inputs::store_root()
                    .unwrap()
                    .join("provider-fixtures"),
            )
            .status();
        assert_eq!(aggregate.totals.succeeded, 1, "{aggregate:?}");
        assert_eq!(
            aggregate.outcomes[0].summary.as_deref(),
            Some("fixture checked")
        );
    });
}

/// A complete externally-prepared candidate: the original cook failed before a
/// provider was accepted, while a separate immutable source commit is ready to
/// be promoted and adopted.
struct CandidateAdoptionFixture {
    _temp: tempfile::TempDir,
    source: std::path::PathBuf,
    provider: std::path::PathBuf,
    target: std::path::PathBuf,
    candidate: String,
    cook_id: String,
    run_id: String,
    options: CookRequest,
}

impl CandidateAdoptionFixture {
    fn new(
        cook_id: &str,
        max_attempts: u32,
        max_same_provider_retries: u32,
        no_finalize: bool,
        dispatcher: Option<Arc<dyn AgentTaskCookAttemptDispatcher>>,
    ) -> Self {
        Self::new_with_execution_budget(
            cook_id,
            max_attempts,
            max_attempts,
            max_same_provider_retries,
            no_finalize,
            dispatcher,
        )
    }

    fn new_with_execution_budget(
        cook_id: &str,
        max_attempts: u32,
        max_provider_executions: u32,
        max_same_provider_retries: u32,
        no_finalize: bool,
        dispatcher: Option<Arc<dyn AgentTaskCookAttemptDispatcher>>,
    ) -> Self {
        Self::new_with_execution_budget_and_recovery(
            cook_id,
            max_attempts,
            max_provider_executions,
            max_same_provider_retries,
            no_finalize,
            dispatcher,
            true,
        )
    }

    fn new_without_recovery(
        cook_id: &str,
        max_attempts: u32,
        max_same_provider_retries: u32,
        no_finalize: bool,
        dispatcher: Option<Arc<dyn AgentTaskCookAttemptDispatcher>>,
    ) -> Self {
        Self::new_with_execution_budget_and_recovery(
            cook_id,
            max_attempts,
            max_attempts,
            max_same_provider_retries,
            no_finalize,
            dispatcher,
            false,
        )
    }

    fn new_with_execution_budget_and_recovery(
        cook_id: &str,
        max_attempts: u32,
        max_provider_executions: u32,
        max_same_provider_retries: u32,
        no_finalize: bool,
        dispatcher: Option<Arc<dyn AgentTaskCookAttemptDispatcher>>,
        authenticate_recovery: bool,
    ) -> Self {
        let temp = tempfile::tempdir().expect("temporary adoption repositories");
        let source = temp.path().join("source");
        let target = temp.path().join("target");
        std::fs::create_dir(&source).expect("create source repository");
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(cwd).execute(&args);
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        // The fixture declares `base: "main"`, and promotion verifies that base
        // exists on origin. Without an explicit initial branch this repo inherits
        // the host's `init.defaultBranch` — still `master` on stock git — so the
        // declared base never resolves and every adoption test fails on a machine
        // that has not opted into `main`.
        git(&source, &["init", "--initial-branch=main"]);
        git(&source, &["config", "user.email", "agent@example.test"]);
        git(&source, &["config", "user.name", "Agent"]);
        std::fs::write(source.join("lib.rs"), "base\n").unwrap();
        git(&source, &["add", "lib.rs"]);
        git(&source, &["commit", "-m", "base"]);
        let base = homeboy_test_support::git::output(&source, &["rev-parse", "HEAD"]);
        git(
            &source,
            &["remote", "add", "origin", source.to_str().unwrap()],
        );
        git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                "fixture-candidate",
                target.to_str().unwrap(),
                "HEAD",
            ],
        );
        homeboy_core::worktree::adopt(homeboy_core::worktree::WorktreeAdoptOptions {
            handle: format!("fixture@{cook_id}"),
            path: target.display().to_string(),
            kind: Some("test-fixture".to_string()),
            provenance: None,
        })
        .expect("register adopted candidate target workspace");
        std::fs::write(source.join("lib.rs"), "candidate\n").unwrap();
        git(&source, &["commit", "-am", "candidate"]);
        let candidate = homeboy_test_support::git::output(&source, &["rev-parse", "HEAD"]);
        let provider = temp.path().join("promotion-provider.sh");
        homeboy_test_support::write_executable(&provider, format!(
                "#!/bin/sh\ncat >/dev/null\ngit -C {target} fetch origin {candidate}\ngit -C {target} reset --hard --quiet FETCH_HEAD\nprintf '{{\"schema\":\"homeboy/agent-task-promotion-apply-response/v1\",\"workspace_path\":\"{target}\",\"command_evidence\":[]}}'\n",
                target = target.display(),
            ), 0o755)
        .unwrap();

        let run_id = format!("{cook_id}-attempt-1");
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.provider_transport.attempt_dispatcher = dispatcher;
        options.identity.initial_run_id = run_id.clone();
        options.workspace.source_worktree_path = Some(source.clone());
        options.workspace.task_base_sha = Some(base.clone());
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec![provider.display().to_string()],

                ..Default::default()
            });
        options.gates.verify = vec!["test \"$(cat lib.rs)\" = candidate".to_string()];
        options.retry_policy.max_attempts = max_attempts;
        options.identity.initial_plan.options.execution_budget =
            crate::agent_task_scheduler::AgentTaskExecutionBudget::new(
                max_provider_executions,
                max_same_provider_retries,
                0,
            );
        options.finalization.no_finalize = no_finalize;
        options.finalization.head = Some("fix/8058".to_string());
        if let Ok(caller) = std::env::var("HOMEBOY_CALLER_CONTEXT") {
            options.identity.initial_plan.metadata["client_context"] =
                serde_json::json!({"caller_context": caller});
            crate::caller_context::put_caller_workspace(
                &mut options.identity.initial_plan.metadata,
                serde_json::json!({
                    "repository": "homeboy", "working_directory": target,
                }),
            );
        }
        super::super::persist_initial_recipe(&options).unwrap();

        let mut fixture = Self {
            _temp: temp,
            source,
            provider,
            target,
            candidate,
            cook_id: cook_id.to_string(),
            run_id,
            options,
        };
        if authenticate_recovery {
            fixture.authenticate_pre_provider_recovery();
        }
        fixture
    }

    fn authenticate_pre_provider_recovery(&mut self) {
        agent_task_lifecycle::record_lab_offload_phase(
            &self.run_id,
            "fixture-lab",
            "lab_handoff_preacceptance",
            None,
            None,
            Some(&self.options.identity.initial_plan),
        )
        .unwrap();
        let attempt = super::super::load_recipe(&self.cook_id)
            .unwrap()
            .attempts
            .iter()
            .find(|attempt| attempt.run_id == self.run_id)
            .unwrap()
            .attempt;
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            &self.cook_id,
            attempt,
            &self.run_id,
        )
        .unwrap();
        agent_task_lifecycle::record_pre_execution_failure(
            &self.run_id,
            &self.options.identity.initial_plan,
            "lab_handoff_preacceptance",
            &Error::internal_unexpected("fixture pre-provider transport failure"),
        )
        .unwrap();
        let record = agent_task_lifecycle::reconcile_status(&self.run_id).unwrap();
        assert_eq!(
            record.state(),
            homeboy_lifecycle_contract::RunExecutionState::Failed
        );
        assert!(candidate_adoption_source_in_store(
            &test_lifecycle_store(),
            &record,
            &self.options.identity.initial_plan.tasks[0]
        )
        .is_ok());
    }

    fn adopt(
        &self,
        dispatcher: impl FnOnce(&Value) -> Result<Option<Arc<dyn AgentTaskCookAttemptDispatcher>>>,
        executor: SharedAgentTaskExecutor,
        backend: &mut CaptureBackend,
    ) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
        adopt_cook_candidate(
            &self.run_id,
            &self.candidate,
            AgentTaskCandidateAdoptionOptions {
                ai_model: Some("openai/gpt-5.6-terra".to_string()),
                replace_interrupted: false,
                reconstruct_dispatcher: Some(Box::new(dispatcher)),
                executor: Some(executor),
                backend: Some(backend),
                ..Default::default()
            },
        )
    }
}

/// #20317: a component already carries lint findings in a file the candidate
/// touches. The operator declared a plain `homeboy review lint <component>`
/// gate, which Cook resolves to the Cook-base differential form. A candidate
/// that adds no findings passes it and publishes, as CI's differential lint
/// does; one that adds a finding fails it as a new failure. The full-scope
/// form still stops baseline-red, as #20257 requires of any opaque command
/// gate that is red on base.
#[cfg(unix)]
#[test]
fn plain_lint_gate_scoped_to_cook_base_matches_ci_on_lint_debt() {
    let plain = "homeboy review lint fixture";
    let scoped = crate::agent_task_gate::lint_scope::cook_scoped_lint_gate(plain)
        .expect("plain lint gate resolves to the Cook-base form");
    for (case, gate, candidate_line, expected) in [
        (
            "lint-debt-clean",
            scoped.as_str(),
            "clean();\n",
            "draft_published",
        ),
        // The gate failure is a candidate regression that a retry may fix.
        (
            "lint-debt-new",
            scoped.as_str(),
            "FINDING new();\n",
            "durable_failure",
        ),
        ("lint-debt-full", plain, "clean();\n", "durable_failure"),
    ] {
        homeboy_core::test_support::with_isolated_home(|home| {
            // A stand-in `homeboy review lint`: a line containing FINDING is a
            // finding. Unscoped, it reports every finding in the tree. With
            // `--changed-since`, it fails only when a changed file has more
            // findings than it had at that base, as Homeboy's lint baseline does.
            let bin = home.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let since_log = home.path().join("lint-since");
            homeboy_test_support::write_executable(
                &bin.join("homeboy"),
                format!(
                    r#"#!/bin/sh
since=
while [ $# -gt 0 ]; do
  case "$1" in --changed-since) since=$2; shift ;; esac
  shift
done
if [ -z "$since" ]; then
  git show HEAD:legacy.php >> '{log}'
  found=$(git grep -c FINDING | wc -l)
  [ "$found" -eq 0 ] || {{ git grep -n FINDING; exit 1; }}
  exit 0
fi
[ "$HOMEBOY_LINT_BASE" = "$since" ] || {{ echo 'lint base is not the changed-since base'; exit 2; }}
echo "$since" >> '{log}'
for file in $(git diff --name-only "$since"); do
  now=$(grep -c FINDING "$file")
  was=$(git show "$since:$file" 2>/dev/null | grep -c FINDING)
  [ "$now" -le "$was" ] || {{ echo "$file: new lint finding"; exit 1; }}
done
"#,
                    log = since_log.display()
                ),
                0o755,
            )
            .unwrap();
            let _path = homeboy_core::test_support::EnvVarGuard::set(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            );
            // The publication path of a recovered candidate, as in
            // `dirty_destination_recovery_actions_commit_review_and_adopt_through_publication`.
            let mut fixture =
                CandidateAdoptionFixture::new_without_recovery(case, 2, 1, false, None);
            let git = |args: &[&str]| homeboy_test_support::git::output(&fixture.source, args);
            // The base already has lint debt in the file the candidate edits.
            std::fs::write(fixture.source.join("legacy.php"), "FINDING old();\n").unwrap();
            git(&["add", "legacy.php"]);
            git(&["commit", "-m", "lint debt"]);
            let base = git(&["rev-parse", "HEAD"]);
            fixture.options.workspace.task_base_sha = Some(base.clone());
            fixture.options.gates.verify = vec![gate.to_string()];
            persist_initial_recipe(&fixture.options).unwrap();
            git(&["checkout", "-q", "-b", "lint-candidate"]);
            std::fs::write(
                fixture.source.join("legacy.php"),
                format!("FINDING old();\n{candidate_line}"),
            )
            .unwrap();
            let mut invalid_input = Error::validation_invalid_argument(
                "to_worktree",
                "explicit Cook checkout must be clean before its first provider execution",
                Some(fixture.source.display().to_string()),
                None,
            );
            invalid_input.details["dirty_candidate_adoption"] = serde_json::json!({
                "workspace": fixture.source,
                "reason": "first_provider_admission",
            });
            super::super::materialize_initial_cook_attempt(&fixture.options).unwrap();
            agent_task_lifecycle::record_pre_execution_failure(
                &fixture.run_id,
                &fixture.options.identity.initial_plan,
                "cook_pre_execution",
                &invalid_input,
            )
            .unwrap();
            git(&["commit", "-am", "candidate"]);
            fixture.candidate = git(&["rev-parse", "HEAD"]);
            std::fs::write(
                &fixture.provider,
                format!(
                    "#!/bin/sh\ncat >/dev/null\ngit -C {target} fetch origin {candidate}\ngit -C {target} reset --hard --quiet FETCH_HEAD\nprintf '{{\"schema\":\"homeboy/agent-task-promotion-apply-response/v1\",\"workspace_path\":\"{target}\",\"command_evidence\":[]}}'\n",
                    target = fixture.target.display(),
                    candidate = fixture.candidate,
                ),
            )
            .unwrap();

            let mut backend = CaptureBackend {
                hydrate_run_id: Some(fixture.run_id.clone()),
                ..Default::default()
            };
            let result = fixture
                .adopt(|_| Ok(None), Arc::new(ReviewFormOnlyExecutor), &mut backend)
                .unwrap();
            assert_eq!(
                result.value.status.as_str(),
                expected,
                "{case}: {:#?}",
                result.value
            );
            assert_eq!(backend.created, expected == "draft_published", "{case}");
            if gate == scoped {
                // The scoped gate diffed from the Cook base, never full scope.
                let since = std::fs::read_to_string(&since_log).unwrap();
                assert!(
                    since.lines().next() == Some(base.as_str()),
                    "{case}: {since}"
                );
            } else {
                // This gate fails on both trees, but only the candidate is run.
                let runs = std::fs::read_to_string(&since_log).unwrap();
                let lines: Vec<_> = runs.lines().collect();
                assert!(!lines.is_empty());
                assert!(
                    lines
                        .chunks_exact(2)
                        .all(|run| run == ["FINDING old();", "clean();"])
                        && lines.len() % 2 == 0,
                    "every gate execution must use the candidate: {runs}"
                );
            }
            let gate = &result.value.attempts[0]
                .promotion
                .as_ref()
                .unwrap()
                .deterministic_gates[0];
            match case {
                "lint-debt-clean" => assert_eq!(
                    gate.status,
                    crate::agent_task_gate::AgentTaskGateStatus::Succeeded,
                    "{gate:#?}"
                ),
                "lint-debt-new" => {
                    assert_eq!(
                        gate.status,
                        crate::agent_task_gate::AgentTaskGateStatus::Failed,
                        "{gate:#?}"
                    );
                    assert!(gate.stdout.contains("legacy.php: new lint finding"));
                }
                _ => assert_eq!(
                    gate.status,
                    crate::agent_task_gate::AgentTaskGateStatus::Failed
                ),
            }
        });
    }
}

#[cfg(unix)]
#[test]
fn adoption_rejects_component_workspace_escapes_before_execution() {
    for (case, component, field) in [
        ("relative", "../outside", "promotion_provider.patch"),
        ("absolute", "/outside", "promotion_provider.patch"),
        ("symlink", "component", "component_cwd"),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let fixture = CandidateAdoptionFixture::new(case, 1, 0, true, None);
            let external = tempfile::tempdir().unwrap();
            if case == "symlink" {
                std::os::unix::fs::symlink(external.path(), fixture.source.join("component"))
                    .unwrap();
            }
            let provider_started = fixture.source.parent().unwrap().join("provider-started");
            let gate_started = fixture.source.parent().unwrap().join("gate-started");
            std::fs::write(
                &fixture.provider,
                format!("#!/bin/sh\ntouch {}\n", provider_started.display()),
            )
            .unwrap();
            let mut recipe = super::super::load_recipe(&fixture.cook_id).unwrap();
            recipe.attempts[0].plan.metadata["gate_workspace"] =
                serde_json::json!({"component_cwd": component});
            recipe.gate_policy["verify"] =
                serde_json::json!([format!("touch {}", gate_started.display())]);
            let path = homeboy_core::paths::homeboy_data()
                .unwrap()
                .join("agent-task-cooks")
                .join(&fixture.cook_id)
                .join("recipe.json");
            std::fs::write(path, serde_json::to_vec(&recipe).unwrap()).unwrap();
            let error = fixture
                .adopt(
                    |_| Ok(None),
                    Arc::new(UnusedExecutor),
                    &mut CaptureBackend::default(),
                )
                .expect_err(case);
            assert_eq!(error.details["field"], field, "{case}");
            assert!(
                !provider_started.exists(),
                "{case}: provider must not execute"
            );
            assert!(!gate_started.exists(), "{case}: gate must not execute");
        });
    }
}

#[test]
fn cook_persists_controller_admission_timeout_before_provider_execution() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-admission-timeout";
        let run_id = "cook-admission-timeout-attempt-1";
        let mut options = batch_cook_options(
            cook_id,
            Arc::new(AdmissionFailingAttemptDispatcher {
                message: "timed out waiting for controller generation admission",
                runtime_recovery: None,
                phase: "controller_admission",
                retryable: true,
            }),
        );
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec!["fixture-provider".to_string()],

                ..Default::default()
            });
        options.identity.initial_run_id = run_id.to_string();
        let result = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("cook returns the persisted dispatch failure");

        assert_eq!(result.exit_code, 1);
        let successor = format!("{run_id}-transport-retry");
        assert_eq!(
            result.value.latest_run_id.as_deref(),
            Some(successor.as_str())
        );
        assert_eq!(
            result.value.history_run_ids,
            vec![run_id, successor.as_str()]
        );
        let record =
            agent_task_lifecycle::reconcile_status(run_id).expect("returned attempt is resolvable");
        assert_eq!(
            agent_task_lifecycle::exact_record(&successor)
                .unwrap()
                .provider_executions_consumed(),
            0
        );
        let retry = crate::agent_task_service::retry(
            &successor,
            crate::agent_task_service::AgentTaskRetryOptions {
                new_run_id: Some("cook-admission-timeout-retry"),
                ..Default::default()
            },
        )
        .expect("the latest zero-execution failure reserves a complete retry")
        .record;
        assert_eq!(retry.state(), RunExecutionState::Queued);
        assert!(
            serde_json::to_value(retry.execution_scheduling()).unwrap()["current_intent_id"]
                .is_string()
        );

        assert_eq!(
            record.state(),
            homeboy_lifecycle_contract::RunExecutionState::Failed
        );
        assert!(record.provider_handles().is_empty());
        assert_eq!(record.provider_executions_consumed(), 0);
        assert_eq!(
            record.runner_phase().failure()["phase"],
            "controller_admission"
        );
        assert_eq!(retry.retry_of(), Some(successor.as_str()));
        assert_eq!(
            retry.retry_lineage().unwrap().origin.as_ref().unwrap()["pre_execution_failure"]
                ["phase"],
            "controller_admission"
        );
    });
}

#[test]
fn pending_issue_cook_ensures_native_destination_at_declared_base_pin() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let recipe_context = homeboy_core::test_support::HermeticTestContext::new();
        let recipe_store = CookRecipeStore::new(recipe_context.path_roots());
        let lifecycle_store = AgentTaskLifecycleStore::new(recipe_context.path_roots());
        let remote = tempfile::tempdir().expect("bare origin");
        homeboy_test_support::git::run(remote.path(), &["init", "--bare", "--quiet"]);
        let source = home.path().join("Developer/fixture");
        std::fs::create_dir_all(&source).expect("source directory");
        for args in [
            vec!["init", "--quiet", "-b", "main"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Homeboy Test"],
        ] {
            homeboy_test_support::git::run(&source, &args);
        }
        std::fs::write(source.join("homeboy.json"), r#"{"id":"fixture"}"#)
            .expect("component manifest");
        homeboy_test_support::git::run(&source, &["add", "."]);
        homeboy_test_support::git::run(&source, &["commit", "--quiet", "-m", "base"]);
        homeboy_test_support::git::run(
            &source,
            &[
                "remote",
                "add",
                "origin",
                remote.path().to_str().expect("origin path"),
            ],
        );
        homeboy_test_support::git::run(&source, &["push", "--quiet", "-u", "origin", "main"]);
        let pin = homeboy_test_support::git::output(&source, &["rev-parse", "HEAD"]);
        let upstream = tempfile::tempdir().expect("upstream checkout");
        homeboy_test_support::git::run(
            &std::env::current_dir().unwrap(),
            &[
                "clone",
                "--quiet",
                "--branch",
                "main",
                remote.path().to_str().expect("origin path"),
                upstream.path().to_str().expect("upstream path"),
            ],
        );
        for args in [
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Homeboy Test"],
        ] {
            homeboy_test_support::git::run(upstream.path(), &args);
        }
        std::fs::write(upstream.path().join("moving-base.txt"), "new base\n")
            .expect("advance upstream base");
        homeboy_test_support::git::run(upstream.path(), &["add", "moving-base.txt"]);
        homeboy_test_support::git::run(
            upstream.path(),
            &["commit", "--quiet", "-m", "advance base"],
        );
        homeboy_test_support::git::run(upstream.path(), &["push", "--quiet"]);
        homeboy_test_support::git::run(&source, &["fetch", "origin"]);
        let moving_base = homeboy_test_support::git::output(&source, &["rev-parse", "origin/main"]);
        assert_ne!(moving_base, pin);
        let cook_id = "native-provision";
        let run_id = "native-provision-run";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.workspace.to_worktree = "fixture@native-provision".to_string();
        options.identity.initial_plan.tasks[0].workspace.task_url =
            Some("https://example.test/issues/8017".into());
        options.identity.initial_plan.cook_prepared_base_sha = Some(pin.clone());
        options.identity.initial_plan.metadata["cook_provision"] = serde_json::json!({
            "action": "lookup_pending",
            "kind": "provider",
            "handle": options.workspace.to_worktree,
            "provision_intent": {
                "repo": source,
                "base": "main",
                "head": "native-provision",
                "task_url": "https://example.test/issues/8017",
            },
            "lifecycle_intent": {
                "purpose": "agent_task_cook",
                "cleanup_policy": "remove_on_success",
            },
        });

        recipe_store
            .persist_initial_recipe(&options)
            .expect("persist durable recipe");
        materialize_initial_cook_attempt_with_stores(&recipe_store, &lifecycle_store, &options)
            .expect("materialize durable run");
        assert!(
            homeboy_core::worktree::resolve_if_present(&options.workspace.to_worktree)
                .expect("native lookup")
                .is_none()
        );

        materialize_pending_cook_workspace(&recipe_store, &lifecycle_store, &mut options)
            .expect("ensure native Cook destination");
        assert_eq!(
            options.workspace.task_base_sha.as_deref(),
            Some(pin.as_str())
        );
        assert_eq!(
            recipe_store.load_recipe(cook_id).unwrap().finalization["task_base_sha"],
            pin
        );
        let first_path = options
            .workspace
            .source_worktree_path
            .clone()
            .expect("bound native destination");
        let head = || homeboy_test_support::git::output(&first_path, &["rev-parse", "HEAD"]);
        assert_eq!(head(), pin, "creation itself must start at the pin");
        materialize_pending_cook_workspace(&recipe_store, &lifecycle_store, &mut options)
            .expect("re-admit native Cook destination");
        // A previously created destination can have the newer upstream commit
        // even when the local tracking ref no longer shows it.
        homeboy_test_support::git::run(&first_path, &["merge", "--ff-only", &moving_base]);
        homeboy_test_support::git::run(&source, &["update-ref", "refs/remotes/origin/main", &pin]);
        validate_cook_workspace(&options).expect("admit upstream-only history and restore the pin");
        assert_eq!(head(), pin);

        let record = homeboy_core::worktree::resolve_if_present(&options.workspace.to_worktree)
            .expect("native lookup")
            .expect("native record");
        assert_eq!(record.run_id.as_deref(), Some(run_id));
        assert_eq!(
            record.cleanup_policy,
            homeboy_core::worktree::CleanupPolicy::RemoveWhenSafe
        );
        assert_eq!(record.worktree_path, first_path.display().to_string());
        let plan = lifecycle_store
            .read_controller_plan(run_id)
            .expect("persisted controller plan");
        assert_eq!(plan.metadata["cook_provision"]["action"], "existing");
        assert_eq!(
            plan.metadata["cook_provision"]["provider_identity"],
            "native"
        );
        assert!(plan.metadata["cook_provision"]
            .get("workspace_identity")
            .is_none());
        assert_eq!(
            plan.tasks[0].workspace.root.as_deref(),
            Some(first_path.to_str().expect("UTF-8 native path"))
        );
    });
}

#[test]
fn lab_preacceptance_failure_falls_back_before_ensuring_one_worktree() {
    use homeboy_lab_contract::{
        EffectiveExecutionPlacement, ExecutionPlacementDecision, ExecutionPlacementRequirement,
        Placement, RunnerSelectionSource,
    };

    #[derive(Debug)]
    struct RejectingLab {
        decision: ExecutionPlacementDecision,
        run_id: String,
        handle: String,
        probes: Arc<AtomicUsize>,
    }
    impl AgentTaskCookAttemptDispatcher for RejectingLab {
        fn durable_recipe(&self) -> Result<Value> {
            Ok(
                serde_json::json!({"kind":"lab", "runner_id":"fixture-lab", "execution_placement_decision":self.decision}),
            )
        }
        fn placement_decision(&self) -> Option<&ExecutionPlacementDecision> {
            Some(&self.decision)
        }
        fn allows_preacceptance_fallback(&self) -> bool {
            true
        }
        fn prepare_for_cook(&self) -> Result<()> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            let record = agent_task_lifecycle::exact_record(&self.run_id)?;
            assert_eq!(record.execution_placement_decision(), Some(&self.decision));
            assert_eq!(record.provider_executions_consumed(), 0);
            assert!(homeboy_core::worktree::resolve_if_present(&self.handle)?.is_none());
            Err(Error::validation_invalid_argument(
                "runner",
                "injected Lab preacceptance refusal",
                None,
                None,
            ))
        }
        fn dispatch_attempt(
            &self,
            _: AgentTaskPlan,
            _: &str,
            _: Option<&DerivedCookBaselineCapability>,
        ) -> Result<()> {
            panic!("preacceptance failure must not dispatch or retry Lab")
        }
    }

    for (requested, required, runner_source, local_allowed, replay, falls_back) in [
        (
            Placement::Auto,
            ExecutionPlacementRequirement::Either,
            RunnerSelectionSource::Policy,
            true,
            false,
            true,
        ),
        (
            Placement::Auto,
            ExecutionPlacementRequirement::Either,
            RunnerSelectionSource::Policy,
            true,
            true,
            true,
        ),
        (
            Placement::Auto,
            ExecutionPlacementRequirement::Either,
            RunnerSelectionSource::Policy,
            false,
            false,
            false,
        ),
        (
            Placement::Auto,
            ExecutionPlacementRequirement::Lab,
            RunnerSelectionSource::Policy,
            true,
            false,
            false,
        ),
        (
            Placement::Lab,
            ExecutionPlacementRequirement::Either,
            RunnerSelectionSource::Policy,
            true,
            false,
            false,
        ),
        (
            Placement::Auto,
            ExecutionPlacementRequirement::Either,
            RunnerSelectionSource::Explicit,
            true,
            false,
            false,
        ),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (_repo, source) =
                homeboy_core::test_support::shared_committed_git_repo_fixture("fixture");
            let git = homeboy_core::test_support::run_git_fixture_command;
            git(
                &source,
                &["remote", "add", "origin", source.to_str().unwrap()],
            );
            git(&source, &["fetch", "origin", "main"]);
            let cook_id = "lab-preacceptance";
            let handle = "fixture@lab-preacceptance";
            let run_id = format!("{cook_id}-run");
            let decision = ExecutionPlacementDecision::new(
                "fixture-policy",
                "v1",
                homeboy_lab_contract::ExecutionPlacementIdentity {
                    repository: "fixture".into(),
                    workspace: handle.into(),
                    task: "provider".into(),
                    candidate: None,
                    base: None,
                },
                requested,
                required,
                EffectiveExecutionPlacement::Lab,
                Some(homeboy_lab_contract::ExecutionPlacementRunnerSelection {
                    runner_id: "fixture-lab".into(),
                    source: runner_source,
                }),
                homeboy_lab_contract::ExecutionPlacementFallback {
                    local_allowed,
                    reason: None,
                },
                homeboy_lab_contract::ExecutionPlacementOverrideAuthorization {
                    authorized: false,
                    authority: None,
                },
            );
            let probes = Arc::new(AtomicUsize::new(0));
            let mut options = batch_cook_options(
                cook_id,
                Arc::new(RejectingLab {
                    decision,
                    run_id: run_id.clone(),
                    handle: handle.into(),
                    probes: probes.clone(),
                }),
            );
            options.identity.initial_plan.metadata["cook_provision"] = serde_json::json!({
                "action":"lookup_pending", "kind":"native", "handle":handle,
                "provision_intent":{"repo":source, "base":"main", "head":"lab-preacceptance"},
                "lifecycle_intent":{"purpose":"agent_task_cook", "cleanup_policy":"remove_on_success"},
            });
            let starts = Arc::new(AtomicUsize::new(0));
            let executor = Arc::new(RecordingImmediateSuccessExecutor {
                starts: starts.clone(),
            });
            if replay {
                // Drive only the durable startup boundary, simulating a
                // controller exit after fallback but before workspace lookup.
                let store = CookRecipeStore::from_current_data_root().unwrap();
                let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
                let mut staged = options.clone();
                let materialized = store.persist_initial_recipe_with_outcome(&staged).unwrap();
                super::super::cook_pre_execution::materialize_initial_cook_attempt_with_stores_outcome(
                    &store, &lifecycle, &staged, materialized.created,
                ).unwrap();
                let mut recipe = materialized.recipe;
                assert!(
                    super::super::cook_preacceptance::resolve_before_provisioning(
                        &store,
                        &lifecycle,
                        &mut recipe,
                        &mut staged,
                        None,
                        std::time::Duration::ZERO,
                    )
                    .unwrap()
                    .is_continue()
                );
                let record = agent_task_lifecycle::exact_record(&run_id).expect("fallback record");
                assert_eq!(
                    record
                        .execution_placement_outcome()
                        .map(|outcome| outcome.effective),
                    Some(homeboy_lab_contract::EffectiveExecutionPlacement::Local)
                );
                assert_eq!(record.provider_executions_consumed(), 0);
                let projected = crate::orchestration::project_record(&record, None, None).unwrap();
                let placement = serde_json::to_value(projected.placement).unwrap();
                assert_eq!(placement["decided"], "local");
                assert!(placement.get("ran").is_none());
                assert_eq!(starts.load(Ordering::SeqCst), 0);
                assert!(homeboy_core::worktree::resolve_if_present(handle)
                    .unwrap()
                    .is_none());
            }
            let result = run_cook(CookContext::new(options, executor));
            assert_eq!(probes.load(Ordering::SeqCst), 1, "{result:?}");
            let record = agent_task_lifecycle::exact_record(&run_id).expect("durable attempt");
            let receipt = record
                .lab_preacceptance()
                .expect("typed preacceptance receipt");
            assert_eq!(
                receipt.state,
                agent_task_lifecycle::LabPreacceptanceState::Failed
            );
            assert_eq!(receipt.runner_id, "fixture-lab");
            assert!(receipt.error_code.is_some());
            assert_eq!(
                starts.load(Ordering::SeqCst),
                usize::from(falls_back),
                "{result:?}"
            );
            let recipe = super::super::load_recipe(cook_id).expect("durable recipe");
            assert_eq!(recipe.attempts.len(), 1, "no transport retry");
            let provisioned = homeboy_core::worktree::resolve_if_present(handle).unwrap();
            assert_eq!(provisioned.is_some(), falls_back);
            if let Some(provisioned) = provisioned {
                let plan = agent_task_lifecycle::load_controller_plan(&run_id).unwrap();
                assert_eq!(
                    plan.tasks[0].workspace.root.as_deref(),
                    Some(provisioned.worktree_path.as_str())
                );
                let fallback = receipt.fallback.as_ref().expect("fallback receipt");
                assert_eq!(fallback.provider_executions_consumed, 0);
                assert_eq!(fallback.effective, EffectiveExecutionPlacement::Local);
                assert_eq!(recipe.preacceptance_fallback.as_ref(), Some(receipt));
                assert!(recipe.defaulted_gate_runner);
                let projected = crate::orchestration::project_record(&record, None, None).unwrap();
                let placement = serde_json::to_value(projected.placement).unwrap();
                assert_eq!(placement["requested"], "auto");
                assert_eq!(placement["decided"], "local");
                assert_eq!(
                    placement["reason"],
                    "Lab preacceptance failed on fixture-lab; fell back to local"
                );
                assert_eq!(placement["ran"], "local");
                assert_eq!(
                    recipe.promotion_transport["attempt_dispatch"]["kind"],
                    "local"
                );
                assert!(recipe.gate_policy["gate_environment"]["lab_runner"].is_null());
            } else {
                assert_eq!(record.provider_executions_consumed(), 0);
                assert!(receipt.fallback.is_none());
                assert!(recipe.preacceptance_fallback.is_none());
                assert_eq!(
                    recipe.promotion_transport["attempt_dispatch"]["kind"],
                    "lab"
                );
            }
        });
    }
}

/// A Lab runner briefly full of short-lived gate jobs refuses preacceptance
/// with `capacity_reached`. The Cook waits through it instead of failing as
/// `invalid_input` (#19733). A runner still full when the wait budget ends
/// returns the same attempt to resource admission without spending provider
/// or recovery budget (#19828); a hard refusal still fails on the first probe.
#[test]
fn lab_preacceptance_waits_through_transient_capacity_but_not_hard_refusals() {
    use homeboy_lab_contract::{
        EffectiveExecutionPlacement, ExecutionPlacementDecision, ExecutionPlacementRequirement,
        Placement, RunnerSelectionSource,
    };

    #[derive(Debug)]
    struct BusyLab {
        decision: ExecutionPlacementDecision,
        refusals: usize,
        reason: &'static str,
        probes: Arc<AtomicUsize>,
    }
    impl AgentTaskCookAttemptDispatcher for BusyLab {
        fn durable_recipe(&self) -> Result<Value> {
            Ok(serde_json::json!({
                "kind":"lab", "runner_id":"fixture-lab",
                "execution_placement_decision":self.decision,
            }))
        }
        fn placement_decision(&self) -> Option<&ExecutionPlacementDecision> {
            Some(&self.decision)
        }
        fn prepare_for_cook(&self) -> Result<()> {
            if self.probes.fetch_add(1, Ordering::SeqCst) >= self.refusals {
                return Ok(());
            }
            // The shape `lab_runner_availability_error` produces.
            Err(Error::new(
                homeboy_core::ErrorCode::ValidationInvalidArgument,
                "Invalid argument 'runner': Lab offload selected runner `fixture-lab` for `agent-task cook`, but that runner cannot accept jobs",
                serde_json::json!({
                    "field": "runner",
                    "runner_availability": { "reasons": [self.reason] },
                }),
            ))
        }
        fn pre_execution_failure_phase(&self) -> &'static str {
            "transport_dispatcher_prepare"
        }
        fn dispatch_attempt(
            &self,
            _: AgentTaskPlan,
            _: &str,
            _: Option<&DerivedCookBaselineCapability>,
        ) -> Result<()> {
            panic!("preacceptance must not dispatch")
        }
    }

    for (reason, refusals, expected_probes) in [
        ("capacity_reached", 1, 2),
        ("capacity_reached", usize::MAX, 1),
        ("stale_daemon", usize::MAX, 1),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (_repo, source) =
                homeboy_core::test_support::shared_committed_git_repo_fixture("fixture");
            let cook_id = "lab-preacceptance-wait";
            let handle = "fixture@lab-preacceptance-wait";
            let run_id = format!("{cook_id}-run");
            let decision = ExecutionPlacementDecision::new(
                "fixture-policy",
                "v1",
                homeboy_lab_contract::ExecutionPlacementIdentity {
                    repository: "fixture".into(),
                    workspace: handle.into(),
                    task: "provider".into(),
                    candidate: None,
                    base: None,
                },
                Placement::Lab,
                ExecutionPlacementRequirement::Lab,
                EffectiveExecutionPlacement::Lab,
                Some(homeboy_lab_contract::ExecutionPlacementRunnerSelection {
                    runner_id: "fixture-lab".into(),
                    source: RunnerSelectionSource::Explicit,
                }),
                homeboy_lab_contract::ExecutionPlacementFallback {
                    local_allowed: false,
                    reason: None,
                },
                homeboy_lab_contract::ExecutionPlacementOverrideAuthorization {
                    authorized: false,
                    authority: None,
                },
            );
            let probes = Arc::new(AtomicUsize::new(0));
            let mut options = batch_cook_options(
                cook_id,
                Arc::new(BusyLab {
                    decision,
                    refusals,
                    reason,
                    probes: probes.clone(),
                }),
            );
            options.identity.initial_plan.metadata["cook_provision"] = serde_json::json!({
                "action":"lookup_pending", "kind":"native", "handle":handle,
                "provision_intent":{"repo":source, "base":"main", "head":"lab-preacceptance-wait"},
                "lifecycle_intent":{"purpose":"agent_task_cook", "cleanup_policy":"remove_on_success"},
            });
            let store = CookRecipeStore::from_current_data_root().unwrap();
            let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
            let materialized = store.persist_initial_recipe_with_outcome(&options).unwrap();
            super::super::cook_pre_execution::materialize_initial_cook_attempt_with_stores_outcome(
                &store,
                &lifecycle,
                &options,
                materialized.created,
            )
            .unwrap();
            let mut recipe = materialized.recipe;
            let result = super::super::cook_preacceptance::resolve_before_provisioning(
                &store,
                &lifecycle,
                &mut recipe,
                &mut options,
                None,
                // A budget that ends at the first refusal stands in for a
                // runner that stays full for the whole admission wait.
                if refusals == usize::MAX {
                    std::time::Duration::ZERO
                } else {
                    std::time::Duration::from_secs(10)
                },
            );

            assert_eq!(probes.load(Ordering::SeqCst), expected_probes, "{reason}");
            let record = agent_task_lifecycle::exact_record(&run_id).expect("durable attempt");
            if refusals != usize::MAX {
                assert!(result
                    .expect("transient capacity is waited through")
                    .is_continue());
                let receipt = record.lab_preacceptance().expect("preacceptance receipt");
                assert_eq!(
                    receipt.state,
                    agent_task_lifecycle::LabPreacceptanceState::Ready
                );
                assert!(
                    record.runner_phase().failure().is_null(),
                    "{:?}",
                    record.runner_phase().failure()
                );
            } else if reason == "capacity_reached" {
                assert!(result.expect("a full runner requeues").is_break());
                assert_eq!(record.state(), RunExecutionState::Queued);
                assert!(record.lab_preacceptance().is_none());
                assert!(record.runner_phase().failure().is_null());
                assert_eq!(record.provider_executions_consumed(), 0);
                let scheduling = &serde_json::to_value(record.execution_scheduling()).unwrap();
                assert_eq!(scheduling["recovery_failures"], 0);
                assert!(scheduling["current_intent_id"].is_string());
            } else {
                result.expect_err("hard refusal fails immediately");
                let receipt = record.lab_preacceptance().expect("preacceptance receipt");
                assert_eq!(
                    receipt.state,
                    agent_task_lifecycle::LabPreacceptanceState::Failed
                );
                assert_eq!(
                    record.runner_phase().failure()["phase"],
                    "transport_dispatcher_prepare"
                );
            }
        });
    }
}

/// Two Cooks on one issue derive the same native destination. The one that
/// starts second must follow the live owner, not fail its claim.
#[test]
fn a_second_cook_provisioning_a_destination_a_live_cook_claimed_follows_it() {
    use fs4::fs_std::FileExt;
    homeboy_core::test_support::with_isolated_home(|home| {
        let remote = tempfile::tempdir().expect("bare origin");
        let source = home.path().join("Developer/fixture");
        std::fs::create_dir_all(&source).expect("source directory");
        std::fs::write(source.join("homeboy.json"), r#"{"id":"fixture"}"#)
            .expect("component manifest");
        let origin = remote.path().to_str().expect("origin path");
        for (dir, args) in [
            (remote.path(), vec!["init", "--bare", "--quiet"]),
            (source.as_path(), vec!["init", "--quiet", "-b", "main"]),
            (
                source.as_path(),
                vec!["config", "user.email", "test@example.com"],
            ),
            (
                source.as_path(),
                vec!["config", "user.name", "Homeboy Test"],
            ),
            (source.as_path(), vec!["add", "."]),
            (source.as_path(), vec!["commit", "--quiet", "-m", "base"]),
            (source.as_path(), vec!["remote", "add", "origin", origin]),
            (
                source.as_path(),
                vec!["push", "--quiet", "-u", "origin", "main"],
            ),
        ] {
            homeboy_test_support::git::run(dir, &args);
        }
        let handle = "fixture@fix-issue-6145-fixture";
        let pending = |cook_id: &str, dispatcher: Arc<dyn AgentTaskCookAttemptDispatcher>| {
            let mut options = batch_cook_options(cook_id, dispatcher);
            options.workspace.to_worktree = handle.to_string();
            options.identity.initial_plan.metadata["cook_provision"] = serde_json::json!({
                "action": "lookup_pending",
                "kind": "provider",
                "handle": handle,
                "provision_intent": {
                    "repo": source,
                    "base": "main",
                    "head": "fix/issue-6145-fixture",
                    "task_url": "https://example.test/issues/6145",
                },
                "lifecycle_intent": {
                    "purpose": "agent_task_cook",
                    "cleanup_policy": "remove_on_success",
                },
            });
            options
        };

        // The first Cook claims the destination and is still driving.
        let owner = "cook-6145-first";
        let mut first = pending(owner, Arc::new(AcceptedDetachedAttemptDispatcher));
        let recipes = super::super::cook_recipe::CookRecipeStore::from_environment().unwrap();
        let lifecycle_store = test_lifecycle_store();
        recipes.persist_initial_recipe(&first).unwrap();
        materialize_initial_cook_attempt_with_stores(&recipes, &lifecycle_store, &first).unwrap();
        materialize_pending_cook_workspace(&recipes, &lifecycle_store, &mut first).unwrap();
        let lock_path = homeboy_core::paths::homeboy_data()
            .unwrap()
            .join("agent-task-cooks")
            .join(owner)
            .join("driver.lock");
        let driver = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("driver lock");
        assert!(driver.try_lock_exclusive().expect("hold driver lock"));

        let dispatches = Arc::new(AtomicUsize::new(0));
        let second = pending(
            "cook-6145-second",
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: dispatches.clone(),
            }),
        );
        let result = run_cook(CookContext::new(second, Arc::new(UnusedExecutor)))
            .expect("the second Cook follows the live owner");
        assert_eq!(result.value.status.as_str(), "superseded_by_active_cook");
        assert_eq!(result.exit_code, 0);
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);
        assert!(result.value.stop_reason.as_deref().unwrap().contains(owner));
    });
}

#[test]
fn admission_refused_lifecycle_retry_dispatches_through_its_cook() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-admission-refused-retry";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook_id}-attempt-1");
        options.retry_policy.max_attempts = 2;
        super::super::persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        let first_run_id = &options.identity.initial_run_id;
        agent_task_lifecycle::record_pre_execution_failure(
            first_run_id,
            &options.identity.initial_plan,
            "lab_admission",
            &Error::validation_invalid_argument(
                "runner_unavailable",
                "runner_unavailable: runner transport refuses admission before dispatch",
                None,
                None,
            )
            .with_retryable(true),
        )
        .unwrap();

        let before = crate::orchestration::run_from_current_environment(cook_id).unwrap();
        assert!(serde_json::to_string(&before.blocker)
            .unwrap()
            .contains("runner_unavailable"));
        let retry = agent_task_lifecycle::retry(first_run_id, None).unwrap();
        assert_ne!(retry.run_id, *first_run_id);
        assert_eq!(retry.cook_id(), Some(cook_id));
        assert_eq!(retry.retry_of(), Some(first_run_id.as_str()));
        let intent = current_intent(&test_lifecycle_store(), &retry.run_id);
        assert!(matches!(
            intent.mode,
            crate::agent_task_service::ExecutionStepMode::QueuedRun {
                retry_preparation: Some(_)
            }
        ));
        let starts = Arc::new(AtomicUsize::new(0));
        execute_reserved_retry_fixture(
            &retry.run_id,
            Arc::new(RecordingImmediateSuccessExecutor {
                starts: starts.clone(),
            }),
        );
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        let status = agent_task_lifecycle::reconcile_status(cook_id).unwrap();
        assert_eq!(status.run_id, retry.run_id);
        assert_eq!(
            status.state(),
            homeboy_lifecycle_contract::RunExecutionState::Succeeded
        );
        assert!(status.runner_phase().failure().is_null());
        assert_eq!(status.provider_executions_consumed(), 1);
        let projected = crate::orchestration::run_from_current_environment(cook_id).unwrap();
        assert_eq!(projected.run.as_str(), retry.run_id);
        assert!(!serde_json::to_string(&projected.blocker)
            .unwrap()
            .contains("runner_unavailable"));
        assert_eq!(
            super::super::load_recipe(cook_id).unwrap().attempts.len(),
            2
        );
        let original = agent_task_lifecycle::exact_record(first_run_id).unwrap();
        assert_eq!(
            original.state(),
            homeboy_lifecycle_contract::RunExecutionState::Failed
        );
        assert!(serde_json::to_string(original.runner_phase().failure())
            .unwrap()
            .contains("runner_unavailable"));
    });
}

#[test]
fn rooted_lifecycle_retry_refuses_to_bypass_cook_dispatch() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-rooted-retry-refusal", 2);
        let error = agent_task_lifecycle::retry_with_force_in_store(
            &test_lifecycle_store(),
            &options.identity.initial_run_id,
            None,
            false,
        )
        .unwrap_err();
        assert!(error
            .message
            .contains("homeboy agent-task recover cook-rooted-retry-refusal"));
        assert_eq!(
            super::super::load_recipe(&options.identity.cook_id)
                .unwrap()
                .attempts
                .len(),
            1
        );
    });
}

#[test]
fn operator_timeout_override_appends_a_budget_bounded_recipe_attempt() {
    struct ProviderTimeout;

    impl AgentTaskExecutorAdapter for ProviderTimeout {
        fn execute(
            &self,
            request: AgentTaskRequest,
            _context: crate::agent_task_scheduler::AgentTaskExecutionContext,
        ) -> crate::agent_task::AgentTaskOutcome {
            crate::agent_task::AgentTaskOutcome {
                task_id: request.task_id,
                status: crate::agent_task::AgentTaskOutcomeStatus::Timeout,
                failure_classification: Some(
                    crate::agent_task::AgentTaskFailureClassification::Timeout,
                ),
                summary: Some("provider exceeded timeout_ms=50".to_string()),
                diagnostics: vec![crate::agent_task::AgentTaskDiagnostic {
                    class: "agent_task.provider_timeout".to_string(),
                    message: "provider exceeded timeout_ms=50".to_string(),
                    data: serde_json::json!({ "timeout_ms": 50 }),
                }],
                ..Default::default()
            }
        }
    }

    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-timeout-override";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook_id}-attempt-1");
        options.retry_policy.max_attempts = 2;
        options.identity.initial_plan.options.timeout_ms = Some(50);
        options.identity.initial_plan.options.retry.max_attempts = 2;
        // Exclude Timeout to model a historical first attempt that stopped
        // before automatic timeout recovery was available.
        options
            .identity
            .initial_plan
            .options
            .retry
            .retryable_failure_classifications =
            vec![crate::agent_task::AgentTaskFailureClassification::Provider];
        options.identity.initial_plan.options.execution_budget =
            crate::agent_task_scheduler::AgentTaskExecutionBudget::new(2, 1, 0);
        options.identity.initial_plan.tasks[0].limits.timeout_ms = Some(50);
        super::super::persist_initial_recipe(&options).expect("persist Cook recipe");
        super::super::materialize_initial_cook_attempt(&options)
            .expect("materialize first attempt");
        let failed = crate::agent_task_service::execution::run_submitted(
            options.identity.initial_run_id.clone(),
            Arc::new(ProviderTimeout),
        )
        .expect("record provider timeout");
        assert_eq!(failed.exit_code, 1);

        let error = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                timeout_override_ms: Some(50),
                ..Default::default()
            },
        )
        .expect_err("override must increase the prior timeout");
        assert!(error.message.contains("must increase"), "{error:?}");

        agent_task_lifecycle::rewrite_record_for_test(&options.identity.initial_run_id, |record| {
            record.provider_executions_for_test()[0].state =
                agent_task_lifecycle::ProviderExecutionState::Running;
        })
        .expect("restore a live provider execution");
        let owner_error = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                timeout_override_ms: Some(100),
                ..Default::default()
            },
        )
        .expect_err("a live provider execution must block retry");
        assert!(
            owner_error.message.contains("still owns"),
            "{owner_error:?}"
        );
        agent_task_lifecycle::rewrite_record_for_test(&options.identity.initial_run_id, |record| {
            record.provider_executions_for_test()[0].state =
                agent_task_lifecycle::ProviderExecutionState::TimedOut;
        })
        .expect("terminalize the provider execution");

        let retry = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                timeout_override_ms: Some(100),
                ..Default::default()
            },
        )
        .expect("reserve timeout override");
        let recipe = super::super::load_recipe(cook_id).expect("updated Cook recipe");

        assert_eq!(recipe.attempts.len(), 2);
        assert_eq!(recipe.attempts[0].plan.options.timeout_ms, Some(50));
        assert_eq!(recipe.attempts[1].run_id, retry.record.run_id);
        let override_plan = &recipe.attempts[1].plan;
        assert_eq!(override_plan.options.timeout_ms, Some(100));
        assert!(override_plan
            .tasks
            .iter()
            .all(|task| task.limits.timeout_ms == Some(100)));
        assert_eq!(
            override_plan.options.execution_budget,
            crate::agent_task_scheduler::AgentTaskExecutionBudget::new(1, 0, 0)
        );
        assert_eq!(
            override_plan.metadata["cook_timeout_overrides"][0],
            serde_json::json!({
                "schema": "homeboy/agent-task-cook-timeout-override/v1",
                "source_run_id": options.identity.initial_run_id,
                "previous_timeout_ms": 50,
                "timeout_ms": 100,
                "authority": "operator --timeout-ms",
                "remaining_provider_executions": 1,
                "remaining_same_provider_retries_after_reservation": 0,
                "remaining_provider_rotations": 0,
            })
        );
    });
}

#[test]
fn terminal_success_with_operator_feedback_admits_budgeted_revision() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-published-feedback-revision";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook_id}-attempt-1");
        options.retry_policy.max_attempts = 2;
        super::super::persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(&options.identity.initial_run_id, |record| {
            record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Succeeded);
            record.lifecycle.execution.state = record.state().into();
        })
        .unwrap();
        let store =
            crate::agent_task_feedback::CookFeedbackStore::from_current_data_root().unwrap();
        store
            .submit(
                cook_id,
                "candidate",
                "reviewer",
                "pr",
                "Fix the regression",
                "review-1",
            )
            .unwrap();
        super::super::retry_admission(&options.identity.initial_run_id)
            .expect("a successful terminal candidate with feedback admits a revision");
        let retry = super::super::retry(
            &options.identity.initial_run_id,
            super::super::AgentTaskRetryOptions::default(),
        )
        .unwrap();
        let recipe = super::super::load_recipe(cook_id).unwrap();
        assert_eq!(recipe.attempts.len(), 2);
        assert_eq!(recipe.attempts[1].run_id, retry.record.run_id);
        assert_eq!(
            recipe.attempts[1].plan.tasks[0].inputs["cook_loop"]["operator_feedback"],
            true
        );
        let error = super::super::published_feedback_admission(cook_id);
        // No publication receipt: ordinary Cook feedback needs no GitHub probe.
        assert!(error.is_ok());
        assert!(store.list(cook_id).unwrap()[0].consumed_at.is_none());
    });
}

#[test]
fn provider_route_override_preserves_recipe_inputs_and_is_idempotent() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-provider-route-override";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook_id}-attempt-1");
        options.retry_policy.max_attempts = 2;
        options.identity.initial_plan.tasks[0].executor.selector = Some("old-selector".to_string());
        options.identity.initial_plan.tasks[0].executor.model = Some("old-model".to_string());
        options.identity.initial_plan.options.rotation = Some(
            crate::agent_task_scheduler::AgentTaskProviderRotationPolicy {
                entries: vec![
                    crate::agent_task_scheduler::AgentTaskProviderRotationEntry {
                        model: Some("configured-fallback".to_string()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        options.identity.initial_plan.tasks[0].instructions = "preserved prompt".to_string();
        options.identity.initial_plan.tasks[0].workspace.root =
            Some("preserved-worktree".to_string());
        options.gates.verify = vec!["preserved-gate".to_string()];
        options.finalization.title = "preserved notification".to_string();
        super::super::persist_initial_recipe(&options).expect("persist Cook recipe");
        let original = super::super::load_recipe(cook_id).expect("read original recipe");
        super::super::materialize_initial_cook_attempt(&options)
            .expect("materialize source attempt");
        agent_task_lifecycle::record_pre_execution_failure(
            &options.identity.initial_run_id,
            &options.identity.initial_plan,
            "provider_execution",
            &Error::internal_unexpected("provider route blocked").with_retryable(true),
        )
        .expect("terminalize retryable source attempt");

        let override_ = crate::agent_task_service::CookProviderRouteOverride {
            backend: Some("replacement-backend".to_string()),
            selector: Some("replacement-selector".to_string()),
            model: Some("replacement-model".to_string()),
            acknowledge_model_override: true,
        };
        let mut unconfirmed = override_.clone();
        unconfirmed.acknowledge_model_override = false;
        let error = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                new_run_id: Some("unconfirmed-model-retry"),
                provider_route_override: Some(unconfirmed),
                ..Default::default()
            },
        )
        .expect_err("model overrides require confirmation before reserving a retry");
        assert_eq!(error.details["field"], "acknowledge-model-override");
        assert!(agent_task_lifecycle::exact_record("unconfirmed-model-retry").is_err());
        let retry = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                provider_route_override: Some(override_.clone()),
                ..Default::default()
            },
        )
        .expect("reserve route override retry");
        let replay = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                provider_route_override: Some(override_),
                ..Default::default()
            },
        )
        .expect("replay the same route override");
        assert_eq!(replay.record.run_id, retry.record.run_id);

        let recipe = super::super::load_recipe(cook_id).expect("read updated recipe");
        assert_eq!(recipe.attempts.len(), 2);
        assert_eq!(recipe.gate_policy, original.gate_policy);
        assert_eq!(recipe.promotion_transport, original.promotion_transport);
        assert_eq!(recipe.finalization, original.finalization);
        let overridden = &recipe.attempts[1].plan;
        assert_eq!(overridden.tasks[0].instructions, "preserved prompt");
        assert_eq!(
            overridden.tasks[0].workspace.root.as_deref(),
            Some("preserved-worktree")
        );
        assert_eq!(overridden.tasks[0].executor.backend, "replacement-backend");
        assert_eq!(
            overridden.tasks[0].executor.selector.as_deref(),
            Some("replacement-selector")
        );
        assert_eq!(
            overridden.tasks[0].executor.model.as_deref(),
            Some("replacement-model")
        );
        assert_eq!(
            overridden.options.execution_budget.max_provider_rotations,
            0
        );
        assert!(
            overridden.options.rotation.is_none(),
            "an acknowledged model override must not keep a fallback rotation"
        );
    });
}

struct ExactRetryFixtureDispatcher(SharedAgentTaskExecutor);

impl std::fmt::Debug for ExactRetryFixtureDispatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExactRetryFixtureDispatcher")
            .finish_non_exhaustive()
    }
}
impl AgentTaskCookAttemptDispatcher for ExactRetryFixtureDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        AcceptedDetachedAttemptDispatcher.durable_recipe()
    }
    fn dispatch_attempt(
        &self,
        plan: AgentTaskPlan,
        run_id: &str,
        baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        crate::agent_task_service::execution::run_claimed_loaded_plan_with_derived_cook_baseline_in_store(
            &test_lifecycle_store(), plan, run_id, self.0.clone(), baseline, None,
        )?;
        Ok(())
    }
}

fn execute_reserved_retry_fixture(run_id: &str, executor: SharedAgentTaskExecutor) -> i32 {
    let intent = current_intent(&test_lifecycle_store(), run_id);
    crate::agent_task_service::execute_execution_step_reported(
        &intent.intent_id,
        executor.clone(),
        |_| {
            Ok(Some(Arc::new(ExactRetryFixtureDispatcher(
                executor.clone(),
            ))))
        },
        &QueuedRunTransport,
    )
    .unwrap()
    .1
}

#[test]
fn cook_recovery_operator_feedback_reaches_dispatch_and_survives_pre_execution_failure() {
    use crate::agent_task::AgentTaskOutcome;
    use crate::agent_task_feedback::{CookFeedbackStore, FeedbackState};
    use crate::agent_task_schedule::AgentTaskExecutionContext;
    struct FeedbackExecutor;
    impl AgentTaskExecutorAdapter for FeedbackExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            let items = request.inputs["homeboy"]["cook_feedback"]
                .as_array()
                .unwrap();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0]["text"], "operator guidance");
            assert!(request.instructions.contains("operator guidance"));
            let store =
                CookFeedbackStore::new(context.lifecycle_store.as_ref().unwrap().data_root());
            let feedback = store.list(items[0]["cook_id"].as_str().unwrap()).unwrap();
            assert!(feedback
                .iter()
                .all(|item| item.state == FeedbackState::Consumed
                    && item.consumed_by_attempt_id == context.run_id
                    && item.consumed_at.is_some()));
            ImmediateSuccessExecutor.execute(request, context)
        }
    }
    struct Recovery {
        options: CookRequest,
        dispatch: bool,
        consumed_attempt: std::cell::RefCell<String>,
    }
    impl Recovery {
        /// The admitted continuation step, as the daemon's execution-step
        /// adapter performs it.
        fn execute_admitted_continuation(&self, run_id: &str) -> Result<()> {
            crate::agent_task_service::prepare_admitted_recovery_continuation(run_id)?;
            *self.consumed_attempt.borrow_mut() = run_id.to_string();
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Queued);
                record.lifecycle.execution.state = record.state().into();
            })?;
            run_loaded_plan_with_derived_cook_baseline(
                self.options.identity.initial_plan.clone(),
                Some(run_id),
                Arc::new(FeedbackExecutor),
                None,
                None,
            )?;
            Ok(())
        }
    }
    impl crate::agent_task_service::CookRecoveryPerformer for Recovery {
        fn admit_step(
            &self,
            report: &crate::agent_task_service::CookRecoveryReport,
            _: &crate::agent_task_service::CookRecoveryOverrides,
        ) -> Result<Option<Value>> {
            assert_eq!(
                report.step,
                crate::agent_task_service::CookRecoveryStep::Continue { rearm: false }
            );
            Ok(Some(serde_json::json!({"status": "admitted"})))
        }
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn retry(&self, run_id: &str) -> Result<(Value, i32)> {
            let retry = crate::agent_task_service::retry(
                run_id,
                crate::agent_task_service::AgentTaskRetryOptions::default(),
            )?;
            *self.consumed_attempt.borrow_mut() = retry.record.run_id.clone();
            if self.dispatch {
                execute_reserved_retry_fixture(&retry.record.run_id, Arc::new(FeedbackExecutor));
            } else {
                agent_task_lifecycle::record_pre_execution_failure(
                    &retry.record.run_id,
                    &self.options.identity.initial_plan,
                    "gate_environment.preserve",
                    &Error::validation_invalid_argument("environment", "unavailable", None, None)
                        .with_retryable(true),
                )?;
            }
            Ok((serde_json::json!({"run_id": retry.record.run_id}), 0))
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
    }
    for (continue_attempt, dispatch) in [(true, true), (false, true), (false, false)] {
        homeboy_core::test_support::with_isolated_home(|home| {
            let cook_id = "cook-feedback-recovery";
            let options = if continue_attempt {
                let options =
                    batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
                super::super::persist_initial_recipe(&options).unwrap();
                super::super::materialize_initial_cook_attempt(&options).unwrap();
                // Continuation admits only an attempt with an immutable candidate.
                seed_candidate_commit_aggregate(
                    &options.identity.initial_run_id,
                    &options.identity.initial_plan,
                    &home.path().join("candidate-repo"),
                );
                agent_task_lifecycle::rewrite_record_for_test(
                    &options.identity.initial_run_id,
                    |record| {
                        record.set_state_for_test(
                            homeboy_lifecycle_contract::RunExecutionState::Failed,
                        );
                        record.lifecycle.execution.state = record.state().into();
                    },
                )
                .unwrap();
                options
            } else {
                retryable_pre_provider_cook(cook_id, 3)
            };
            let store = CookFeedbackStore::new(test_lifecycle_store().data_root());
            for key in ["first", "second"] {
                store
                    .submit(
                        cook_id,
                        "reviewed-candidate",
                        "operator",
                        "cli",
                        "operator guidance",
                        key,
                    )
                    .unwrap();
            }
            let performer = Recovery {
                options,
                dispatch,
                consumed_attempt: Default::default(),
            };
            let (report, _) =
                crate::agent_task_service::recover_cook(cook_id, Default::default(), &performer)
                    .unwrap();
            assert_eq!(
                report.step,
                if continue_attempt {
                    crate::agent_task_service::CookRecoveryStep::Continue { rearm: false }
                } else {
                    crate::agent_task_service::CookRecoveryStep::Retry {
                        replaces_checkpoint: false,
                    }
                }
            );
            if continue_attempt {
                // Continuation is admitted as a daemon execution step; the
                // daemon then performs it.
                assert_eq!(report.status, "admitted");
                performer
                    .execute_admitted_continuation(&report.run_id)
                    .unwrap();
            }
            let attempt_id = performer.consumed_attempt.borrow();
            let feedback = store.list(cook_id).unwrap();
            // The direct scheduler fixture stops at provider exit. The full
            // Cook retry settles without publishing and returns the findings.
            assert!(
                feedback.iter().all(|item| item.state
                    == if continue_attempt {
                        FeedbackState::Consumed
                    } else {
                        FeedbackState::Pending
                    }
                    && item.consumed_by_attempt_id.as_deref()
                        == dispatch.then_some(attempt_id.as_str())),
                "continue={continue_attempt}, dispatch={dispatch}: {feedback:?}"
            );
        });
    }
}

/// #20316: an admitted `continue` that runs neither a provider attempt nor the
/// gates is refused with a typed reason and a next command that is not the
/// same `recover`; status stops naming `recover`, and operator feedback then
/// lets the next `recover` run a provider attempt that consumes it.
#[test]
fn no_progress_continue_is_refused_and_feedback_runs_a_consuming_attempt() {
    use crate::agent_task::AgentTaskOutcome;
    use crate::agent_task_feedback::{CookFeedbackStore, FeedbackState};
    use crate::agent_task_schedule::AgentTaskExecutionContext;
    use crate::agent_task_service::{CookRecoveryPerformer, CookRecoveryReport, CookRecoveryStep};
    struct FeedbackExecutor(Arc<AtomicUsize>);
    impl AgentTaskExecutorAdapter for FeedbackExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            assert!(request.instructions.contains("fix the failing gate"));
            ImmediateSuccessExecutor.execute(request, context)
        }
    }
    #[derive(Default)]
    struct Recovery(AtomicUsize);
    impl CookRecoveryPerformer for Recovery {
        fn admit_step(
            &self,
            report: &CookRecoveryReport,
            _: &crate::agent_task_service::CookRecoveryOverrides,
        ) -> Result<Option<Value>> {
            assert_eq!(report.step, CookRecoveryStep::Continue { rearm: false });
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Some(serde_json::json!({"status": "admitted"})))
        }
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn retry(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
    }
    homeboy_core::test_support::with_isolated_home(|home| {
        let cook_id = "cook-continue-no-progress";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        let run_id = options.identity.initial_run_id.clone();
        seed_candidate_commit_aggregate(
            &run_id,
            &options.identity.initial_plan,
            &home.path().join("candidate-repo"),
        );
        agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
            record.set_state_for_test(RunExecutionState::Failed);
            record.lifecycle.execution.state = record.state().into();
        })
        .unwrap();
        let performer = Recovery::default();
        let recover = || {
            crate::agent_task_service::recover_cook(cook_id, Default::default(), &performer)
                .unwrap()
        };

        let (report, exit) = recover();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(report.status, "admitted");
        // The admitted step's continuation returns success without running a
        // provider or the gates: the no-op of #20316.
        let (value, exit) =
            crate::agent_task_service::perform_admitted_continuation(&report.run_id, false, || {
                Ok((serde_json::json!({"status": "continued"}), 0))
            })
            .unwrap();
        assert_eq!(exit, 1, "a no-progress continue never succeeds: {value:#}");
        let failure = &value["failure"];
        assert_eq!(
            failure["code"],
            crate::agent_task_service::CONTINUE_NO_PROGRESS_CODE
        );
        assert!(
            matches!(
                failure["reason"].as_str(),
                Some("attempt_budget_exhausted" | "no_new_input")
            ),
            "{failure:#}"
        );
        let next = failure["next_command"].as_str().unwrap().to_string();
        assert!(!next.contains("agent-task recover"), "{next}");

        // Status names that command, not the `recover` that just no-oped.
        let plan = crate::agent_task_service::plan_cook_recovery(cook_id).unwrap();
        assert!(
            matches!(&plan.step, CookRecoveryStep::Blocked { next_command: Some(command), .. } if *command == next),
            "{plan:#?}"
        );
        assert_eq!(plan.step.next_action("homeboy", cook_id).command, next);
        let (blocked, exit) = recover();
        assert_eq!(exit, 1, "{blocked:#?}");
        let failure = blocked.failure.as_ref().unwrap();
        assert_eq!(
            failure["code"],
            crate::agent_task_service::CONTINUE_NO_PROGRESS_CODE
        );
        assert_eq!(failure["next_command"], next.as_str());
        assert_eq!(performer.0.load(Ordering::SeqCst), 1, "not admitted again");

        // Operator feedback is new input: the next recover admits a
        // continuation that runs a provider attempt consuming it.
        crate::agent_task_service::submit_cook_feedback(
            crate::agent_task_service::CookFeedbackSubmission {
                cook_id: cook_id.to_string(),
                candidate: Some("reviewed-candidate".into()),
                author: "operator".into(),
                source: "cli".into(),
                text: "fix the failing gate".into(),
                idempotency_key: None,
            },
        )
        .unwrap();
        let (report, exit) = recover();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(report.status, "admitted");
        let executions = Arc::new(AtomicUsize::new(0));
        let (value, exit) =
            crate::agent_task_service::perform_admitted_continuation(&report.run_id, false, || {
                agent_task_lifecycle::rewrite_record_for_test(&report.run_id, |record| {
                    record.set_state_for_test(RunExecutionState::Queued);
                    record.lifecycle.execution.state = record.state().into();
                })?;
                run_loaded_plan_with_derived_cook_baseline(
                    options.identity.initial_plan.clone(),
                    Some(&report.run_id),
                    Arc::new(FeedbackExecutor(executions.clone())),
                    None,
                    None,
                )?;
                Ok((serde_json::json!({"status": "continued"}), 0))
            })
            .unwrap();
        assert_eq!(exit, 0, "{value:#}");
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        let feedback = CookFeedbackStore::new(test_lifecycle_store().data_root())
            .list(cook_id)
            .unwrap();
        assert!(
            feedback
                .iter()
                .all(|item| item.state == FeedbackState::Consumed),
            "{feedback:#?}"
        );
    });
}

#[test]
fn recover_finalizes_the_candidate_of_a_child_whose_handoff_parent_was_cancelled() {
    use crate::agent_task_service::{CookRecoveryPerformer, CookRecoveryReport, CookRecoveryStep};
    struct Recovery;
    impl CookRecoveryPerformer for Recovery {
        fn admit_step(
            &self,
            report: &CookRecoveryReport,
            _: &crate::agent_task_service::CookRecoveryOverrides,
        ) -> Result<Option<Value>> {
            // Every finalization boundary of the Cook spine rechecks this fence.
            test_lifecycle_store().require_detached_cook_handoff_fence_open(&report.cook_id)?;
            crate::agent_task_service::prepare_admitted_recovery_continuation(&report.run_id)?;
            Ok(Some(serde_json::json!({"status": "admitted"})))
        }
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            Ok((serde_json::json!({"status": "preflight"}), 0))
        }
        fn retry(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!("the child's candidate is finalized, not replaced")
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
    }
    homeboy_core::test_support::with_isolated_home(|home| {
        let store = test_lifecycle_store();
        let cook_id = "cook-cancelled-handoff-candidate";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        let attempt = options.identity.initial_run_id.clone();
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook_id)
            .unwrap();
        persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        seed_candidate_commit_aggregate(
            &attempt,
            &options.identity.initial_plan,
            &home.path().join("candidate-repo"),
        );
        agent_task_lifecycle::rewrite_record_for_test(&attempt, |record| {
            record.set_state_for_test(RunExecutionState::Failed);
        })
        .unwrap();
        // The reconciler cancelled the parent while its child was still
        // materializing, so the handoff never redirected to the attempt.
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            let handoff = record.detached_handoff_for_test();
            handoff.admission = agent_task_lifecycle::DetachedAdmission::Unmaterialized;
            handoff.attempt_run_id = None;
            handoff.materializing_attempt_run_id = Some(attempt.clone());
            record.set_state_for_test(RunExecutionState::Cancelled);
        })
        .unwrap();
        // The child already ran, so the parent's cancellation does not fence
        // it (#19621); recovery still persists the redirect below.
        store
            .require_detached_cook_handoff_fence_open(cook_id)
            .unwrap();

        let (report, exit) = crate::agent_task_service::recover_cook(
            cook_id,
            crate::agent_task_service::CookRecoveryRequest {
                preflight: true,
                ..Default::default()
            },
            &Recovery,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:?}");
        assert!(!report.step.is_none(), "{report:?}");

        let (report, exit) =
            crate::agent_task_service::recover_cook(cook_id, Default::default(), &Recovery)
                .unwrap();
        assert_eq!(exit, 0, "{report:?}");
        assert!(
            matches!(report.step, CookRecoveryStep::Continue { .. }),
            "{report:?}"
        );
        assert_eq!(report.run_id, attempt);
        assert_eq!(report.status, "admitted", "{report:?}");
        let parent = store.read_record(cook_id).unwrap();
        assert_eq!(
            parent.detached_admission(),
            Some(&agent_task_lifecycle::DetachedAdmission::Materialized)
        );
        assert_eq!(
            parent
                .detached_handoff()
                .and_then(|handoff| handoff.attempt_run_id.as_deref()),
            Some(attempt.as_str())
        );
    });
}

#[test]
fn recover_removed_runner_settles_and_dispatches_in_one_call() {
    use crate::agent_task_service::{CookRecoveryPerformer, CookRecoveryStep};
    struct Recovery;
    impl CookRecoveryPerformer for Recovery {
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn retry(&self, run: &str) -> Result<(Value, i32)> {
            let record = agent_task_lifecycle::exact_record(run)?;
            assert!(record.state().is_terminal());
            assert!(serde_json::to_string(&record)
                .unwrap()
                .contains("runner.job_lost"));
            let retry = crate::agent_task_service::retry(
                run,
                crate::agent_task_service::AgentTaskRetryOptions::default(),
            )?;
            execute_reserved_retry_fixture(
                &retry.record.run_id,
                Arc::new(ImmediateSuccessExecutor),
            );
            Ok((serde_json::json!({"run_id": retry.record.run_id}), 0))
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!("scoped reconciliation must continue to retry")
        }
        fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
    }
    homeboy_core::test_support::with_isolated_home(|_| {
        let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
            super::super::tests::RunnerAuthorityFixture::removed(),
        ));
        let cook = "cook-removed-runner";
        let mut options = batch_cook_options(cook, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.retry_policy.max_attempts = 2;
        persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        let run = &options.identity.initial_run_id;
        agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
            run_id: run,
            runner_id: "removed-lab",
            runner_job_id: "accepted-job",
            remote_workspace: "/runner/workspace",
            remote_command: &["homeboy".into()],
        })
        .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(run, |record| {
            record.set_detached_handoff_for_test(None);
            record.submitted_at = "2000-01-01T00:00:00+00:00".into();
            record.updated_at = Some("2000-01-01T00:00:00+00:00".into());
        })
        .unwrap();
        let before = agent_task_lifecycle::exact_record(run).unwrap();
        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(
            plan.step,
            CookRecoveryStep::Reconcile,
            "{:?}",
            super::super::discovery::discover_reconcile_run(before.clone())
        );
        let context =
            crate::agent_task_service::cook_failure_context(cook, Some(run), &plan.status).unwrap();
        assert!(context
            .next_actions
            .iter()
            .any(|action| action.command.contains("recover")));
        let (_, exit) = crate::agent_task_service::recover_cook(
            cook,
            crate::agent_task_service::CookRecoveryRequest {
                preflight: true,
                ..Default::default()
            },
            &Recovery,
        )
        .unwrap();
        assert_eq!(exit, 0);
        assert_eq!(
            agent_task_lifecycle::exact_record(run).unwrap().revision,
            before.revision
        );
        let (report, exit) =
            crate::agent_task_service::recover_cook(cook, Default::default(), &Recovery).unwrap();
        assert_eq!(exit, 0, "{report:?}");
        assert_eq!(
            report.step,
            CookRecoveryStep::Retry {
                replaces_checkpoint: false
            }
        );
        assert_ne!(report.run_id, *run);
        assert_eq!(
            agent_task_lifecycle::exact_record(&report.run_id)
                .unwrap()
                .state(),
            RunExecutionState::Succeeded
        );
    });
}

/// A Cook whose staging controller job was active when its daemon stopped is
/// orphaned: nothing advances it, whatever heartbeat it last wrote. `status`
/// and `diagnose` name the stopped daemon, and `recover` settles the orphan
/// and retries instead of calling the Cook in flight.
#[test]
fn recover_redispatches_a_cook_whose_controller_daemon_stopped() {
    use crate::agent_task_service::{CookRecoveryPerformer, CookRecoveryStep};
    use std::io::{Read, Write};
    struct Recovery;
    impl CookRecoveryPerformer for Recovery {
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn retry(&self, run: &str) -> Result<(Value, i32)> {
            let record = agent_task_lifecycle::exact_record(run)?;
            assert_eq!(record.state(), RunExecutionState::Cancelled);
            assert_ne!(
                record.cancellation().unwrap().provenance.as_ref().unwrap()["cause"],
                "operator_requested"
            );
            Ok((
                serde_json::json!({"run_id": format!("{run}-retry"), "status": "queued"}),
                0,
            ))
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!("an orphaned attempt holds no promotion claim")
        }
        fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
    }
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let cook = "cook-orphaned-controller";
        let mut options = batch_cook_options(cook, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.retry_policy.max_attempts = 2;
        persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        let run = options.identity.initial_run_id.clone();

        // The staging job the stopped daemon generation admitted and owned.
        let job = homeboy_core::test_support::ControllerJobHarness::durable_queued(
            Arc::new(homeboy_core::daemon::step_job::StepJobDriver),
            serde_json::to_value(homeboy_core::daemon::step_job::StepJobRequest::new(
                "orphaned-staging",
                "/bin/true",
                Vec::new(),
                "/tmp",
                Default::default(),
                homeboy_core::daemon::step_job::STEP_RECEIPT_CONSUMER,
            ))
            .unwrap(),
            &store.observation_db_path(),
            "stopped-lease",
        )
        .unwrap()
        .job()
        .unwrap();
        let state_path = homeboy_core::paths::daemon_state_file().unwrap();
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(
            homeboy_core::paths::daemon_termination_file().unwrap(),
            serde_json::to_vec(&homeboy_core::daemon::DaemonTerminationEvidence {
                classification: homeboy_core::daemon::DaemonTerminationClassification::CleanStop,
                observed_at: "2026-12-16T17:32:03Z".into(),
                lease_id: Some("stopped-lease".into()),
                pid: Some(32346),
                binary_identity: None,
                active_jobs: 1,
                resource_evidence: String::new(),
                os_evidence: String::new(),
                stop_requested: true,
            })
            .unwrap(),
        )
        .unwrap();

        // A later generation's lease routes the cancel of the job it never
        // ran, as a real successor daemon does.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let job_id = job.id;
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..count]);
                let body = if request
                    .starts_with(&format!("POST /controller/jobs/{job_id}/cancel "))
                {
                    serde_json::json!({"success": true, "data": {"body": {"success": true, "job": {
                        "id": job_id, "operation": "agent_task", "status": "cancelled",
                        "created_at_ms": 1, "updated_at_ms": 2, "event_count": 1
                    }}}})
                } else {
                    serde_json::json!({"success": false})
                }
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        std::fs::write(
            &state_path,
            serde_json::to_vec(&homeboy_core::daemon::DaemonState {
                schema: homeboy_core::daemon::DAEMON_LEASE_SCHEMA.to_string(),
                lease_id: "serving-lease".to_string(),
                startup_token: String::new(),
                address: address.to_string(),
                pid: std::process::id(),
                state_path: state_path.display().to_string(),
                started_at: "now".to_string(),
                last_seen_at: "now".to_string(),
                build_identity: homeboy_core::build_identity::current(),
                lab_contract_version: homeboy_lab_contract::LAB_CONTRACT_VERSION,
                service_manager: None,
                executable: homeboy_core::daemon::ExecutableIdentity::of(
                    &std::env::current_exe().unwrap(),
                )
                .unwrap(),
                runtime_paths: homeboy_core::daemon::DaemonRuntimeSnapshot {
                    pressure: None,
                    pressure_thresholds: Default::default(),
                    loaded_at: "now".to_string(),
                    paths: Vec::new(),
                },
            })
            .unwrap(),
        )
        .unwrap();

        // The attempt still carries a fresh source-materialization heartbeat
        // the dead controller wrote just before its daemon stopped.
        agent_task_lifecycle::rewrite_record_for_test(&run, |record| {
            record.set_detached_handoff_for_test(None);
            record.runner_phase_for_test().phase = Some("source_materialization".into());
            record.controller_record_for_test().staging_job =
                Some(crate::agent_task_lifecycle::LabStagingJob {
                    job_id: job_id.to_string().to_string(),
                    runner_id: "homeboy-lab".to_string(),
                });
            record.updated_at = Some(chrono::Utc::now().to_rfc3339());
        })
        .unwrap();
        assert_eq!(
            agent_task_lifecycle::exact_record(&run).unwrap().state(),
            RunExecutionState::Queued
        );

        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(plan.step, CookRecoveryStep::Reconcile, "{plan:?}");
        let context =
            crate::agent_task_service::cook_failure_context(cook, Some(&run), &plan.status)
                .unwrap();
        assert_eq!(context.reason_code, "orphaned_controller_job");
        let message = context.diagnostic.as_ref().unwrap()["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            message.starts_with(
                "daemon stopped-lease (pid 32346) stopped at 2026-12-16T17:32:03Z with the job active"
            ),
            "{message}"
        );
        assert!(message.ends_with("is still queued and no daemon is serving"));

        let (report, exit) =
            crate::agent_task_service::recover_cook(cook, Default::default(), &Recovery).unwrap();
        assert_eq!(exit, 0, "{report:?}");
        assert_eq!(
            report.step,
            CookRecoveryStep::Retry {
                replaces_checkpoint: false
            },
            "{report:?}"
        );
        assert_eq!(report.run_id, format!("{run}-retry"));
    });
}

fn retryable_pre_provider_cook(cook_id: &str, max_attempts: u32) -> CookRequest {
    let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    options.identity.initial_run_id = format!("{cook_id}-attempt-1");
    options.retry_policy.max_attempts = max_attempts;
    super::super::persist_initial_recipe(&options).expect("persist Cook recipe");
    super::super::materialize_initial_cook_attempt(&options).expect("materialize first attempt");
    agent_task_lifecycle::record_pre_execution_failure(
        &options.identity.initial_run_id,
        &options.identity.initial_plan,
        "gate_environment.preserve",
        &Error::validation_invalid_argument(
            "CARGO_HOME",
            "required environment capability is unavailable",
            None,
            None,
        )
        .with_retryable(true),
    )
    .expect("record retryable environment failure");
    options
}

fn run_feedback_recovery_fixture_child(test_name: &str) -> bool {
    use std::time::{Duration, Instant};

    const CHILD: &str = "HOMEBOY_TEST_RECOVER_RETRY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Bound the child so a deadlock cannot hold up other tests.
        let bin = tempfile::tempdir().unwrap();
        homeboy_test_support::write_executable(
            &bin.path().join("gh"),
            r#"#!/bin/sh
case "$1 $2" in
  '--version '|'auth status') exit 0 ;;
  'repo view') echo '{"nameWithOwner":"example/fixture"}' ;;
  'pr view')
    case "$*" in
      *'--json state') echo '{"state":"OPEN"}' ;;
      *)
        head=$(git --git-dir="$HOMEBOY_FEEDBACK_TEST_REMOTE" rev-parse refs/heads/candidate)
        printf '{"number":1,"title":"Existing PR","body":"","state":"OPEN","url":"https://github.com/example/fixture/pull/1","baseRefName":"main","headRefName":"candidate","headRefOid":"%s","headRepository":{"name":"fixture"},"headRepositoryOwner":{"login":"example"}}\n' "$head" ;;
    esac ;;
  'pr list') echo '[{"number":1,"title":"Existing PR","state":"OPEN","url":"https://github.com/example/fixture/pull/1","baseRefName":"main","headRefName":"candidate"}]' ;;
  'api -X')
    [ "$3 $4" = 'PATCH repos/example/fixture/pulls/1' ] || exit 1
    if [ -n "$HOMEBOY_FEEDBACK_TEST_BODY" ]; then
      for arg in "$@"; do
        case "$arg" in body=@*) cp "${arg#body=@}" "$HOMEBOY_FEEDBACK_TEST_BODY" ;; esac
      done
    fi
    echo '{"html_url":"https://github.com/example/fixture/pull/1"}' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 1 ;;
esac
"#,
            0o755,
        )
        .unwrap();
        let paths = std::env::join_paths(std::iter::once(bin.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .env("PATH", paths)
            .arg("--exact")
            .arg(format!("agent_task_service::cook::tests::{test_name}"))
            .arg("--nocapture")
            .env(CHILD, "1")
            // The recover action runs on the CLI's production 32 MiB stack.
            .env("RUST_MIN_STACK", (32 * 1024 * 1024).to_string())
            .spawn()
            .expect("start recovery test child");
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("poll recovery test child") {
                assert!(status.success(), "recovery test child failed: {status}");
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        child.wait().expect("reap recovery test child");
        panic!("Cook recovery fixture did not finish within 90 seconds");
    }
    false
}

#[test]
fn cook_feedback_and_pre_execution_failure_recovery_queue_a_retry() {
    if run_feedback_recovery_fixture_child(
        "cook_feedback_and_pre_execution_failure_recovery_queue_a_retry",
    ) {
        return;
    }
    use homeboy_control_plane_contract::*;
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-18809";
        let options = retryable_pre_provider_cook(cook_id, 2);
        let source = &options.identity.initial_run_id;
        let plan = crate::agent_task_service::plan_cook_recovery(cook_id).unwrap();
        assert_eq!(plan.status, "pre_execution_failure");
        assert_eq!(
            plan.step,
            crate::agent_task_service::CookRecoveryStep::Retry {
                replaces_checkpoint: false
            }
        );
        let request = ControlPlaneActionRequest {
            schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.into(),
            effect_id: action_effect_id("test", cook_id, "recover", "recover-18809"),
            idempotency_key: "recover-18809".into(),
            action: ControlPlaneAction::Recover,
            actor: "test".into(),
            confirmed: true,
            expected_updated_at: None,
            parameters: ControlPlaneActionPayload::recover(),
        };
        let ack = crate::orchestration::execute_action_from_current_environment(cook_id, &request)
            .expect("recover is acknowledged");
        assert_eq!(ack.outcome, ControlPlaneActionOutcome::Succeeded, "{ack:?}");
        let report = &ack.result.data["report"];
        let successor = report["run_id"].as_str().expect("retry successor ID");
        assert_ne!(successor, source);
        assert_eq!(report["result"]["record"]["run_id"], successor);
        assert_eq!(report["status"], "queued");
        let record = test_lifecycle_store().read_record(successor).unwrap();
        assert_eq!(record.retry_of(), Some(source.as_str()));
    });
    recover_published_cook_from_feedback(false, None);
    // #20663: ship feedback must dispatch from the PR head after reaping.
    recover_published_cook_from_feedback(true, None);
    recover_failed_published_feedback_successor();
}

#[test]
fn multi_line_feedback_with_new_gates_still_publishes() {
    if run_feedback_recovery_fixture_child("multi_line_feedback_with_new_gates_still_publishes") {
        return;
    }
    let feedback = format!(
        "Address findings.\n\n1. Keep the original work.\n2. Update `<!-- marker -->`.\n\nAuthorization: Bearer fixture-secret-123\n\n{}\n\nUnpublished tail.",
        "é".repeat(240),
    );
    recover_published_cook_from_feedback(false, Some(&feedback));
}

fn recover_failed_published_feedback_successor() {
    use homeboy_control_plane_contract::*;

    homeboy_core::test_support::with_isolated_home(|home| {
        let cook_id = "cook-failed-published-feedback";
        let issue = "https://github.com/example/fixture/issues/42";
        let pr = "https://github.com/example/fixture/pull/1";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_plan.tasks[0].workspace.task_url = Some(issue.into());
        options.retry_policy.max_attempts = 2;
        persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        let source = &options.identity.initial_run_id;
        agent_task_lifecycle::rewrite_record_for_test(source, |record| {
            record.set_state_for_test(RunExecutionState::Succeeded);
            record.lifecycle.execution.state = record.state().into();
        })
        .unwrap();
        let store = test_lifecycle_store();
        let feedback = crate::agent_task_feedback::CookFeedbackStore::new(store.data_root());
        feedback
            .submit(
                cook_id,
                "candidate",
                "reviewer",
                "pr",
                "First review",
                "review-1",
            )
            .unwrap();
        // Model a successor queued by an older build that didn't bind the PR.
        let failed = super::super::retry(source, Default::default())
            .unwrap()
            .record
            .run_id;
        let worktree = home.path().join("published-worktree");
        std::fs::create_dir(&worktree).unwrap();
        store
            .record_promotion(
                source,
                serde_json::to_value(promotion_with_existing_path(source, &worktree)).unwrap(),
            )
            .unwrap();
        agent_task_lifecycle::record_cook_finalization_in_store(
            &store,
            source,
            serde_json::json!({"status": "draft_published", "pr_url": pr}),
        )
        .unwrap();
        let stale_plan = store.read_controller_plan(&failed).unwrap();
        assert_eq!(
            stale_plan.tasks[0].workspace.task_url.as_deref(),
            Some(issue)
        );
        agent_task_lifecycle::record_pre_execution_failure_in_store(
            &store,
            &failed,
            &stale_plan,
            "workspace_base_ancestry_preflight",
            &homeboy_core::worktree::convergence::pr_route("candidate", pr),
        )
        .unwrap();
        assert_eq!(
            store
                .read_record(&failed)
                .unwrap()
                .provider_executions_consumed(),
            0
        );
        super::super::published_feedback_admission(cook_id).unwrap();
        feedback
            .submit(
                cook_id,
                "candidate",
                "reviewer",
                "pr",
                "Second review",
                "review-2",
            )
            .unwrap();
        let request = ControlPlaneActionRequest {
            schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.into(),
            effect_id: action_effect_id("test", cook_id, "recover", "review-2"),
            idempotency_key: "review-2".into(),
            action: ControlPlaneAction::Recover,
            actor: "test".into(),
            confirmed: true,
            expected_updated_at: None,
            parameters: ControlPlaneActionPayload::recover(),
        };
        let ack = crate::orchestration::execute_action_from_current_environment(cook_id, &request)
            .unwrap();
        assert_eq!(ack.outcome, ControlPlaneActionOutcome::Succeeded, "{ack:?}");
        let report = &ack.result.data["report"];
        assert_eq!(report["status"], "queued");
        let replacement = report["run_id"].as_str().unwrap();
        assert_ne!(replacement, failed);
        let record = store.read_record(replacement).unwrap();
        assert_eq!(record.retry_of(), Some(failed.as_str()));
        assert_eq!(record.cook_attempt(), Some(2));
        let plan = store.read_controller_plan(replacement).unwrap();
        let task = &plan.tasks[0];
        assert_eq!(task.workspace.task_url.as_deref(), Some(pr));
        assert_eq!(task.workspace.mode, AgentTaskWorkspaceMode::Existing);
        assert_eq!(task.workspace.root.as_deref(), worktree.to_str());
        assert_eq!(task.inputs["cook_loop"]["operator_feedback"], true);
        assert_eq!(task.inputs["cook_loop"]["source_run_id"], failed);
    });
}

fn recover_published_cook_from_feedback(reaped: bool, amended_feedback: Option<&str>) {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-published-recover";
        let pr = "https://github.com/example/fixture/pull/1";
        let issue = "https://github.com/example/fixture/issues/42";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        let source = format!("{cook_id}-attempt-1");
        options.identity.initial_run_id = source.clone();
        let (remote, primary, root, destination) = behind_explicit_cwd_destination();
        let _forge = homeboy_core::test_support::EnvVarGuard::set(
            "HOMEBOY_FEEDBACK_TEST_REMOTE",
            remote.path().to_str().unwrap(),
        );
        let git = |path: &Path, args: &[&str]| homeboy_test_support::git::output(path, args);
        std::fs::write(destination.join("published"), "original work\n").unwrap();
        std::fs::write(
            destination.join("homeboy.json"),
            r#"{"id":"fixture","remote_url":"https://github.com/example/fixture.git"}"#,
        )
        .unwrap();
        git(&destination, &["add", "published", "homeboy.json"]);
        git(&destination, &["commit", "-m", "published work"]);
        git(
            &destination,
            &["push", "origin", "HEAD:candidate", "HEAD:refs/pull/1/head"],
        );
        let head = git(&destination, &["rev-parse", "HEAD"]);
        let origin = "https://github.com/example/fixture.git";
        git(primary.path(), &["remote", "set-url", "origin", origin]);
        git(
            primary.path(),
            &[
                "config",
                &format!("url.{}.insteadOf", remote.path().display()),
                origin,
            ],
        );
        let _capacity =
            homeboy_core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                root.path(),
            );
        let _load = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::host_load::TEST_LOAD_AVERAGES_ENV,
            "0,0,0",
        );
        options.provider_transport.attempt_dispatcher = None;
        options.finalization.no_finalize = false;
        options.finalization.head = Some("candidate".into());
        options.workspace.to_worktree = destination.display().to_string();
        options.workspace.source_worktree_path = Some(destination.clone());
        options.workspace.source_refs = vec![issue.into()];
        // This check is meant to turn green only after the feedback is addressed.
        options.gates.verify = vec!["test -f addressed".into()];
        options.gates.repro = options.gates.verify.clone();
        let task = &mut options.identity.initial_plan.tasks[0];
        task.workspace.root = Some(destination.display().to_string());
        task.workspace.task_url = Some(issue.into());
        task.executor.model = Some("fixture-model".into());
        // The published attempt was itself a gate retry. Its baseline belongs
        // to the earlier repair, not to the feedback filed on the PR head.
        task.metadata["cook_loop"] = serde_json::json!({"kind": "deterministic-gate-feedback"});
        task.instructions.push_str(
            "\n\n## Homeboy cook loop: deterministic gate failure output\n\nEarlier failure",
        );
        task.inputs["cook_loop"]["candidate_commit"] = serde_json::json!({
            "base_sha": git(&destination, &["rev-parse", "HEAD^"]),
            "candidate_sha": head,
            "tree_sha": git(&destination, &["rev-parse", "HEAD^{tree}"]),
        });
        options.retry_policy.max_attempts = 2;
        options.identity.initial_plan.metadata["cook_repository_identity"]["repository_path"] =
            serde_json::json!(primary.path());
        let original = persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(&source, |record| {
            record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Succeeded);
            record.lifecycle.execution.state = record.state().into();
        })
        .unwrap();
        agent_task_lifecycle::record_cook_finalization_in_store(
            &test_lifecycle_store(),
            &source,
            serde_json::json!({"status": "draft_published", "pr_url": pr}),
        )
        .unwrap();
        if reaped {
            git(
                primary.path(),
                &["worktree", "remove", destination.to_str().unwrap()],
            );
            git(primary.path(), &["branch", "-D", "candidate"]);
            git(
                primary.path(),
                &["update-ref", "-d", "refs/remotes/origin/candidate"],
            );
            assert!(!destination.exists());
        }
        let body = root.path().join("published-review.md");
        let _capture_body = amended_feedback.map(|_| {
            homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_FEEDBACK_TEST_BODY",
                body.to_str().unwrap(),
            )
        });
        let submission = super::super::CookFeedbackSubmission {
            cook_id: cook_id.into(),
            candidate: Some(head.clone()),
            author: "reviewer".into(),
            source: if reaped { "ship" } else { "ci" }.into(),
            text: amended_feedback.unwrap_or("Address findings").into(),
            idempotency_key: None,
        };
        let replacement = "set -eu\ntest -s addressed";
        let receipt = if amended_feedback.is_some() {
            super::super::submit_cook_gate_feedback(
                cook_id,
                Some(submission.clone()),
                VerifyGateOptions {
                    verify: vec![replacement.into()],
                    ..Default::default()
                },
            )
        } else {
            super::super::submit_cook_feedback(submission.clone())
        }
        .unwrap();
        assert_eq!(receipt["state"], "queued");
        if reaped {
            let offline = root.path().join("offline-primary");
            std::fs::rename(primary.path(), &offline).unwrap();
            let blocked = super::super::plan_cook_recovery(cook_id).unwrap();
            assert!(
                matches!(blocked.step, super::super::CookRecoveryStep::None { reason }
                if reason.contains("published_workspace_missing"))
            );
            let error = super::super::retry(&source, Default::default()).unwrap_err();
            assert_eq!(error.details["failure"], "published_workspace_missing");
            assert_eq!(
                super::super::load_recipe(cook_id).unwrap().attempts.len(),
                1
            );
            std::fs::rename(&offline, primary.path()).unwrap();
        }
        let report = published_review_feedback::dispatch_feedback(&receipt);
        assert_eq!(report["cook_id"], cook_id);
        assert_eq!(report["step"]["kind"], "retry");
        let successor = report["run_id"].as_str().expect("retry successor ID");
        assert_ne!(successor, source);
        let recipe = super::super::load_recipe(cook_id).unwrap();
        assert_eq!(recipe.attempts[1].run_id, successor);
        assert_eq!(recipe.source_refs, [issue]);
        assert_eq!(recipe.finalization, original.finalization);
        if let Some(feedback) = amended_feedback {
            assert_eq!(
                recipe.gate_policy["verify"],
                serde_json::json!([replacement])
            );
            assert_eq!(recipe.gate_policy["amendments"][0]["reason"], feedback);
        } else {
            assert_eq!(recipe.gate_policy, original.gate_policy);
        }
        assert_eq!(
            recipe.attempts[0].plan.tasks[0]
                .workspace
                .task_url
                .as_deref(),
            Some(issue)
        );
        let replay = super::super::cook_attempt_request(
            &recipe,
            successor,
            &super::super::CookAttemptTransport::Recorded(
                options.provider_transport.attempt_dispatcher,
            ),
        )
        .unwrap();
        let task = &replay.identity.initial_plan.tasks[0];
        assert_eq!(task.inputs["cook_loop"]["operator_feedback"], true);
        assert_eq!(task.metadata["cook_loop"]["kind"], "operator-feedback");
        assert_eq!(task.instructions, "complete the task");
        assert_eq!(task.workspace.task_url.as_deref(), Some(pr));
        let intent = current_intent(&test_lifecycle_store(), successor);
        let (_, code) = crate::agent_task_service::execute_execution_step_reported(
            &intent.intent_id,
            Arc::new(PublishedFeedbackExecutor {
                head: head.clone(),
                feedback: submission.text.clone(),
            }),
            |_| Ok(None),
            &QueuedRunTransport,
        )
        .unwrap();
        let record = test_lifecycle_store().read_record(successor).unwrap();
        assert_eq!(
            code,
            0,
            "controller failure: {:#?}",
            record.controller_failure()
        );
        let delivery = delivery_of(successor);
        assert_eq!(delivery.gates.len(), 1);
        assert_eq!(
            delivery.gates[0].state,
            crate::agent_task_gate::AgentTaskGateStatus::Succeeded
        );
        let publication = delivery
            .publication
            .as_ref()
            .expect("successor publication");
        assert_eq!(publication.pr_url.as_deref(), Some(pr));
        let pushed = git(remote.path(), &["rev-parse", "refs/heads/candidate"]);
        assert_ne!(pushed, head);
        assert_eq!(publication.pushed_sha.as_deref(), Some(pushed.as_str()));
        assert_eq!(
            git(remote.path(), &["show", "candidate:addressed"]),
            "feedback addressed"
        );
        assert_eq!(
            git(remote.path(), &["show", "candidate:published"]),
            "original work"
        );
        let feedback =
            crate::agent_task_feedback::CookFeedbackStore::from_current_data_root().unwrap();
        let findings = feedback.list(cook_id).unwrap();
        assert_eq!(
            findings[0].consumed_by_attempt_id.as_deref(),
            Some(successor)
        );
        assert_eq!(findings[0].text, submission.text);
        if amended_feedback.is_some() {
            let body = std::fs::read_to_string(body).expect("published PR body");
            let amendment = body
                .lines()
                .find(|line| line.starts_with("- Gate-policy amendment ("))
                .unwrap_or_else(|| panic!("missing amendment in published body:\n{body}"));
            let (_, reason) = amendment.split_once("; ").unwrap();
            let (reason, commands) = reason.split_once("): ").unwrap();
            assert!(
                reason.starts_with(
                    "Address findings. 1. Keep the original work. 2. Update `&lt;!-- marker -->`."
                ),
                "{reason}"
            );
            assert_eq!(reason.chars().count(), 240);
            assert!(reason.ends_with('…'), "{reason}");
            assert_eq!(
                commands,
                r#"["test -f addressed"] → ["set -eu\ntest -s addressed"]"#
            );
            assert!(!body.contains("Unpublished tail."));
            assert!(!body.contains("fixture-secret-123"));
        }
    });
}

struct PublishedFeedbackExecutor {
    head: String,
    feedback: String,
}

impl AgentTaskExecutorAdapter for PublishedFeedbackExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        assert_eq!(
            request.inputs["homeboy"]["cook_feedback"][0]["text"],
            self.feedback
        );
        assert_eq!(
            request.inputs["homeboy"]["cook_feedback"][0]["candidate_sha"],
            self.head
        );
        let root = Path::new(request.workspace.root.as_deref().unwrap());
        assert_eq!(
            homeboy_test_support::git::output(root, &["rev-parse", "HEAD"]),
            self.head
        );
        std::fs::write(root.join("addressed"), "feedback addressed\n").unwrap();
        homeboy_test_support::git::output(root, &["add", "addressed"]);
        homeboy_test_support::git::output(root, &["commit", "-m", "Address findings"]);
        crate::agent_task::AgentTaskOutcome {
            task_id: request.task_id,
            status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
            outputs: test_review_form_outputs(),
            metadata: serde_json::json!({"model": request.executor.model()}),
            ..Default::default()
        }
    }
}

fn retryable_lab_pre_provider_cook(cook_id: &str, message: &str) -> CookRequest {
    let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    options.identity.initial_run_id = format!("{cook_id}-attempt-1");
    options.retry_policy.max_attempts = 2;
    options.identity.initial_plan.tasks[0].executor.backend = "homeboy-lab".to_string();
    options.identity.initial_plan.tasks[0].source_refs = vec![AgentTaskSourceRef {
        kind: "git".to_string(),
        uri: "https://example.test/workload.git".to_string(),
        revision: Some("source-a".to_string()),
    }];
    super::super::persist_initial_recipe(&options).expect("persist Cook recipe");
    super::super::materialize_initial_cook_attempt(&options).expect("materialize first attempt");
    agent_task_lifecycle::rewrite_record_for_test(&options.identity.initial_run_id, |record| {
        record.set_runner_binding_for_test(Some("fixture-lab"), None);
        record.materialization_for_test().source_checkout = Some(
            agent_task_lifecycle::SourceCheckout::at_path_for_test("source-a"),
        );
    })
    .expect("seed Lab identity");
    agent_task_lifecycle::record_pre_execution_failure(
        &options.identity.initial_run_id,
        &options.identity.initial_plan,
        "lab_workspace_stage",
        &Error::internal_io(message, None).with_retryable(true),
    )
    .expect("record Lab pre-provider failure");
    options
}

#[test]
fn snapshot_divergence_opens_a_per_cook_circuit_until_source_identity_changes() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_lab_pre_provider_cook(
            "snapshot-circuit",
            "source and staged snapshot manifests differ; refusing a mixed snapshot",
        );
        let source = agent_task_lifecycle::exact_record(&options.identity.initial_run_id)
            .expect("source record");
        assert!(source.runner_phase().lab_pre_execution_circuit.is_some());
        agent_task_lifecycle::admit_lab_pre_execution_replay(
            &source,
            &options.identity.initial_plan,
        )
        .expect_err("direct admission rejects identical identity");
        let error = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions::default(),
        )
        .expect_err("identical snapshot replay is refused before reservation");
        assert_eq!(error.details["field"], "lab_pre_execution_circuit_breaker");
        assert_eq!(
            error.details["action"],
            "repair_lab_pre_execution_and_retry"
        );
        assert_eq!(
            agent_task_lifecycle::list_records_in_store(&test_lifecycle_store())
                .expect("records")
                .len(),
            1
        );
        assert_eq!(
            agent_task_lifecycle::exact_record(&options.identity.initial_run_id)
                .expect("source record")
                .provider_executions_consumed(),
            0
        );

        agent_task_lifecycle::rewrite_record_for_test(&options.identity.initial_run_id, |record| {
            record.materialization_for_test().source_checkout = Some(
                agent_task_lifecycle::SourceCheckout::at_path_for_test("source-b"),
            );
        })
        .expect("record refreshed source identity");
        let replay = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions::default(),
        )
        .expect("changed source identity reopens only this Cook");
        assert_eq!(
            replay.record.cook_id(),
            Some(options.identity.cook_id.as_str())
        );
    });
}

#[test]
fn retryable_pre_provider_retry_rejects_a_lifecycle_reservation_collision_without_recipe_mutation()
{
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-retry-collision", 2);
        let collision_id = "cook-retry-reservation-collision";
        let unrelated = AgentTaskPlan::new("unrelated-plan", Vec::new());
        agent_task_lifecycle::submit_plan(&unrelated, Some(collision_id))
            .expect("submit unrelated run");

        let error = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                new_run_id: Some(collision_id),
                ..Default::default()
            },
        )
        .expect_err("colliding lifecycle reservation is rejected before Cook mutation");

        assert_eq!(error.details["field"], "new_run_id");
        assert_eq!(
            agent_task_lifecycle::load_plan(collision_id).expect("unrelated plan remains intact"),
            unrelated
        );
        assert_eq!(
            super::super::load_recipe(&options.identity.cook_id)
                .expect("recipe remains intact")
                .attempts
                .len(),
            1
        );
        assert_eq!(
            agent_task_lifecycle::cook_index(&options.identity.cook_id)
                .expect("index remains intact")
                .attempts
                .len(),
            1
        );
    });
}

#[test]
fn repeated_zero_execution_replacements_keep_one_semantic_attempt_and_unique_lineage() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-retry-replacements", 1);
        let first = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions::default(),
        )
        .expect("first zero-execution replacement");
        agent_task_lifecycle::record_pre_execution_failure(
            &first.record.run_id,
            &options.identity.initial_plan,
            "gate_environment.preserve",
            &Error::validation_invalid_argument("CARGO_HOME", "still unavailable", None, None)
                .with_retryable(true),
        )
        .expect("record second zero-execution failure");
        let second = crate::agent_task_service::retry(
            &first.record.run_id,
            crate::agent_task_service::AgentTaskRetryOptions::default(),
        )
        .expect("second zero-execution replacement");

        assert_ne!(first.record.run_id, second.record.run_id);
        assert_eq!(first.record.cook_attempt(), Some(1));
        assert_eq!(second.record.cook_attempt(), Some(1));
        assert_eq!(second.record.retry_of(), Some(first.record.run_id.as_str()));
        let recipe =
            super::super::load_recipe(&options.identity.cook_id).expect("replacement lineage");
        assert_eq!(recipe.attempts.len(), 3);
        assert!(recipe.attempts.iter().all(|attempt| attempt.attempt == 1));
        assert_eq!(recipe.attempts[0].run_id, options.identity.initial_run_id);
        assert_eq!(recipe.attempts[1].run_id, first.record.run_id);
        assert_eq!(recipe.attempts[2].run_id, second.record.run_id);
        let stale_context = super::super::cook_failure_context(
            &options.identity.cook_id,
            Some(&first.record.run_id),
            "pre_execution_failure",
        )
        .expect("stale replacement failure context");
        assert!(stale_context
            .next_actions
            .iter()
            .all(|action| !action.command.contains("agent-task retry")));
    });
}

fn recover_preflight_step(cook_id: &str) -> crate::agent_task_service::CookRecoveryStep {
    let (report, exit_code) = crate::agent_task_service::recover_cook(
        cook_id,
        crate::agent_task_service::CookRecoveryRequest {
            preflight: true,
            ..Default::default()
        },
        &ReplacementOnlyRecoveryPerformer,
    )
    .expect("recover --preflight");
    assert_eq!(report.status, "pre_execution_failure");
    assert_eq!(exit_code, 0);
    report.step
}

#[test]
fn recover_takes_over_abandoned_continuation_claims() {
    struct Preflight;
    impl crate::agent_task_service::CookRecoveryPerformer for Preflight {
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            Ok((serde_json::json!({}), 0))
        }
        fn retry(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
    }
    // The claim owner pid no longer exists.
    let owner = u32::MAX;
    {
        homeboy_core::test_support::with_isolated_home(|_| {
            let options = retryable_pre_provider_cook("abandoned-continuation", 1);
            let recipes = CookRecipeStore::from_current_data_root().unwrap();
            recipes
                .enqueue_terminal_continuation(
                    &options.identity.cook_id,
                    &options.identity.initial_run_id,
                )
                .unwrap();
            agent_task_lifecycle::rewrite_record_for_test(
                &options.identity.initial_run_id,
                |record| {
                    let mut continuation = record.cook_continuation().cloned().unwrap();
                    continuation.work.as_mut().unwrap().stage =
                        agent_task_lifecycle::CookContinuationStage::Claimed {
                            claim_identity: "abandoned".into(),
                            owner_pid: owner,
                            owner_boot_id: None,
                            owner_start_identity: None,
                            cancel_requested: false,
                        };
                    record.set_cook_continuation_for_test(Some(continuation));
                },
            )
            .unwrap();
            let (report, exit) = crate::agent_task_service::recover_cook(
                &options.identity.cook_id,
                crate::agent_task_service::CookRecoveryRequest {
                    preflight: true,
                    ..Default::default()
                },
                &Preflight,
            )
            .unwrap();
            assert_eq!(exit, 0);
            assert_eq!(
                report.step,
                crate::agent_task_service::CookRecoveryStep::Continue { rearm: false }
            );
            assert!(
                recipes
                    .claim_continuation_for(
                        &options.identity.cook_id,
                        &options.identity.initial_run_id,
                    )
                    .unwrap()
                    .is_some()
            );
        });
    }
}

#[test]
fn zero_execution_pre_execution_failure_recovers_by_retrying_its_recipe() {
    for (case, retryable, expected) in [
        (
            "retryable substrate failure",
            true,
            crate::agent_task_service::CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            },
        ),
        (
            "non-retryable materialization failure",
            false,
            crate::agent_task_service::CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            },
        ),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let options = retryable_pre_provider_cook("cook-materialization-failure", 1);
            agent_task_lifecycle::rewrite_record_for_test(
                &options.identity.initial_run_id,
                |record| {
                    record
                        .runner_phase_for_test()
                        .pre_execution_failure
                        .as_mut()
                        .unwrap()["retryable"] = serde_json::json!(retryable);
                },
            )
            .expect("set failure classification");

            assert_eq!(
                recover_preflight_step(&options.identity.cook_id),
                expected,
                "{case}"
            );
            let retry = crate::agent_task_service::retry(
                &options.identity.initial_run_id,
                crate::agent_task_service::AgentTaskRetryOptions::default(),
            )
            .expect("retry replays the durable recipe attempt");
            assert_eq!(
                retry.record.cook_id(),
                Some(options.identity.cook_id.as_str())
            );
            assert_eq!(retry.record.cook_attempt(), Some(1));
            assert_eq!(
                retry.record.retry_of(),
                Some(options.identity.initial_run_id.as_str()),
                "{case}"
            );
        });
    }
}

#[test]
fn lab_pre_execution_retry_preserves_admitted_placement_and_accepts_projected_step() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-lab-retry-placement", 1);
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
        use homeboy_lab_contract::*;
        let decision = ExecutionPlacementDecision::new(
            "lab-route-contract",
            "v1",
            ExecutionPlacementIdentity {
                repository: "repo".into(),
                workspace: "/ws/repo".into(),
                task: "cook-repo".into(),
                candidate: None,
                base: None,
            },
            Placement::Auto,
            ExecutionPlacementRequirement::Either,
            EffectiveExecutionPlacement::Lab,
            Some(ExecutionPlacementRunnerSelection {
                runner_id: "homeboy-lab".into(),
                source: RunnerSelectionSource::Policy,
            }),
            ExecutionPlacementFallback {
                local_allowed: true,
                reason: None,
            },
            ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        );
        recipe.promotion_transport["attempt_dispatch"] = serde_json::json!({
            "kind": "lab", "runner_id": "homeboy-lab", "execution_placement_decision": decision,
        });
        recipes.persist_recipe(&recipe).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(&options.identity.initial_run_id, |record| {
            let failure = record
                .runner_phase_for_test()
                .pre_execution_failure
                .as_mut()
                .unwrap();
            failure["phase"] = serde_json::json!("lab_handoff_preacceptance");
            failure["error_code"] = serde_json::json!("validation.invalid_argument");
            failure["message"] = serde_json::json!(
                "verified daemon reports 0 active job(s), but typed /jobs exposed 17"
            );
        })
        .unwrap();

        assert_eq!(
            recover_preflight_step(&options.identity.cook_id),
            super::super::CookRecoveryStep::Retry {
                replaces_checkpoint: false
            }
        );
        crate::agent_task_service::retry_admission(&options.identity.initial_run_id).unwrap();
        let source = agent_task_lifecycle::exact_record(&options.identity.initial_run_id).unwrap();
        assert_eq!(
            super::super::cook_recovery_placement_decision(&source),
            Some(decision.clone())
        );
        let (recovery, exit) = crate::recovery_action::execute(
            &options.identity.cook_id,
            serde_json::from_value(serde_json::json!({})).unwrap(),
        )
        .expect("recover performs the projected retry on the controller");
        assert_eq!(exit, 0, "{recovery}");
        let successor = recovery["run_id"].as_str().unwrap();
        assert_ne!(successor, options.identity.initial_run_id);
        // Read back the durable reservation, as a restarted controller would;
        // placement must not depend on the retry caller's process-local route.
        let store = test_lifecycle_store();
        let reserved = store.read_record(successor).unwrap();
        assert_eq!(reserved.execution_placement_decision(), Some(&decision));
        assert_eq!(
            reserved.retry_of(),
            Some(options.identity.initial_run_id.as_str())
        );
        let intent = crate::agent_task_service::current_execution_intent(&store, &reserved)
            .unwrap()
            .unwrap();
        assert_eq!(intent.runner.as_deref(), Some("homeboy-lab"));
        assert_eq!(
            intent.step.wait.runner_eligible.as_deref(),
            Some("homeboy-lab")
        );
        assert_eq!(
            reserved.retry_lineage().unwrap().cook_placement.as_ref(),
            Some(&recipe.promotion_transport["attempt_dispatch"])
        );
    });
}

#[test]
fn execution_step_reservation_crash_entry() {
    let Some(marker) = std::env::var_os("S8_RESERVATION_MARKER") else {
        return;
    };
    crate::agent_task_service::execution::reserve_cook_retry_for_test(
        &test_lifecycle_store(),
        "cook-reservation-boundary-attempt-1",
        "cook-reservation-boundary-attempt-1-retry",
    )
    .unwrap();
    std::fs::write(marker, "reserved").unwrap();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[test]
fn execution_step_reservation_before_recipe_and_index_repairs_and_executes_provider_once() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let options = retryable_pre_provider_cook("cook-reservation-boundary", 2);
        let reserved = format!("{}-retry", options.identity.initial_run_id);
        let store = test_lifecycle_store();
        let marker = home.path().join("reservation-committed");
        kill_test_child_at_marker(
            "agent_task_service::cook::tests::execution_step_reservation_crash_entry",
            &[("S8_RESERVATION_MARKER", marker.as_os_str())],
            &marker,
        );
        // Reopen both durable stores before repairing the killed caller's
        // reservation. Lost admission/ACK replay selects the same daemon job.
        crate::agent_task_service::register_execution_step_hooks();
        let intent = current_intent(&store, &reserved);
        let path = store.data_root().join("reservation-jobs.sqlite");
        let harness = step_harness(&intent, &path, "reservation-original");
        let admitted = harness
            .admit_keyed(intent.step.submission().unwrap())
            .unwrap();
        let restarted = harness.reopen(&path, "reservation-restarted").unwrap();
        assert_eq!(
            restarted
                .admit_keyed(intent.step.submission().unwrap())
                .unwrap()
                .id,
            admitted.id
        );
        store
            .open_observation_initialized()
            .unwrap()
            .acknowledge_work_intent(
                &intent.intent_id,
                &serde_json::json!({"scheduled": true, "job_id": admitted.id.to_string()}),
            )
            .unwrap();
        assert_eq!(
            super::super::load_recipe(&options.identity.cook_id)
                .unwrap()
                .attempts
                .len(),
            1
        );
        assert_eq!(
            store
                .read_cook_index(&options.identity.cook_id)
                .unwrap()
                .latest_run_id,
            options.identity.initial_run_id
        );
        let frozen = store.read_controller_plan(&reserved).unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            execute_reserved_retry_fixture(
                &reserved,
                Arc::new(RecordingImmediateSuccessExecutor {
                    starts: starts.clone(),
                }),
            );
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        let recipe = super::super::load_recipe(&options.identity.cook_id).unwrap();
        assert_eq!(recipe.attempts.len(), 2);
        assert_eq!(recipe.attempts[1].run_id, reserved);
        assert_eq!(
            recipe.attempts[1].attempt, 1,
            "transport replacement retains the provider attempt"
        );
        assert_eq!(recipe.attempts[1].plan, frozen);
        assert_eq!(
            store
                .read_cook_index(&options.identity.cook_id)
                .unwrap()
                .latest_run_id,
            reserved
        );
        assert_eq!(
            store
                .read_record(&reserved)
                .unwrap()
                .provider_executions_consumed(),
            1
        );
        assert_eq!(
            agent_task_lifecycle::list_records_in_store(&test_lifecycle_store())
                .unwrap()
                .len(),
            2
        );
    });
}

#[test]
fn only_an_unsettled_successor_owns_its_source_attempt() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-one-successor", 2);
        let source = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);
        let successor = || {
            let recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
            super::super::cook_follow_up::unsettled_successor(&store, &recipe, source).unwrap()
        };
        assert_eq!(successor(), None);
        let retry =
            super::super::retry(source, super::super::AgentTaskRetryOptions::default()).unwrap();
        assert_eq!(successor().as_ref(), Some(&retry.record.run_id));
        agent_task_lifecycle::rewrite_record_for_test(&retry.record.run_id, |record| {
            record.set_state_for_test(RunExecutionState::Failed);
        })
        .unwrap();
        assert_eq!(successor(), None);
    });
}

#[test]
fn driver_contention_does_not_spend_an_execution_attempt() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-driver-wait", 2);
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);
        let retry = super::super::retry(
            &options.identity.initial_run_id,
            super::super::AgentTaskRetryOptions::default(),
        )
        .unwrap();
        let run_id = &retry.record.run_id;
        // One failure short of exhausting ordinary execution-step recovery.
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record
                .execution_step_for_test()
                .scheduling
                .as_mut()
                .unwrap()
                .recovery_failures = 19;
        })
        .unwrap();
        let live = recipes
            .try_acquire_cook_driver(&options.identity.cook_id)
            .unwrap()
            .unwrap();
        let intent = current_intent(&store, run_id);
        let error = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    super::super::execute_execution_step_reported(
                        &intent.intent_id,
                        Arc::new(UnusedExecutor),
                        |_| Ok(None),
                        &QueuedRunTransport,
                    )
                })
                .join()
                .unwrap()
                .unwrap_err()
        });
        assert!(super::super::is_cook_driver_contention(&error.details));
        assert_eq!(
            store.read_record(run_id).unwrap().state(),
            RunExecutionState::Queued
        );
        let mut delivery = terminal_delivery(&intent);
        delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
        delivery.error = Some(serde_json::json!({
            "message": error.message, "details": error.details, "retryable": error.retryable,
        }));
        let receipt =
            super::super::execution_step::consume_execution_terminal_in_store(&store, &delivery)
                .unwrap();
        assert_eq!(receipt["disposition"], "driver_wait");
        let record = store.read_record(run_id).unwrap();
        assert_eq!(record.state(), RunExecutionState::Queued);
        assert_eq!(record.execution_scheduling().unwrap().recovery_failures, 19);
        let next = current_intent(&store, run_id);
        assert_ne!(next.intent_id, intent.intent_id);
        assert_eq!(next.recovery_attempt, intent.recovery_attempt);
        drop(live);
        let starts = Arc::new(AtomicUsize::new(0));
        execute_reserved_retry_fixture(
            run_id,
            Arc::new(RecordingImmediateSuccessExecutor {
                starts: starts.clone(),
            }),
        );
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    });
}

/// A recipe-recorded attempt whose lifecycle reservation never landed (the
/// Cook exited between the two writes) is materialized from its recorded
/// lineage, instead of refusing every later recovery of the Cook.
#[test]
fn retryable_pre_provider_retry_materializes_orphaned_recipe_attempt() {
    use super::super::cook_lineage::{CookAttemptLineage, CookLineageKind};
    for kind in [CookLineageKind::Retry, CookLineageKind::GateFix] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let options = retryable_pre_provider_cook("cook-retry-orphaned-attempt", 2);
            let orphaned_run_id = format!("{}-attempt-2-orphan", options.identity.cook_id);
            super::super::cook_recipe::record_recipe_attempt_with_lineage_in_store(
                &super::super::cook_recipe::CookRecipeStore::from_current_data_root()
                    .expect("Cook recipe store"),
                &options.identity.cook_id,
                2,
                &orphaned_run_id,
                &options.identity.initial_plan,
                Some(CookAttemptLineage {
                    source_run_id: options.identity.initial_run_id.clone(),
                    kind,
                    source_patch_sha256: None,
                }),
            )
            .expect("persist the attempt before its interrupted reservation");
            assert!(!agent_task_lifecycle::run_record_exists(&orphaned_run_id)
                .expect("probe missing lifecycle reservation"));

            let recovered = crate::agent_task_service::retry(
                &options.identity.initial_run_id,
                crate::agent_task_service::AgentTaskRetryOptions {
                    run: true,
                    force: true,
                    ..Default::default()
                },
            )
            .unwrap_or_else(|error| panic!("{kind:?} orphan: {error:?}"));

            assert_eq!(recovered.record.run_id, orphaned_run_id, "{kind:?}");
            assert!(recovered.run, "{kind:?}");
            assert_eq!(recovered.record.cook_attempt(), Some(2), "{kind:?}");
            assert_eq!(
                recovered
                    .record
                    .retry_lineage()
                    .unwrap()
                    .recipe_recovered_from,
                recovered.record.retry_of().map(str::to_string),
                "{kind:?}"
            );
        });
    }
}

#[test]
fn retryable_pre_provider_retry_concurrently_claims_one_successor() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-retry-concurrent", 2);
        let barrier = Arc::new(Barrier::new(4));
        let retries = (0..4)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                let run_id = options.identity.initial_run_id.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let retry = crate::agent_task_service::retry(
                        &run_id,
                        crate::agent_task_service::AgentTaskRetryOptions::default(),
                    )
                    .expect("concurrent retry converges");
                    (retry.record.run_id, retry.created)
                })
            })
            .collect::<Vec<_>>();
        let run_ids = retries
            .into_iter()
            .map(|retry| retry.join().expect("retry thread"))
            .collect::<Vec<_>>();

        assert!(run_ids.iter().all(|(run_id, _)| run_id == &run_ids[0].0));
        assert_eq!(
            run_ids.iter().filter(|(_, created)| *created).count(),
            1,
            "only the reservation owner may launch the local retry child"
        );
        let recipe = super::super::load_recipe(&options.identity.cook_id).expect("bound recipe");
        let index =
            agent_task_lifecycle::cook_index(&options.identity.cook_id).expect("bound index");
        assert_eq!(recipe.attempts.len(), 2);
        assert_eq!(recipe.attempts[1].run_id, run_ids[0].0.as_str());
        assert_eq!(index.attempts.len(), 2);
        assert_eq!(index.latest_run_id, run_ids[0].0.as_str());
        assert_eq!(
            agent_task_lifecycle::list_records_in_store(&test_lifecycle_store())
                .expect("durable lifecycle records")
                .len(),
            2,
            "the source and one bound successor are the only durable runs"
        );
    });
}

#[test]
fn failed_provider_retry_returns_terminal_successor_without_reexecution() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options = retryable_pre_provider_cook("cook-retry-terminal-success", 2);
        let successor_run_id =
            agent_task_lifecycle::cook_attempt_run_id(&options.identity.cook_id, 2);
        agent_task_lifecycle::rewrite_record_for_test(&options.identity.initial_run_id, |record| {
            // An executed attempt without a candidate is eligible for a new
            // attempt, not a replay of the same pre-execution failure.
            record.runner_phase_for_test().pre_execution_failure = None;
            record.set_provider_execution_for_test(
                agent_task_lifecycle::ProviderExecutionState::Failed,
            );
        })
        .unwrap();
        crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                new_run_id: Some(&successor_run_id),
                ..Default::default()
            },
        )
        .expect("reserve and bind a complete semantic retry intent");
        assert_eq!(
            execute_reserved_retry_fixture(&successor_run_id, Arc::new(TerminalSuccessExecutor),),
            1,
            "{:#?}",
            agent_task_lifecycle::exact_record(&successor_run_id)
        );
        let completed = agent_task_lifecycle::exact_record(&successor_run_id).unwrap();
        assert_eq!(completed.provider_executions_consumed(), 1);
        assert_eq!(
            completed.controller_failure().unwrap().diagnostic["details"]["field"],
            "source.candidate"
        );

        let retry = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                run: true,
                ..Default::default()
            },
        )
        .expect("terminal successor is authoritative");

        assert_eq!(retry.record.run_id, successor_run_id);
        assert_eq!(
            retry.record.state(),
            homeboy_lifecycle_contract::RunExecutionState::Succeeded
        );
        assert!(!retry.run);
        assert_eq!(
            agent_task_lifecycle::cook_index(&options.identity.cook_id)
                .expect("initial Cook index remains intact")
                .attempts
                .len(),
            2
        );
    });
}

#[test]
fn replayed_materialized_attempt_terminalizes_when_canonicalization_fails() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let workspace = tempfile::tempdir().expect("workspace root");
        let cook_id = "cook-replayed-canonicalization-admission";
        let run_id = "cook-replayed-canonicalization-admission-attempt-1-run";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.workspace.source_worktree_path = Some(workspace.path().join("missing"));

        // Simulate interruption after materialization but before the startup
        // canonicalization phase. Replay must not leave this queued forever.
        persist_initial_recipe(&options).expect("persist recipe before interruption");
        let recipe_store = CookRecipeStore::from_current_data_root().expect("recipe store");
        let lifecycle_store = test_lifecycle_store();
        recover_recipe_attempt_with_stores(&recipe_store, &lifecycle_store, run_id)
            .expect("materialize interrupted attempt");
        assert_eq!(
            lifecycle_store
                .read_record(run_id)
                .expect("queued replay record")
                .state(),
            RunExecutionState::Queued
        );

        let replay = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("replay returns durable canonicalization failure");
        assert_eq!(replay.value.status.as_str(), "pre_execution_failure");
        let record = lifecycle_store
            .read_record(run_id)
            .expect("terminal replay record");
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert!(record.runner_phase().pre_execution_failure.is_some());
    });
}

#[test]
fn normal_cook_repairs_the_immutable_attempt_when_replay_uses_a_fresh_run_id() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-replayed-initial-lifecycle-recovery";
        let durable_run_id = "cook-replayed-initial-lifecycle-recovery-attempt-1-durable";
        let replay_run_id = "cook-replayed-initial-lifecycle-recovery-fresh-attempt-1";
        let dispatches = Arc::new(AtomicUsize::new(0));
        let mut durable_options = batch_cook_options(
            cook_id,
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::clone(&dispatches),
            }),
        );
        durable_options.identity.initial_run_id = durable_run_id.to_string();
        project_controller_owned_gate_contract(&mut durable_options);
        project_initial_finalizing_review_form_contract(&mut durable_options)
            .expect("project review-form contract");
        persist_initial_recipe(&durable_options).expect("persist immutable recipe");

        let mut replay_options = batch_cook_options(
            cook_id,
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::clone(&dispatches),
            }),
        );
        replay_options.identity.initial_run_id = replay_run_id.to_string();
        agent_task_lifecycle::fail_next_record_write_for_test();

        let report = run_cook(CookContext::new(replay_options, Arc::new(UnusedExecutor)))
            .expect("normal Cook repairs the immutable attempt");

        assert_eq!(report.exit_code, 1);
        assert_eq!(report.value.status.as_str(), "pre_execution_failure");
        assert_eq!(report.value.latest_run_id.as_deref(), Some(durable_run_id));
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);
        assert!(agent_task_lifecycle::run_record_exists(durable_run_id)
            .expect("immutable lifecycle exists"));
        assert!(!agent_task_lifecycle::run_record_exists(replay_run_id)
            .expect("fresh caller identity remains unused"));
        let index = agent_task_lifecycle::cook_index(cook_id).expect("Cook index exists");
        assert_eq!(index.latest_run_id, durable_run_id);
        assert_eq!(index.attempts.len(), 1);
    });
}

#[test]
fn recipe_recovery_rejects_foreign_lifecycle_record_before_indexing() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let recipe_store = CookRecipeStore::new(context.path_roots());
    let cook_id = "cook-recipe-foreign-record";
    let run_id = "cook-recipe-foreign-record-attempt-1";
    let mut options = batch_cook_options(
        cook_id,
        Arc::new(RecordingDetachedAttemptDispatcher {
            dispatches: Arc::new(AtomicUsize::new(0)),
        }),
    );
    options.identity.initial_run_id = run_id.to_string();
    recipe_store
        .persist_initial_recipe(&options)
        .expect("persist recipe");
    submit_plan_in_test_store(
        &lifecycle_store,
        &options.identity.initial_plan,
        Some(run_id),
    )
    .expect("persist foreign lifecycle record");
    agent_task_lifecycle::record_cook_attempt_in_store(&lifecycle_store, "other-cook", 1, run_id)
        .expect("bind foreign Cook ownership");

    let error = recover_recipe_attempt_with_stores(&recipe_store, &lifecycle_store, cook_id)
        .expect_err("foreign lifecycle record is rejected");
    assert!(error.message.contains("belongs to a different Cook"));
    assert!(
        !agent_task_lifecycle::cook_index_exists_in_store(&lifecycle_store, cook_id)
            .expect("no local index written")
    );
    assert_eq!(
        agent_task_lifecycle::exact_record_in_store(&lifecycle_store, run_id)
            .expect("foreign record remains")
            .cook_id(),
        Some("other-cook")
    );
}

#[test]
fn concurrent_cook_registration_preserves_every_attempt() {
    homeboy_core::test_support::with_isolated_home(|_| {
        with_strict_config_lock(|| {
            let cook_id = "cook-concurrent-index";
            let first = "cook-concurrent-index-attempt-1";
            let second = "cook-concurrent-index-attempt-2";
            let plan = batch_cook_options(
                cook_id,
                Arc::new(RecordingDetachedAttemptDispatcher {
                    dispatches: Arc::new(AtomicUsize::new(0)),
                }),
            )
            .identity
            .initial_plan;
            agent_task_lifecycle::submit_plan(&plan, Some(first)).expect("submit first");
            agent_task_lifecycle::submit_plan(&plan, Some(second)).expect("submit second");
            let barrier = Arc::new(Barrier::new(2));
            let left = {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    agent_task_lifecycle::record_cook_attempt_in_store(
                        &test_lifecycle_store(),
                        cook_id,
                        1,
                        first,
                    )
                })
            };
            let right = {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    agent_task_lifecycle::record_cook_attempt_in_store(
                        &test_lifecycle_store(),
                        cook_id,
                        2,
                        second,
                    )
                })
            };
            left.join()
                .expect("first registration thread")
                .expect("register first");
            right
                .join()
                .expect("second registration thread")
                .expect("register second");
            let index = agent_task_lifecycle::cook_index(cook_id).expect("concurrent index");
            assert_eq!(index.attempts.len(), 2);
            assert!(index.attempts.iter().any(|attempt| attempt.run_id == first));
            assert!(index
                .attempts
                .iter()
                .any(|attempt| attempt.run_id == second));
            assert_eq!(index.latest_run_id, second);
        });
    });
}

#[test]
fn strict_cross_cook_run_ownership_rejection_leaves_state_unchanged() {
    homeboy_core::test_support::with_isolated_home(|_| {
        with_strict_config_lock(|| {
            let run_id = "cook-cross-owner-attempt";
            let plan = batch_cook_options(
                "cook-cross-owner-a",
                Arc::new(RecordingDetachedAttemptDispatcher {
                    dispatches: Arc::new(AtomicUsize::new(0)),
                }),
            )
            .identity
            .initial_plan;
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit shared run");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                "cook-cross-owner-a",
                1,
                run_id,
            )
            .expect("bind first owner");
            let before_record = agent_task_lifecycle::exact_record(run_id).expect("record before");
            let before_index =
                agent_task_lifecycle::cook_index("cook-cross-owner-a").expect("first index before");

            let error = agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                "cook-cross-owner-b",
                1,
                run_id,
            )
            .expect_err("second Cook cannot claim the same run");
            assert!(error
                .message
                .contains("already owned by a different Cook attempt"));
            assert_eq!(
                agent_task_lifecycle::exact_record(run_id).expect("record after"),
                before_record
            );
            assert_eq!(
                agent_task_lifecycle::cook_index("cook-cross-owner-a").expect("first index after"),
                before_index
            );
            assert!(!agent_task_lifecycle::cook_index_exists_in_store(
                &test_lifecycle_store(),
                "cook-cross-owner-b"
            )
            .expect("second index remains absent"));
        });
    });
}

/// Submit a Cook attempt as a detached Lab run and project its succeeded
/// terminal runner snapshot, as the terminal Lab mirror does.
fn submit_terminal_lab_attempt(
    plan: &AgentTaskPlan,
    run_id: &str,
    runner_id: &str,
    runner_job_id: &str,
    remote_workspace: &str,
) {
    agent_task_lifecycle::submit_plan(plan, Some(run_id)).expect("submit Lab attempt");
    agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
        run_id,
        runner_id,
        runner_job_id,
        remote_workspace,
        remote_command: &["homeboy".to_string(), "agent-task".to_string()],
    })
    .expect("accept Lab handoff");
    let outcomes = plan
        .tasks
        .iter()
        .map(|task| crate::agent_task::AgentTaskOutcome {
            task_id: task.task_id.clone(),
            status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let aggregate = crate::agent_task_scheduler::AgentTaskAggregate {
        schema: "homeboy/agent-task-aggregate/v1".to_string(),
        plan_id: plan.plan_id.clone(),
        totals: crate::agent_task_scheduler::AgentTaskAggregateTotals::from_outcomes(
            plan.tasks.len(),
            &outcomes,
        ),
        outcomes,
        events: Vec::new(),
        artifact_lineage: Vec::new(),
        child_runs: Vec::new(),
        artifact_bindings: Vec::new(),
        queue: Default::default(),
    };
    let job_id = uuid::Uuid::parse_str(runner_job_id).expect("runner job id");
    let snapshot = homeboy_core::api_jobs::RunnerJobLogSnapshot {
        job: homeboy_core::api_jobs::Job {
            id: job_id,
            operation: "agent-task".to_string(),
            status: homeboy_core::api_jobs::JobStatus::Succeeded,
            created_at_ms: 1,
            updated_at_ms: 2,
            started_at_ms: Some(1),
            finished_at_ms: Some(2),
            event_count: 1,
            source_snapshot: None,
            path_materialization_plan: None,
            stale_reason: None,
            daemon_lease_id: None,
            target_runner_id: None,
            target_project_id: None,
            artifacts: Vec::new(),
            runner_job_projection: None,
        },
        events: vec![homeboy_core::api_jobs::JobEvent {
            sequence: 1,
            job_id,
            kind: homeboy_core::api_jobs::JobEventKind::Progress,
            timestamp_ms: 2,
            message: Some("terminal Cook aggregate".to_string()),
            data: Some(serde_json::json!({
                "schema": "homeboy/agent-task-run-plan-lifecycle-event/v1",
                "identity": {
                    "runner_id": runner_id,
                    "runner_job_id": runner_job_id,
                    "persisted_run_id": run_id,
                    "run_id": run_id,
                },
                "aggregate": aggregate,
            })),
        }],
    };
    assert!(
        agent_task_lifecycle::project_terminal_runner_result_in_store(
            &test_lifecycle_store(),
            run_id,
            &snapshot,
        )
        .expect("project actual terminal runner snapshot")
    );
    assert_eq!(
        agent_task_lifecycle::exact_record(run_id)
            .expect("projected record")
            .state(),
        homeboy_lifecycle_contract::RunExecutionState::Succeeded,
        "terminal Lab mirror projection must settle the lifecycle before enqueue"
    );
}

#[test]
fn terminal_lab_cook_provider_result_queues_continuation_without_status_or_resume() {
    homeboy_core::test_support::with_isolated_home(|_| {
        with_strict_config_lock(|| {
            let cook_id = "cook-strict-terminal-lab";
            let run_id = "cook-strict-terminal-lab-attempt";
            let mut options = batch_cook_options(
                cook_id,
                Arc::new(RecordingDetachedAttemptDispatcher {
                    dispatches: Arc::new(AtomicUsize::new(0)),
                }),
            );
            options.identity.initial_run_id = run_id.to_string();
            let plan = options.identity.initial_plan.clone();
            let runner_job_id = "00000000-0000-0000-0000-000000000123";
            let recipe_store = super::super::cook_recipe::CookRecipeStore::from_current_data_root()
                .expect("Cook recipe store");
            recipe_store
                .persist_initial_recipe(&options)
                .expect("persist recipe");
            submit_terminal_lab_attempt(
                &plan,
                run_id,
                "strict-terminal-lab",
                runner_job_id,
                "/runner/strict-terminal-workspace",
            );

            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                run_id,
            )
            .expect("register terminal Cook without lock reentry");
            let interrupted =
                agent_task_lifecycle::reconcile_terminal_cook_provider_result_with_scheduler(
                    run_id,
                    |_| {
                        Err(homeboy_core::Error::internal_unexpected(
                            "interrupted before WorkJob submission",
                        ))
                    },
                )
                .expect_err("pending continuation survives failed submission");
            assert!(interrupted
                .message
                .contains("interrupted before WorkJob submission"));
            assert!(matches!(
                agent_task_lifecycle::exact_record(run_id)
                    .expect("pending after interruption")
                    .cook_continuation_work()
                    .map(|work| &work.stage),
                Some(agent_task_lifecycle::CookContinuationStage::Pending { .. })
            ));
            let accepted_before_ack = std::cell::Cell::new(0);
            let lost_ack = homeboy_core::daemon::orchestration::drain_work_intents_with(|intent| {
                assert_eq!(intent.run_id, run_id);
                accepted_before_ack.set(accepted_before_ack.get() + 1);
                Err(homeboy_core::Error::internal_unexpected(
                    "daemon stopped after accepting WorkJob before ACK",
                ))
            })
            .expect("unacknowledged intent is deferred after daemon interruption");
            assert!(lost_ack["deferred"][0]["last_error"]
                .as_str()
                .is_some_and(|error| error.contains("before ACK")));
            assert_eq!(accepted_before_ack.get(), 1);
            homeboy_core::observation::ObservationStore::open_initialized()
                .expect("observation store")
                .expire_work_intent_backoff()
                .expect("deferred intent backoff elapses");
            let scheduled = std::cell::Cell::new(0);
            let recovery = homeboy_core::daemon::orchestration::drain_work_intents_with(|intent| {
                scheduled.set(scheduled.get() + 1);
                let request = &intent.payload;
                assert_eq!(request["cook_id"], cook_id);
                assert_eq!(request["run_id"], run_id);
                assert_eq!(request["generation"], 0);
                assert_eq!(intent.run_id, run_id);
                homeboy_core::daemon::orchestration::WorkIntentReceipt::scheduled("shared-work-job")
            })
            .expect("daemon recovers durable pending work after interrupted event submission");
            assert_eq!(recovery["scheduled"][0]["job_id"], "shared-work-job");
            let reconciled = agent_task_lifecycle::exact_record(run_id).expect("recovered record");
            assert_eq!(reconciled.run_id, run_id);
            assert_eq!(scheduled.get(), 1);
            assert_eq!(
                homeboy_core::daemon::orchestration::drain_work_intents_with(|_| {
                    panic!("an acknowledged intent must not schedule a second job")
                })
                .expect("ACK settles indexed intent")["scheduled"],
                serde_json::json!([])
            );
            let claim = recipe_store
                .claim_continuation_for(cook_id, run_id)
                .expect("claim terminal continuation")
                .expect("terminal result is consumable without status/resume/read commands");
            agent_task_lifecycle::reconcile_terminal_cook_provider_result_with_scheduler(
                run_id,
                |_| panic!("a claimed continuation cannot schedule another work job"),
            )
            .expect("duplicate terminal projection is idempotent");
            claim.complete().expect("complete exact continuation claim");
            let receipt = agent_task_lifecycle::resolve_workspace_terminal_authority(
                run_id,
                "strict-terminal-lab",
                "/runner/strict-terminal-workspace",
                Some(runner_job_id),
            )
            .expect("read terminal authority")
            .expect("authority projected after unlock");
            assert_eq!(receipt.run_id, run_id);

            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                run_id,
            )
            .expect("replayed registration retains idempotent authority");
            assert!(agent_task_lifecycle::resolve_workspace_terminal_authority(
                run_id,
                "strict-terminal-lab",
                "/runner/strict-terminal-workspace",
                Some(runner_job_id),
            )
            .expect("re-read terminal authority")
            .is_some());
        });
    });
}

/// A running terminal continuation owns the Cook's active controller key and
/// drives later attempts inline. When such an attempt reaches its terminal
/// state, its result stays pending for that owner instead of submitting a
/// competing WorkJob that collides with the owner's active key (#16054).
#[test]
fn terminal_attempt_driven_by_a_running_continuation_does_not_schedule_a_competing_job() {
    homeboy_core::test_support::with_isolated_home(|_| {
        with_strict_config_lock(|| {
            let cook_id = "cook-two-attempt-terminal-lab";
            let first_run = "cook-two-attempt-terminal-lab-attempt-1";
            let second_run = "cook-two-attempt-terminal-lab-attempt-2";
            let mut options = batch_cook_options(
                cook_id,
                Arc::new(RecordingDetachedAttemptDispatcher {
                    dispatches: Arc::new(AtomicUsize::new(0)),
                }),
            );
            options.identity.initial_run_id = first_run.to_string();
            let first_plan = options.identity.initial_plan.clone();
            let recipe_store = super::super::cook_recipe::CookRecipeStore::from_current_data_root()
                .expect("Cook recipe store");
            recipe_store
                .persist_initial_recipe(&options)
                .expect("persist recipe");

            submit_terminal_lab_attempt(
                &first_plan,
                first_run,
                "two-attempt-lab",
                "00000000-0000-0000-0000-000000000201",
                "/runner/two-attempt-workspace",
            );
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                first_run,
            )
            .expect("register first attempt");
            agent_task_lifecycle::reconcile_terminal_cook_provider_result_with_scheduler(
                first_run,
                |_| {
                    homeboy_core::daemon::orchestration::WorkIntentReceipt::scheduled(
                        "owner-work-job",
                    )
                },
            )
            .expect("first attempt schedules the owning continuation");
            // The owning continuation's worker is running.
            let owner = recipe_store
                .claim_continuation_for(cook_id, first_run)
                .expect("claim first continuation")
                .expect("first attempt continuation is claimable");

            // That worker dispatches a second attempt, which then reaches its
            // terminal state while the owner still holds the active key.
            let mut second_plan = first_plan.clone();
            second_plan.plan_id = format!("{}-attempt-2", first_plan.plan_id);
            super::super::cook_recipe::record_recipe_attempt_with_lineage_in_store(
                &recipe_store,
                cook_id,
                2,
                second_run,
                &second_plan,
                None,
            )
            .expect("record second recipe attempt");
            submit_terminal_lab_attempt(
                &second_plan,
                second_run,
                "two-attempt-lab",
                "00000000-0000-0000-0000-000000000202",
                "/runner/two-attempt-workspace",
            );
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                2,
                second_run,
            )
            .expect("register second attempt");
            let second =
                agent_task_lifecycle::reconcile_terminal_cook_provider_result_with_scheduler(
                    second_run,
                    |_| panic!("the running continuation owns this Cook; no competing job"),
                )
                .expect("terminal projection under a running owner succeeds");
            assert!(matches!(
                second.cook_continuation_work().map(|work| &work.stage),
                Some(agent_task_lifecycle::CookContinuationStage::Pending { .. })
            ));

            // Once the owner settles, the pending result is still reachable.
            owner.complete().expect("owner completes");
            let scheduled = std::cell::Cell::new(0);
            agent_task_lifecycle::reconcile_terminal_cook_provider_result_with_scheduler(
                second_run,
                |request| {
                    assert_eq!(request["run_id"], second_run);
                    scheduled.set(scheduled.get() + 1);
                    homeboy_core::daemon::orchestration::WorkIntentReceipt::scheduled(
                        "next-work-job",
                    )
                },
            )
            .expect("pending second attempt schedules after the owner settles");
            assert_eq!(scheduled.get(), 1);
        });
    });
}

#[test]
fn retry_after_admission_failure_restores_managed_workspace_after_baseline_cleanup() {
    for (case, missing, expected_retryable) in [
        ("retained source", false, false),
        ("deleted source", true, true),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().expect("temp source root");
            let primary = temp.path().join("primary");
            let source = temp.path().join("source");
            std::fs::create_dir(&primary).expect("create primary");
            let git = |args: &[&str]| {
                homeboy_test_support::git::output(&primary, &args);
            };
            git(&["init", "--initial-branch=main"]);
            git(&["config", "user.email", "agent@example.test"]);
            git(&["config", "user.name", "Agent"]);
            std::fs::write(primary.join("fixture.txt"), "base\n").expect("write base");
            git(&["add", "fixture.txt"]);
            git(&["commit", "-m", "base"]);
            git(&[
                "remote",
                "add",
                "origin",
                primary.to_str().expect("UTF-8 primary path"),
            ]);
            git(&["fetch", "origin", "main:refs/remotes/origin/main"]);
            git(&[
                "worktree",
                "add",
                "--detach",
                source.to_str().expect("UTF-8 source path"),
                "HEAD",
            ]);
            std::fs::write(source.join("fixture.txt"), "dirty candidate\n")
                .expect("write dirty candidate");

            let run_id = "cook-admission-retry-attempt-1";
            let mut options = batch_cook_options(
                "cook-admission-retry",
                Arc::new(AdmissionFailingAttemptDispatcher {
                    message: "controller generation is held by another cook",
                    runtime_recovery: None,
                    phase: "controller_admission",
                    retryable: true,
                }),
            );
            options.identity.initial_run_id = run_id.to_string();
            options.workspace.source_worktree_path = Some(source.clone());
            options.workspace.to_worktree = source.display().to_string();
            options.provider_transport.provider_invocation =
                Some(homeboy_core::command_invocation::CommandInvocation {
                    argv: vec!["fixture-provider".to_string()],

                    ..Default::default()
                });
            options.identity.initial_plan.tasks[0].workspace.root =
                Some(source.display().to_string());
            options.identity.initial_plan.tasks[0].workspace.kind =
                Some("homeboy-worktree".to_string());
            options.identity.initial_plan.tasks[0]
                .workspace
                .materialization = serde_json::json!({
                "kind": "homeboy-worktree",
                "id": "source@cook-admission-retry",
                "root": source,
                "branch": "fix/cook-admission-retry",
            });

            run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
                .expect("persist admission failure");
            let retry_source = super::super::load_recipe("cook-admission-retry")
                .unwrap()
                .attempts
                .last()
                .unwrap()
                .run_id
                .clone();
            let failed_plan = agent_task_lifecycle::load_plan(&retry_source).expect("failed plan");
            let transient_root = std::path::PathBuf::from(
                failed_plan.tasks[0]
                    .workspace
                    .root
                    .as_deref()
                    .expect("baseline root"),
            );
            assert!(!transient_root.exists(), "initial baseline was cleaned up");
            if missing {
                std::fs::remove_dir_all(&source).expect("remove candidate source");
            }
            let reservation = crate::agent_task_service::retry(
                &retry_source,
                crate::agent_task_service::AgentTaskRetryOptions {
                    new_run_id: Some("cook-admission-retry-2"),
                    ..Default::default()
                },
            );
            if missing {
                let error = reservation.expect_err(case);
                assert_eq!(error.retryable, Some(expected_retryable), "{case}");
                return;
            }
            let retry = reservation.expect(case).record;
            let retry_plan = agent_task_lifecycle::load_plan(&retry.run_id).expect("retry plan");
            assert_eq!(
                retry_plan.tasks[0].workspace.root.as_deref(),
                Some(source.to_str().expect("UTF-8 source path"))
            );

            let intent = crate::agent_task_service::current_execution_intent(
                &test_lifecycle_store(),
                &retry,
            )
            .unwrap()
            .unwrap();
            let crate::agent_task_service::ExecutionStepMode::QueuedRun {
                retry_preparation: Some(_preparation),
            } = intent.mode
            else {
                panic!("Cook workspace recovery must commit complete execution preparation")
            };
            assert!(
                homeboy_test_support::git::GitFixture::new(&source)
                    .execute(&["rev-parse", "--is-inside-work-tree"])
                    .status
                    .success(),
                "{case}"
            );
        });
    }
}

#[test]
fn cook_transport_preparation_failure_is_durable_and_resumes_after_runner_recovery() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-runner-unavailable";
        let first_run_id = "cook-runner-unavailable-attempt-1";
        let mut options = batch_cook_options(
            cook_id,
            Arc::new(FlakyPreparationDispatcher {
                failures_remaining: AtomicUsize::new(1),
            }),
        );
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec!["fixture-provider".to_string()],

                ..Default::default()
            });
        options.identity.initial_run_id = first_run_id.to_string();
        options.retry_policy.max_attempts = 2;

        let failure = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("transport preparation failure is durably reported");
        assert_eq!(failure.exit_code, 1);
        assert_eq!(failure.value.status.as_str(), "pre_execution_failure");
        let blocked = agent_task_lifecycle::reconcile_status(cook_id)
            .expect("cook alias exposes the preflight-blocked attempt");
        assert_eq!(blocked.run_id, first_run_id);
        assert_eq!(
            blocked.state(),
            homeboy_lifecycle_contract::RunExecutionState::Failed
        );
        assert_eq!(
            blocked.runner_phase().failure()["retryable"],
            Value::Bool(true)
        );
        assert_eq!(blocked.provider_executions_consumed(), 0);

        let resumed = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("repaired runner resumes the immutable cook attempt");
        let resumed_record =
            agent_task_lifecycle::reconcile_status(cook_id).expect("resumed cook status");
        assert_eq!(
            resumed.value.status.as_str(),
            "in_flight",
            "resumed cook report: {:#?}\nresumed lifecycle: {:#?}",
            resumed.value,
            resumed_record
        );
        assert_eq!(
            agent_task_lifecycle::reconcile_status(cook_id)
                .expect("resumed cook alias")
                .runner_job_id(),
            Some("accepted-daemon-job")
        );
    });
}

#[test]
fn cook_dispatch_capacity_waits_without_terminalizing_the_attempt() {
    #[derive(Debug)]
    struct BusyOnce {
        probes: AtomicUsize,
        run_id: String,
    }
    impl AgentTaskCookAttemptDispatcher for BusyOnce {
        fn durable_recipe(&self) -> Result<Value> {
            Ok(serde_json::json!({"kind": "fixture"}))
        }

        fn prepare_for_cook(&self) -> Result<()> {
            if self.probes.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(Error::new(
                    homeboy_core::ErrorCode::ValidationInvalidArgument,
                    "Lab runner cannot accept jobs (capacity_reached)",
                    serde_json::json!({"runner_availability": {"reasons": ["capacity_reached"]}}),
                ));
            }
            let record = agent_task_lifecycle::exact_record(&self.run_id)?;
            assert_eq!(
                record.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            // The waiting driver is named so `recover` can take it over (#20094).
            assert_eq!(
                record
                    .admission_wait()
                    .and_then(|wait| wait.owner.as_ref())
                    .map(|owner| owner.pid),
                Some(std::process::id())
            );
            assert!(record.runner_phase().failure().is_null());
            Ok(())
        }

        fn pre_execution_failure_phase(&self) -> &'static str {
            "transport_dispatcher_prepare"
        }

        fn dispatch_attempt(
            &self,
            plan: AgentTaskPlan,
            run_id: &str,
            baseline: Option<&DerivedCookBaselineCapability>,
        ) -> Result<()> {
            FlakyPreparationDispatcher {
                failures_remaining: AtomicUsize::new(0),
            }
            .dispatch_attempt(plan, run_id, baseline)
        }
    }
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-dispatch-capacity";
        let dispatcher = Arc::new(BusyOnce {
            probes: AtomicUsize::new(0),
            run_id: format!("{cook_id}-run"),
        });
        let mut options = batch_cook_options(cook_id, dispatcher.clone());
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec!["fixture-provider".to_string()],
                ..Default::default()
            });
        let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let result = CookService::run(
            options,
            CookRuntime::production(Arc::new(UnusedExecutor), &recipes, &lifecycle),
        )
        .unwrap();
        assert_eq!(result.value.status.as_str(), "in_flight");
        assert_eq!(dispatcher.probes.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn cook_stops_when_task_pr_is_terminal_at_admission_or_dispatch() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let _path = homeboy_core::test_support::EnvVarGuard::set(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        );
        let response = home.path().join("task-pr.json");
        let _response = homeboy_core::test_support::EnvVarGuard::set("TASK_PR_RESPONSE", &response);
        homeboy_test_support::write_executable(
            &bin.join("gh"),
            "#!/bin/sh\n[ \"$1 $2 $3\" = 'pr view https://github.com/example/fixture/pull/42' ] || exit 1\ncat \"$TASK_PR_RESPONSE\"\n",
            0o755,
        ).unwrap();
        let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        for (id, initial, terminal, code, message) in [
            (
                "merged-at-admission",
                "MERGED",
                "MERGED",
                "pr_already_merged",
                "PR #42 merged at 2026-12-02T05:40:00Z; nothing to cook",
            ),
            (
                "merged-in-queue",
                "OPEN",
                "MERGED",
                "pr_already_merged",
                "PR #42 merged at 2026-12-02T05:40:00Z; nothing to cook",
            ),
            (
                "closed-in-queue",
                "OPEN",
                "CLOSED",
                "pr_closed",
                "PR #42 is closed; nothing to cook",
            ),
        ] {
            let set_state = |state| {
                std::fs::write(
                    &response,
                    serde_json::json!({
                        "number": 42, "state": state,
                        "mergedAt": (state == "MERGED").then_some("2026-12-02T05:40:00Z"),
                    })
                    .to_string(),
                )
                .unwrap();
            };
            set_state(initial);
            let observer = |event: &CookProgressEvent<'_>| {
                if event.phase == "provider_start" {
                    set_state(terminal);
                }
                Ok(())
            };
            let dispatcher = Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::new(AtomicUsize::new(0)),
            });
            let mut options = batch_cook_options(id, dispatcher.clone());
            options.identity.initial_plan.tasks[0].workspace.task_url =
                Some("https://github.com/example/fixture/pull/42".into());
            let run_id = options.identity.initial_run_id.clone();
            let result = CookService::run(
                options,
                CookRuntime::production_with_observer(
                    Arc::new(UnusedExecutor),
                    &recipes,
                    &lifecycle,
                    &observer,
                ),
            )
            .unwrap();
            assert_eq!(
                result.value.stop_reason.as_deref(),
                Some(message),
                "{id}: {:?}",
                result.value
            );
            let record = lifecycle.read_record(&run_id).unwrap();
            assert_eq!(record.runner_phase().failure()["error_code"], code);
            assert_eq!(result.value.status, CookStatus::Superseded, "{id}");
            assert_eq!(result.exit_code, 0, "{id}");
            let settled = crate::agent_task_service::cook_step::workflow_cook_outcome(id);
            assert!(
                matches!(&settled, homeboy_core::daemon::workflow_job::WorkflowRunOutcome::Settled { outcome, .. } if outcome == "succeeded"),
                "{id}: {settled:?}"
            );
            assert_eq!(dispatcher.dispatches.load(Ordering::SeqCst), 0);
            assert_eq!(record.provider_executions_consumed(), 0);
            assert!(record.runner_job_id().is_none());
        }
    });
}

#[test]
fn cook_pins_runtime_generation_before_preparing_transport() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let observed_pin = Arc::new(AtomicBool::new(false));
        let mut options = batch_cook_options(
            "cook-pin-ordering",
            Arc::new(PinOrderingDispatcher {
                observed_pin_during_preparation: Arc::clone(&observed_pin),
            }),
        );
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec!["fixture-provider".to_string()],

                ..Default::default()
            });
        options.identity.initial_run_id = "cook-pin-ordering-attempt-1".to_string();

        let result = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("cook accepts detached handoff");

        assert_eq!(result.value.status.as_str(), "in_flight");
        assert!(
            observed_pin.load(Ordering::SeqCst),
            "the authoritative cook generation pin must protect transport preparation"
        );
    });
}

#[test]
fn cook_ignores_untrusted_or_malformed_lab_runtime_recovery_metadata() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-untrusted-runtime-recovery";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(
            &options.identity.initial_plan,
            Some(&options.identity.initial_run_id),
        )
        .expect("persist current invocation");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            &options.identity.initial_run_id,
        )
        .expect("index current invocation");

        for metadata in [
            serde_json::json!({
                "phase": "lab_staging_controller",
                "details": {
                    "homeboy_handoff_identity": {
                        "recovery_command": "arbitrary command"
                    }
                }
            }),
            serde_json::json!({
                "phase": "lab_staging_controller",
                "details": {
                    "lab_handoff_runtime_recovery": {
                        "schema": "homeboy/agent-task-lab-runtime-recovery/v1",
                        "runner_id": "homeboy-lab",
                        "requested_build_identity": "homeboy 1.2.3+required"
                    }
                }
            }),
            serde_json::json!({
                "phase": "controller_admission",
                "details": {
                    "lab_handoff_runtime_recovery": {
                        "schema": "homeboy/agent-task-lab-runtime-recovery/v1",
                        "runner_id": "homeboy-lab",
                        "requested_build_identity": "homeboy 1.2.3+required",
                        "build_ref": "required"
                    }
                }
            }),
        ] {
            agent_task_lifecycle::rewrite_record_for_test(
                &options.identity.initial_run_id,
                |record| {
                    record.runner_phase_for_test().pre_execution_failure = Some(metadata.clone());
                },
            )
            .expect("persist adversarial metadata");
            let report = ambient_cook_report(CookReportInput {
                cook_id: cook_id.to_string(),
                status: CookStatus::PreExecutionFailure,
                disposition: CookDisposition::Terminal,
                attempts: Vec::new(),
                finalization: None,
                stop_reason: None,
                exit_code: 1,
                invocation_latest_run_id: Some(&options.identity.initial_run_id),
            });
            assert!(report
                .value
                .failure_context
                .expect("failure context")
                .legal_actions
                .iter()
                .all(|action| action.action != "refresh_lab_runtime"));
        }
    });
}

/// #17801: store locks and transient substrate refusals before provider start
/// wait and replace the run without consuming the transport or provider budget;
/// a non-transient failure still gets exactly one replacement.
#[test]
fn transient_pre_provider_failures_do_not_consume_the_retry_budget() {
    let busy = || {
        Error::new(
            homeboy_core::ErrorCode::ObservationStoreBusy,
            "busy",
            Value::Null,
        )
    };
    let locked = || {
        Error::internal_io(
            "writer contention budget exhausted: database is locked",
            None,
        )
    };
    let substrate = || {
        Error::new(
            homeboy_core::ErrorCode::ValidationInvalidArgument,
            "runner pressure",
            serde_json::json!({ "readiness_reasons": ["pressure"] }),
        )
    };
    let hard = || {
        Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            "runner rejected the job",
            Value::Null,
        )
        .with_retryable(true)
    };
    let cases: Vec<(&str, Vec<Error>, &str, usize)> = vec![
        (
            "cook-transient-infra",
            vec![busy(), locked(), substrate()],
            "in_flight",
            4,
        ),
        (
            "cook-hard-transport",
            vec![hard(), hard()],
            "pre_execution_failure",
            2,
        ),
    ];
    for (cook_id, failures, status, dispatches) in cases {
        homeboy_core::test_support::with_isolated_home(|_| {
            let dispatcher = Arc::new(TransientThenAcceptedDispatcher {
                failures: Mutex::new(failures),
                dispatched_run_ids: Mutex::default(),
            });
            let mut options = batch_cook_options(cook_id, dispatcher.clone());
            options.provider_transport.provider_invocation =
                Some(homeboy_core::command_invocation::CommandInvocation {
                    argv: vec!["fixture-provider".to_string()],
                    ..Default::default()
                });
            options.identity.initial_run_id = format!("{cook_id}-attempt-1");
            options.retry_policy.max_attempts = 1;

            let report = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
                .expect("cook reports");

            assert_eq!(
                report.value.status.as_str(),
                status,
                "{cook_id}: {:#?}",
                report.value
            );
            let run_ids = dispatcher
                .dispatched_run_ids
                .lock()
                .expect("run ids")
                .clone();
            assert_eq!(run_ids.len(), dispatches, "{cook_id}: {run_ids:?}");
            let base = format!("{cook_id}-attempt-1");
            let expected = std::iter::once(base.clone())
                .chain((1..dispatches).map(|n| match n {
                    1 => format!("{base}-transport-retry"),
                    n => format!("{base}-transport-retry-{n}"),
                }))
                .collect::<Vec<_>>();
            assert_eq!(run_ids, expected);
            assert!(report
                .value
                .attempts
                .iter()
                .all(|attempt| attempt.attempt == 1));
        });
    }
}

/// #18454: one table over the Cook transport-retry decision, with the error
/// values each source really produces. Every row also drives a real Cook
/// whose dispatcher fails once with that error: only lost runner mechanics
/// and transport get a `-transport-retry` run; caller input and a resource
/// guard stop end the attempt on its first dispatch.
#[test]
fn pre_provider_retry_replaces_only_runner_side_losses() {
    let guard_violation = serde_json::json!({
        "reason": "process_count_limit_exceeded",
        "message": "runner job exceeded its process limit",
        "rss_bytes": 1_073_741_824_u64,
        "rss_limit_bytes": 17_179_869_184_u64,
        "process_count": 4096,
        "process_count_limit": 1024,
    });
    // homeboy-lab-runner `validate_terminal_result`: a settled job whose
    // daemon lease died (#18432).
    let dead_lease = Error::new(
        homeboy_core::ErrorCode::RunnerJobLost,
        "runner job `j` failed on direct-daemon without a result: daemon lease owner process was not running",
        serde_json::json!({ "job_id": "j", "stale_reason": "dead_daemon_lease" }),
    )
    .with_retryable(true);
    // homeboy-lab-runner `no_current_daemon_session_error`: a replaced daemon.
    let replaced_daemon = Error::new(
        homeboy_core::ErrorCode::RunnerControllerDisconnected,
        "runner `lab` has no current daemon session; run `homeboy runner connect lab` first",
        serde_json::json!({ "field": "runner", "id": "lab" }),
    )
    .with_retryable(true);
    // homeboy-lab-runner `unavailable_daemon_admission_error`: tunnel loss.
    let tunnel_loss = Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        "runner `lab` has no healthy daemon admission session; reconnect it before retrying the Lab handoff",
        serde_json::json!({ "runner_id": "lab", "phase": "lab_handoff" }),
    )
    .with_retryable(true);
    // Controller-to-runner pipe broke mid-handoff.
    let broken_pipe = Error::internal_io(
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken pipe").to_string(),
        Some("Lab handoff".to_string()),
    )
    .with_retryable(true);
    // A deterministic refusal must stay stopped even if a source marks it
    // retryable: a fresh connection cannot fix caller input.
    let retryable_validation =
        Error::validation_invalid_argument("runner", "runner rejected the job", None, None)
            .with_retryable(true);
    let validation = Error::validation_invalid_argument(
        "workspace",
        "Cook workspace path is not a git checkout",
        None,
        None,
    );
    // A runner-reported failure carrying its resource-guard verdict (#18441).
    let mut guard_stop = Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        "runner job exited 137",
        serde_json::json!({ "exit_code": 137, "metrics": { "guard_violation": guard_violation } }),
    )
    .with_retryable(true);
    guard_stop.details["runner_id"] = serde_json::json!("lab");
    let store_busy = Error::new(
        homeboy_core::ErrorCode::ObservationStoreBusy,
        "busy",
        Value::Null,
    );
    let count_drift = Error::new(
        homeboy_core::ErrorCode::InternalUnexpected,
        "runner admission snapshot counts disagree",
        serde_json::json!({
            "transient": true, "observation_unavailable": true,
            "substrate_waited_seconds": 1800,
        }),
    )
    .with_retryable(true);
    let expired_admission = Error::new(
        homeboy_core::ErrorCode::RunnerLabUnavailable,
        "Lab admission wait expired: runner is at capacity",
        serde_json::json!({
            "lab_admission_wait_exhausted": true,
            "execution_step_disposition": "runner_ineligible",
            "substrate_waited_seconds": 1800,
        }),
    )
    .with_retryable(true);
    let stale_reason = "attached_exec_owner_abandoned: client heartbeat expired";
    let cancelled_hydration = Error::new(
        homeboy_core::ErrorCode::RunnerJobCancelled,
        format!("Lab workspace dependency hydration runner job `j` was cancelled: {stale_reason}"),
        serde_json::json!({
            "field": "runner_job_cancelled", "job_id": "j", "stale_reason": stale_reason,
        }),
    )
    .with_retryable(true);
    let cases = [
        (
            "cancelled-hydration",
            cancelled_hydration,
            PreProviderRetry::Replace,
        ),
        ("count-drift", count_drift, PreProviderRetry::Wait),
        (
            "expired-admission",
            expired_admission,
            PreProviderRetry::Stop,
        ),
        ("dead-lease", dead_lease, PreProviderRetry::Replace),
        (
            "replaced-daemon",
            replaced_daemon,
            PreProviderRetry::Replace,
        ),
        ("tunnel-loss", tunnel_loss, PreProviderRetry::Replace),
        ("broken-pipe", broken_pipe, PreProviderRetry::Replace),
        ("store-busy", store_busy, PreProviderRetry::Wait),
        (
            "retryable-validation",
            retryable_validation,
            PreProviderRetry::Stop,
        ),
        ("validation", validation, PreProviderRetry::Stop),
        ("guard-stop", guard_stop, PreProviderRetry::Stop),
    ];
    for (name, error, expected) in cases {
        assert_eq!(
            pre_provider_retry(&error, &pre_execution_failure_details(None, &error)),
            expected,
            "{name}"
        );
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = format!("cook-retry-class-{name}");
            let dispatcher = Arc::new(TransientThenAcceptedDispatcher {
                failures: Mutex::new(vec![error]),
                dispatched_run_ids: Mutex::default(),
            });
            let mut options = batch_cook_options(&cook_id, dispatcher.clone());
            options.provider_transport.provider_invocation =
                Some(homeboy_core::command_invocation::CommandInvocation {
                    argv: vec!["fixture-provider".to_string()],
                    ..Default::default()
                });
            options.identity.initial_run_id = format!("{cook_id}-attempt-1");
            options.retry_policy.max_attempts = 1;

            let report = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
                .expect("cook reports");

            let base = format!("{cook_id}-attempt-1");
            let run_ids = dispatcher.dispatched_run_ids.lock().unwrap().clone();
            if name == "count-drift" {
                // A transient refusal that outlasted its in-process substrate
                // wait returns to resource admission (#20379).
                assert_eq!(report.value.status.as_str(), "queued");
                assert_eq!(run_ids, vec![base.clone()]);
                let record = agent_task_lifecycle::exact_record(&base).unwrap();
                assert!(record.runner_phase().failure().is_null());
                return;
            }
            if name == "cancelled-hydration" {
                let record = agent_task_lifecycle::exact_record(&base).unwrap();
                assert!(durable_transient_pre_execution_failure(&record));
                let resource = crate::orchestration::project_record(&record, None, None).unwrap();
                assert_eq!(resource.phase.as_deref(), Some("pre_execution_failure"));
                let blocker = resource.blocker.expect("hydration cancellation blocker");
                assert_eq!(blocker.code.as_deref(), Some("runner.job_cancelled"));
                assert!(blocker.message.contains(stale_reason));
                assert!(!blocker.message.contains("exited"));
            }
            if name == "expired-admission" {
                assert_eq!(
                    report.value.stop_reason.as_deref(),
                    Some(
                        "Stopped before the agent started: Lab admission wait expired: runner is at capacity. Inspect the failure with `homeboy agent-task diagnose cook-retry-class-expired-admission`."
                    )
                );
                let record = agent_task_lifecycle::exact_record(&base).unwrap();
                assert_eq!(record.provider_executions_consumed(), 0);
                assert!(!durable_transient_pre_execution_failure(&record));
                assert!(!cook_run_record_needs_execution(&record));
            }
            if expected == PreProviderRetry::Stop {
                assert_eq!(
                    report.value.status.as_str(),
                    "pre_execution_failure",
                    "{name}"
                );
                assert_eq!(run_ids, vec![base.clone()], "{name}");
                assert!(
                    agent_task_lifecycle::exact_record(&format!("{base}-transport-retry")).is_err(),
                    "{name}: no transport-retry run"
                );
            } else {
                assert_eq!(report.value.status.as_str(), "in_flight", "{name}");
                assert_eq!(
                    run_ids,
                    vec![base.clone(), format!("{base}-transport-retry")],
                    "{name}"
                );
            }
        });
    }
}

/// #19858: a Lab runner still at capacity when Cook dispatch reaches it is a
/// wait, not `invalid_input`. Even after the handoff spent its admission wait,
/// the zero-execution attempt returns to resource admission instead of
/// terminalizing, and spends no provider or recovery budget. A daemon
/// reservation hold clears on its own the same way (#20379).
#[test]
fn cook_spine_returns_dispatch_capacity_and_reservation_holds_to_resource_admission() {
    // The shape `lab_runner_availability_error` produced in
    // `transport_dispatcher_prepare` after an admission wait.
    let availability_refusal = |reasons: Value| {
        Error::new(
            homeboy_core::ErrorCode::ValidationInvalidArgument,
            "Invalid argument 'runner': Lab offload selected runner `fixture-lab` for `agent-task cook`, but that runner cannot accept jobs",
            serde_json::json!({
                "field": "runner",
                "runner_availability": { "reasons": reasons },
                "substrate_waited_seconds": 1800,
            }),
        )
    };
    // The runner daemon's reservation hold on admission.
    let mut reservation_hold =
        homeboy_core::runner_pressure::RunnerPressure::default().admission_refusal();
    reservation_hold.details["reservation_id"] = serde_json::json!("hold-1");
    reservation_hold.details["admission_reason"] = serde_json::json!("reservation:hold-1");
    reservation_hold.details["substrate_waited_seconds"] = serde_json::json!(1800);
    for (name, refusal) in [
        (
            "capacity",
            availability_refusal(serde_json::json!(["capacity_reached"])),
        ),
        (
            "pressure",
            availability_refusal(serde_json::json!(["capacity_reached", "pressure"])),
        ),
        ("reservation", reservation_hold),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = format!("cook-dispatch-capacity-{name}");
            let dispatcher = Arc::new(TransientThenAcceptedDispatcher {
                failures: Mutex::new(vec![refusal]),
                dispatched_run_ids: Mutex::default(),
            });
            let mut options = batch_cook_options(&cook_id, dispatcher.clone());
            options.provider_transport.provider_invocation =
                Some(homeboy_core::command_invocation::CommandInvocation {
                    argv: vec!["fixture-provider".to_string()],
                    ..Default::default()
                });
            options.identity.initial_run_id = format!("{cook_id}-attempt-1");
            options.retry_policy.max_attempts = 1;

            let report = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
                .expect("cook reports");

            assert_eq!(report.value.status.as_str(), "queued", "{name}");
            assert_ne!(
                report.value.terminal_failure_classification.as_deref(),
                Some("invalid_input"),
                "{name}"
            );
            let record = agent_task_lifecycle::exact_record(&format!("{cook_id}-attempt-1"))
                .expect("durable attempt");
            assert_eq!(record.state(), RunExecutionState::Queued, "{name}");
            assert!(record.runner_phase().failure().is_null(), "{name}");
            assert_eq!(record.provider_executions_consumed(), 0, "{name}");
            let scheduling = &serde_json::to_value(record.execution_scheduling()).unwrap();
            assert_eq!(scheduling["recovery_failures"], 0, "{name}");
            assert!(scheduling["current_intent_id"].is_string(), "{name}");
        });
    }
}

/// Regression for #15815: a first-attempt Cook with a dirty candidate gets a
/// controller-owned baseline worktree that is handed to a detached dispatcher.
/// Lab staging reads it after `dispatch_attempt` returns, so the baseline must
/// still exist after the dispatch scope ends (the retry path got the same fix
/// in #15379).
#[test]
fn first_attempt_initial_baseline_outlives_detached_dispatch() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("temporary repository root");
        let primary = temp.path().join("primary");
        let source = temp.path().join("source");
        std::fs::create_dir(&primary).expect("create primary repository");
        let git = |path: &Path, args: &[&str]| homeboy_test_support::git::output(path, args);
        git(&primary, &["init", "--initial-branch=main"]);
        git(&primary, &["config", "user.email", "agent@example.test"]);
        git(&primary, &["config", "user.name", "Agent"]);
        std::fs::write(primary.join("fixture.txt"), "base\n").expect("write base fixture");
        git(&primary, &["add", "fixture.txt"]);
        git(&primary, &["commit", "-m", "base"]);
        git(
            &primary,
            &[
                "remote",
                "add",
                "origin",
                primary.to_str().expect("UTF-8 primary path"),
            ],
        );
        git(
            &primary,
            &["fetch", "origin", "main:refs/remotes/origin/main"],
        );
        git(
            &primary,
            &[
                "worktree",
                "add",
                "--detach",
                source.to_str().expect("UTF-8 source path"),
                "HEAD",
            ],
        );
        std::fs::write(source.join("fixture.txt"), "candidate\n").expect("write candidate fixture");

        let roots = Arc::new(Mutex::new(Vec::new()));
        let mut options = batch_cook_options(
            "cook-initial-baseline-lifetime",
            Arc::new(BaselineCapturingDetachedDispatcher {
                roots: Arc::clone(&roots),
            }),
        );
        options.identity.initial_run_id = "cook-initial-baseline-lifetime-attempt-1".to_string();
        options.workspace.to_worktree = source.display().to_string();
        options.workspace.source_worktree_path = Some(source.clone());
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec!["fixture-provider".to_string()],
                ..Default::default()
            });
        options.identity.initial_plan.tasks[0].workspace.root = Some(source.display().to_string());
        WorkspaceEvidence::Identity.set(
            &mut options.identity.initial_plan.tasks[0].metadata,
            crate::agent_task_workspace_identity::attest_workspace(&source)
                .expect("attest admitted source workspace"),
        );

        let _ = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)));

        let roots = roots.lock().expect("captured roots");
        let baseline = roots
            .first()
            .expect("detached dispatch received a workspace root");
        assert!(
            std::path::Path::new(baseline).join("fixture.txt").exists(),
            "the dispatched baseline must survive dispatch_attempt returning: {baseline}"
        );
    });
}

#[test]
fn explicit_local_continuation_replaces_exhausted_auto_lab_transport_without_replaying_lab() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let config_root = homeboy_core::paths::homeboy().expect("resolve isolated config root");
        std::fs::create_dir_all(&config_root).expect("create isolated config root");
        std::fs::write(
            config_root.join("homeboy.json"),
            r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
        )
        .expect("disable host-capacity admission for local continuation");
        let (_checkout_guard, checkout) =
            homeboy_core::test_support::shared_committed_git_repo_fixture(
                "local-placement-override",
            );
        homeboy_core::test_support::run_git_fixture_command(
            &checkout,
            &[
                "remote",
                "add",
                "origin",
                checkout.to_str().expect("checkout path"),
            ],
        );
        homeboy_core::test_support::run_git_fixture_command(
            &checkout,
            &["fetch", "origin", "main"],
        );
        let worktree_parent = tempfile::tempdir().expect("create worktree parent");
        let worktree = worktree_parent.path().join("candidate");
        homeboy_core::test_support::run_git_fixture_command(
            &checkout,
            &[
                "worktree",
                "add",
                "-b",
                "local-placement-override",
                worktree.to_str().expect("worktree path"),
            ],
        );
        let lab_dispatches = Arc::new(AtomicUsize::new(0));
        let local_starts = Arc::new(AtomicUsize::new(0));
        let cook_id = "cook-local-placement-override";
        let mut options = batch_cook_options(
            cook_id,
            Arc::new(RetryableTransportFailingAttemptDispatcher {
                dispatches: Arc::clone(&lab_dispatches),
                runner_jobs_created: Arc::new(AtomicUsize::new(0)),
            }),
        );
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec!["fixture-provider".to_string()],

                ..Default::default()
            });
        options.identity.initial_run_id = format!("{cook_id}-attempt-1");
        options.workspace.to_worktree = "fixture@local-placement-override".to_string();
        options.workspace.source_worktree_path = Some(worktree.clone());
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(worktree.display().to_string());
        options.identity.initial_plan.tasks[0].workspace.kind =
            Some("homeboy-worktree".to_string());
        options.identity.initial_plan.tasks[0]
            .workspace
            .materialization = serde_json::json!({
            "kind": "homeboy-worktree",
            "id": options.workspace.to_worktree,
            "root": worktree,
            "branch": "local-placement-override",
        });
        homeboy_core::worktree::adopt(homeboy_core::worktree::WorktreeAdoptOptions {
            handle: options.workspace.to_worktree.clone(),
            path: worktree.display().to_string(),
            kind: Some("test-fixture".to_string()),
            provenance: None,
        })
        .expect("register original Cook worktree");
        let prior = homeboy_lab_contract::ExecutionPlacementDecision::new(
            "fixture-policy",
            "v1",
            homeboy_lab_contract::ExecutionPlacementIdentity {
                repository: "fixture".to_string(),
                workspace: "fixture-worktree".to_string(),
                task: "provider".to_string(),
                candidate: Some("candidate-a".to_string()),
                base: Some("base-a".to_string()),
            },
            homeboy_lab_contract::Placement::Auto,
            homeboy_lab_contract::ExecutionPlacementRequirement::Either,
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
            Some(homeboy_lab_contract::ExecutionPlacementRunnerSelection {
                runner_id: "fixture-lab".to_string(),
                source: homeboy_lab_contract::RunnerSelectionSource::Policy,
            }),
            homeboy_lab_contract::ExecutionPlacementFallback {
                local_allowed: true,
                reason: Some("fixture policy allows local recovery".to_string()),
            },
            homeboy_lab_contract::ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        );

        let exhausted = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("exhaust the bounded Lab transport retry");
        assert_eq!(exhausted.value.status.as_str(), "pre_execution_failure");
        assert_eq!(
            exhausted.value.terminal_failure_classification.as_deref(),
            Some("cook.admission_exhausted")
        );
        let reason = exhausted.value.stop_reason.as_deref().unwrap();
        assert!(reason.contains("no transport retries remain"), "{reason}");
        assert!(
            reason.contains(&format!("homeboy agent-task recover {cook_id}")),
            "{reason}"
        );
        assert_eq!(lab_dispatches.load(Ordering::SeqCst), 2);
        let exhausted_run_id = exhausted
            .value
            .latest_run_id
            .expect("exhausted transport attempt is durable");
        // The fixture Lab route records its auto Lab decision on the attempt.
        assert!(test_lifecycle_store()
            .adopt_execution_placement(
                &exhausted_run_id,
                &prior,
                agent_task_lifecycle::ExecutionPlacementSource::Route,
            )
            .expect("route the exhausted attempt"));
        let recipe_before = super::super::load_recipe(cook_id).expect("durable recipe");

        let local = homeboy_lab_contract::ExecutionPlacementDecision::new(
            prior.policy_id.clone(),
            prior.policy_revision.clone(),
            prior.identity.clone(),
            homeboy_lab_contract::Placement::Local,
            homeboy_lab_contract::ExecutionPlacementRequirement::Either,
            homeboy_lab_contract::EffectiveExecutionPlacement::Local,
            None,
            homeboy_lab_contract::ExecutionPlacementFallback {
                local_allowed: false,
                reason: None,
            },
            homeboy_lab_contract::ExecutionPlacementOverrideAuthorization {
                authorized: true,
                authority: Some("operator --placement local".to_string()),
            },
        );
        agent_task_lifecycle::transition_execution_placement_for_continuation_in_store(
            &test_lifecycle_store(),
            &exhausted_run_id,
            local.clone(),
        )
        .expect("authorize local continuation after auto Lab preacceptance failure");

        options.identity.initial_run_id = exhausted_run_id.clone();
        options.identity.initial_plan =
            agent_task_lifecycle::load_controller_plan(&exhausted_run_id)
                .expect("load transitioned plan");
        options.provider_transport.attempt_dispatcher = None;
        let continued = run_cook(CookContext::new(
            options,
            Arc::new(RecordingImmediateSuccessExecutor {
                starts: Arc::clone(&local_starts),
            }),
        ))
        .expect("local continuation starts provider work");

        assert_eq!(
            lab_dispatches.load(Ordering::SeqCst),
            2,
            "no Lab connection after override"
        );
        assert_eq!(
            local_starts.load(Ordering::SeqCst),
            1,
            "one local provider start: {continued:#?}"
        );
        assert_eq!(continued.value.cook_id, cook_id);
        let recipe_after =
            super::super::load_recipe(cook_id).expect("durable recipe after override");
        assert_eq!(
            recipe_after.promotion_transport,
            recipe_before.promotion_transport
        );
        assert_eq!(recipe_after.gate_policy, recipe_before.gate_policy);
        assert_eq!(recipe_after.retry_budget, recipe_before.retry_budget);
        assert_eq!(recipe_after.finalization, recipe_before.finalization);
        assert_eq!(
            recipe_after.attempts[0].plan.tasks[0].instructions,
            recipe_before.attempts[0].plan.tasks[0].instructions
        );
        let transitioned =
            agent_task_lifecycle::reconcile_status(&exhausted_run_id).expect("transition evidence");
        assert_eq!(transitioned.execution_placement_decision(), Some(&local));
        assert_eq!(local.identity.candidate.as_deref(), Some("candidate-a"));
        assert_eq!(
            transitioned
                .execution_placement_transition()
                .map(|transition| &transition.replacement_decision_id),
            Some(&local.decision_id)
        );
    });
}

#[test]
fn terminal_report_classifies_real_incomplete_and_abnormal_provider_aggregates() {
    for (name, fixture, expected) in [
        (
            "incomplete",
            include_str!("cook_tests/fixtures/incomplete_no_patch.json"),
            "no_candidate",
        ),
        (
            "abnormal",
            include_str!("cook_tests/fixtures/abnormal_provider_exit.json"),
            "provider_failure",
        ),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = format!("cook-17446-{name}");
            let run_id = format!("{cook_id}-attempt-1");
            let mut options =
                batch_cook_options(&cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
            options.identity.initial_run_id = run_id.clone();
            options.retry_policy.max_attempts = 1;
            persist_initial_recipe(&options).unwrap();
            agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
                .unwrap();
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                &cook_id,
                1,
                &run_id,
            )
            .unwrap();
            let mut aggregate: crate::agent_task_schedule::AgentTaskAggregate =
                serde_json::from_str(fixture).unwrap();
            // Rebind only identity; retain the real provider result and diagnostics.
            aggregate.plan_id = options.identity.initial_plan.plan_id.clone();
            aggregate.outcomes[0].task_id = options.identity.initial_plan.tasks[0].task_id.clone();
            let reason = aggregate.outcomes[0].outputs["review_form"]["incomplete_reason"]
                .as_str()
                .map(str::to_string);
            agent_task_lifecycle::record_run_aggregate(
                &run_id,
                &options.identity.initial_plan,
                &aggregate,
            )
            .unwrap();
            let report = run_cook(CookContext::new(options, Arc::new(UnusedExecutor))).unwrap();
            assert_eq!(report.value.status.as_str(), expected, "{name}");
            assert_eq!(report.exit_code, 1, "{name}");
            if expected == "no_candidate" {
                assert_eq!(
                    report.value.terminal_phase.as_deref(),
                    Some("candidate_selection")
                );
                assert_eq!(
                    report.value.terminal_failure_classification.as_deref(),
                    Some("no_candidate")
                );
                assert_eq!(report.value.stop_reason, reason);
                let record = agent_task_lifecycle::exact_record(&run_id).unwrap();
                assert_eq!(
                    serde_json::to_value(record.terminal_outcome()).unwrap(),
                    serde_json::json!({"kind": "infrastructure", "error_code": "terminal_without_delivery"})
                );
            }
        });
    }
}

#[test]
fn cook_returns_after_accepted_detached_attempt_without_waiting_for_daemon_completion() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let run_id = "cook-detached-attempt-1";
        let plan = AgentTaskPlan::new(
            "cook-detached",
            vec![AgentTaskRequest {
                schema: crate::agent_task::AGENT_TASK_REQUEST_SCHEMA.to_string(),
                task_id: "provider".to_string(),
                group_key: None,
                parent_plan_id: None,
                executor: AgentTaskExecutor {
                    backend: "fixture".to_string(),
                    selector: None,
                    runtime_selection: None,
                    required_capabilities: Vec::new(),
                    secret_env: Vec::new(),
                    model: None,
                    config: Value::Null,
                },
                instructions: "complete the task".to_string(),
                inputs: Value::Null,
                source_refs: Vec::new(),
                workspace: AgentTaskWorkspace::default(),
                component_contracts: Vec::new(),
                policy: AgentTaskPolicy::default(),
                limits: AgentTaskLimits::default(),
                expected_artifacts: Vec::new(),
                artifact_declarations: Vec::new(),
                output_declarations: Vec::new(),
                runtime_tools: Vec::new(),
                metadata: Value::Null,
                provider_readiness_routing: None,
                cook_baseline: None,
            }],
        );
        let result = run_cook(CookContext::new(
            CookRequest {
                identity: CookIdentity {
                    cook_id: "cook-detached".to_string(),
                    initial_run_id: run_id.to_string(),
                    initial_plan: plan,
                },
                workspace: CookWorkspace {
                    to_worktree: "fixture@detached".to_string(),
                    source_worktree_path: None,
                    // This test covers handoff only; an explicit transport
                    // intentionally bypasses native-worktree preflight.
                    task_base_sha: None,
                    source_refs: Vec::new(),
                },
                provider_transport: CookProviderTransport {
                    provider_invocation: Some(
                        homeboy_core::command_invocation::CommandInvocation {
                            argv: vec!["fixture-promotion-provider".to_string()],
                            ..Default::default()
                        },
                    ),
                    attempt_dispatcher: Some(Arc::new(AcceptedDetachedAttemptDispatcher)),
                },
                retry_policy: CookRetryPolicy { max_attempts: 1 },
                finalization: CookFinalization {
                    publish_mode: Default::default(),
                    publish_incomplete_draft: false,
                    no_finalize: true,
                    draft_pr: false,
                    base: "main".to_string(),
                    head: None,
                    title: "fix(cook): detached cook".to_string(),
                    commit_message: "test".to_string(),
                    protected_branches: Vec::new(),
                },

                gates: VerifyGateOptions::default(),
                harvest_context: Default::default(),
            },
            Arc::new(UnusedExecutor),
        ))
        .expect("accepted detached cook returns");

        assert_eq!(result.exit_code, 0);
        assert_eq!(result.value.status.as_str(), "in_flight");
        assert_eq!(result.value.attempts.len(), 1);
        assert_eq!(result.value.attempts[0].run_id, run_id);
        let record =
            agent_task_lifecycle::reconcile_status(run_id).expect("detached attempt record");
        assert_eq!(
            record.state(),
            homeboy_lifecycle_contract::RunExecutionState::Running
        );
        assert_eq!(record.runner_id(), Some("fixture-lab"));
        assert_eq!(record.runner_job_id(), Some("accepted-daemon-job"));
    });
}

#[test]
fn orphaned_recipe_materializes_once_and_replays_from_durable_inputs() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-orphan-recovery";
        let run_id = "cook-orphan-recovery-attempt-1";
        let dispatches = Arc::new(AtomicUsize::new(0));
        let mut options = batch_cook_options(
            cook_id,
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::clone(&dispatches),
            }),
        );
        options.identity.initial_run_id = run_id.to_string();
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec!["fixture-provider".to_string()],

                ..Default::default()
            });

        // Simulate interruption after the immutable recipe commit and before
        // the dispatcher creates the first run record.
        super::super::persist_initial_recipe(&options).expect("persist orphaned recipe");
        assert!(!agent_task_lifecycle::run_record_exists(run_id).expect("check orphan"));

        let recovered = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("recover orphan");
        assert_eq!(recovered.value.status.as_str(), "in_flight");
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
        let record =
            agent_task_lifecycle::reconcile_status(run_id).expect("materialized run record");
        assert_eq!(record.runner_job_id(), Some("recording-daemon-job"));

        let replayed = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("idempotent replay");
        assert_eq!(replayed.value.status.as_str(), "in_flight");
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
        let replayed_record = agent_task_lifecycle::reconcile_status(run_id).unwrap();
        assert_eq!(replayed_record.run_id, record.run_id);
        assert_eq!(replayed_record.state(), record.state());
        assert_eq!(replayed_record.runner_id(), record.runner_id());
        assert_eq!(replayed_record.runner_job_id(), record.runner_job_id());

        let mut changed = options;
        changed.finalization.title = "changed immutable finalization title".to_string();
        let replayed = run_cook(CookContext::new(changed, Arc::new(UnusedExecutor)))
            .expect("durable recipe remains authoritative");
        assert_eq!(replayed.value.status.as_str(), "in_flight");
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    });
}

/// Green adopted candidate whose source attempt emitted no review form, so
/// adoption dispatches a review-form-only follow-up to `review_executor`.
struct AdoptedMissingFormFixture {
    result: Result<AgentTaskRunResult<AgentTaskCookReport>>,
    backend: CaptureBackend,
    candidate: String,
}

#[test]
fn cook_promotion_lists_remediation_out_of_scope_changes_in_dossier_and_pr_body() {
    for (cook_id, scope, expected) in [
        (
            "cook-17651-out-of-scope",
            &["conflict.rs"][..],
            vec!["lib.rs".to_string()],
        ),
        ("cook-17651-in-scope", &["lib.rs"][..], Vec::new()),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().expect("temporary repositories");
            let fixture = adopt_green_candidate_missing_review_form_with_scope(
                temp.path(),
                cook_id,
                Arc::new(ReviewFormOnlyExecutor),
                "fix(cook): batch cook",
                Some(scope),
            );
            let result = fixture.result.expect("remediated candidate publishes");
            assert_eq!(
                result.value.status.as_str(),
                "draft_published",
                "{:?}",
                result.value
            );
            let finalization = result.value.finalization.as_ref().unwrap();
            assert_eq!(
                finalization["review_dossier"]["out_of_scope_changes"],
                if expected.is_empty() {
                    Value::Null
                } else {
                    serde_json::json!(expected)
                },
                "{finalization:#}"
            );
            let body = &fixture.backend.body;
            assert_eq!(
                body.contains("## Out-of-scope changes\n"),
                !expected.is_empty(),
                "{body}"
            );
            for file in &expected {
                assert!(body.contains(&format!("- `{file}`")), "{body}");
            }
        });
    }
}

#[test]
fn adoption_resolves_durable_attempts() {
    for (case, existing, repeated, cancelled) in [
        ("orphan", false, false, false),
        ("queued", true, false, false),
        ("cancelled", true, false, true),
        ("equivalent", true, true, false),
    ] {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let recipes = CookRecipeStore::new(context.path_roots());
        let lifecycle = AgentTaskLifecycleStore::new(context.path_roots());
        let mut options = batch_cook_options(case, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{case}-1");
        recipes.persist_initial_recipe(&options).unwrap();
        let run_id = &options.identity.initial_run_id;
        if existing {
            lifecycle
                .submit_plan_with_runtime_admission(&options.identity.initial_plan, run_id, |_| {
                    Ok(serde_json::json!({}))
                })
                .unwrap();
            agent_task_lifecycle::record_cook_attempt_in_store(&lifecycle, case, 1, run_id)
                .unwrap();
            if cancelled {
                agent_task_lifecycle::cancel_run_in_store(
                    &lifecycle,
                    run_id,
                    Some("fixture cancellation"),
                )
                .unwrap();
            }
        }
        if repeated {
            recipes
                .record_recipe_attempt(
                    case,
                    2,
                    &format!("{case}-2"),
                    &options.identity.initial_plan,
                )
                .unwrap();
        }
        for (id_case, id) in [("cook", case), ("run", run_id.as_str())] {
            let (record, recipe) =
                resolve_adoption_target_with_attempt_in_stores(&recipes, &lifecycle, id, None)
                    .expect(case);
            assert_eq!(recipe.cook_id, case, "{case}/{id_case}");
            assert_eq!(record.run_id, *run_id, "{case}/{id_case}");
            if existing {
                assert_eq!(
                    record.state(),
                    if cancelled {
                        RunExecutionState::Cancelled
                    } else {
                        RunExecutionState::Queued
                    },
                    "{case}/{id_case}"
                );
            }
        }
    }
}

#[test]
fn adoption_by_cook_id_selects_the_latest_substantive_candidate_not_a_newer_empty_attempt() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("candidate artifacts");
        let cook_id = "cook-adopt-substantive-attempt";
        let first_run_id = "cook-adopt-substantive-attempt-1";
        let second_run_id = "cook-adopt-substantive-attempt-2";
        let third_run_id = "cook-adopt-substantive-attempt-3";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = first_run_id.to_string();
        super::super::persist_initial_recipe(&options).expect("persist recipe");
        super::super::record_recipe_attempt(
            cook_id,
            2,
            second_run_id,
            &options.identity.initial_plan,
        )
        .expect("persist second recipe attempt");
        super::super::record_recipe_attempt(
            cook_id,
            3,
            third_run_id,
            &options.identity.initial_plan,
        )
        .expect("persist third recipe attempt");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(first_run_id))
            .expect("persist first lifecycle record");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(second_run_id))
            .expect("persist second lifecycle record");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(third_run_id))
            .expect("persist third lifecycle record");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            first_run_id,
        )
        .expect("index first attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            2,
            second_run_id,
        )
        .expect("index substantive attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            3,
            third_run_id,
        )
        .expect("index unavailable later attempt");
        seed_substantive_candidate_aggregate(
            second_run_id,
            &options.identity.initial_plan,
            &temp.path().join("second.patch"),
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        seed_substantive_candidate_aggregate(
            third_run_id,
            &options.identity.initial_plan,
            &temp.path().join("third.patch"),
            "this is deliberately nonempty but not a unified diff\n",
        );

        let selection = agent_task_lifecycle::select_cook_candidate(cook_id)
            .expect("select persisted candidate");
        assert_eq!(selection.run_id, second_run_id);
        assert_eq!(selection.reason, "latest_substantive_candidate_pointer");
        assert!(selection.skipped_newer_run_ids.is_empty());
        assert_eq!(selection.latest_attempt_run_id, third_run_id);

        let (record, _) = resolve_adoption_target(cook_id).expect("adoption follows selection");
        assert_eq!(record.run_id, second_run_id);
        assert_eq!(
            super::super::resolve_cook_continuation_run_id(cook_id)
                .expect("continuation follows the latest feedback attempt"),
            third_run_id
        );
    });
}

#[test]
fn cook_report_emits_selected_candidate_provenance_without_redefining_latest_run_id() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("candidate artifacts");
        let cook_id = "cook-selected-candidate-provenance";
        let selected_run_id = "cook-selected-candidate-provenance-1";
        let latest_run_id = "cook-selected-candidate-provenance-2";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        for (attempt, run_id) in [(1, selected_run_id), (2, latest_run_id)] {
            agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
                .expect("persist lifecycle record");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                attempt,
                run_id,
            )
            .expect("persist attempt index entry");
        }
        seed_substantive_candidate_aggregate(
            selected_run_id,
            &options.identity.initial_plan,
            &temp.path().join("selected.patch"),
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        seed_substantive_candidate_aggregate(
            latest_run_id,
            &options.identity.initial_plan,
            &temp.path().join("malformed.patch"),
            "nonempty malformed newer artifact\n",
        );
        agent_task_lifecycle::rewrite_record_for_test(selected_run_id, |record| {
            crate::agent_task_service::set_cook_delivery_artifact_for_test(
                record.cook_delivery_for_test(),
                "/promotion",
                serde_json::json!({
                    "candidate": { "base_sha": "base", "candidate_sha": "candidate", "tree_sha": "candidate-sha" },
                    "to_worktree": "fixture@destination",
                    "provenance": { "candidate": "candidate-fingerprint" }
                }),
            );
        })
        .expect("persist promotion provenance");
        agent_task_lifecycle::record_promotion(
            latest_run_id,
            serde_json::to_value(promotion(latest_run_id))
                .expect("serialize newer otherwise eligible promotion"),
        )
        .expect("persist unrelated newer promotion");

        let report = ambient_cook_report(CookReportInput {
            cook_id: cook_id.to_string(),
            status: CookStatus::ReviewReady,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: None,
            exit_code: 0,
            invocation_latest_run_id: Some(latest_run_id),
        });
        assert_eq!(report.value.latest_run_id.as_deref(), Some(latest_run_id));
        let provenance = report
            .value
            .selected_candidate
            .expect("selected candidate provenance");
        assert_eq!(provenance["latest_attempt_run_id"], latest_run_id);
        assert_eq!(provenance["run_id"], selected_run_id);
        assert_eq!(
            provenance["selected_task_id"],
            options.identity.initial_plan.tasks[0].task_id
        );
        assert!(provenance["selected_candidate_sha"]
            .as_str()
            .is_some_and(|sha| sha.len() == 40));
        assert_eq!(
            canonical_cook_recovery_run_id(cook_id).as_deref(),
            Some(selected_run_id),
            "Cook alias recovery follows the canonical older candidate rather than a newer unrelated eligible promotion"
        );
        assert_eq!(provenance["applied_promotion"]["identity"], "candidate-sha");
        assert_eq!(
            provenance["applied_promotion"]["destination"],
            "fixture@destination"
        );
        assert_eq!(
            provenance["applied_promotion"]["fingerprint"],
            "candidate-fingerprint"
        );
        let finalized = serde_json::json!({ "status": "review_ready", "pr_number": 12291 });
        agent_task_lifecycle::record_cook_finalization_in_store(
            &test_lifecycle_store(),
            selected_run_id,
            finalized.clone(),
        )
        .expect("persist selected candidate receipt");
        assert_eq!(
            canonical_candidate_finalization(
                Some(&provenance),
                Some(&serde_json::json!({ "status": "review_ready", "pr_number": 99999 })),
                Some(latest_run_id),
            ),
            Some(finalized),
            "exact status for a newer non-substantive attempt resolves the canonical candidate receipt"
        );
    });
}

#[test]
fn substantive_candidate_selection_breaks_duplicate_attempt_ties_by_run_id() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("candidate artifacts");
        let cook_id = "cook-substantive-tie-break";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        for run_id in [
            "cook-substantive-tie-break-a",
            "cook-substantive-tie-break-b",
        ] {
            agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
                .expect("persist lifecycle record");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                7,
                run_id,
            )
            .expect("persist duplicate attempt index entry");
            seed_substantive_candidate_aggregate(
                run_id,
                &options.identity.initial_plan,
                &temp.path().join(format!("{run_id}.patch")),
                "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
            );
        }

        let selection = agent_task_lifecycle::select_cook_candidate(cook_id)
            .expect("select deterministic duplicate-attempt winner");
        assert_eq!(selection.run_id, "cook-substantive-tie-break-b");
        assert_eq!(selection.attempt, 7);
        assert_eq!(selection.reason, "latest_substantive_candidate_pointer");
    });
}

#[test]
fn first_attempt_named_as_cook_id_reads_its_own_substantive_aggregate() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().unwrap();
        let cook_id = "cook-attempt-id-collision";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        for (attempt, run_id) in [(1, cook_id), (2, "cook-attempt-id-collision-2")] {
            agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
                .unwrap();
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                attempt,
                run_id,
            )
            .unwrap();
        }
        seed_substantive_candidate_aggregate(
            cook_id,
            &options.identity.initial_plan,
            &temp.path().join("first.patch"),
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n",
        );
        seed_missing_review_form_aggregate(
            "cook-attempt-id-collision-2",
            &options.identity.initial_plan,
        );
        assert_eq!(
            super::super::selected_candidate_task_id_in_store(&test_lifecycle_store(), cook_id)
                .unwrap(),
            Some(options.identity.initial_plan.tasks[0].task_id.clone())
        );
        assert_eq!(
            agent_task_lifecycle::select_cook_candidate(cook_id)
                .unwrap()
                .run_id,
            cook_id
        );
    });
}

#[test]
fn adoption_attempt_selector_disambiguates_durable_policy_choices() {
    for (case, first_is_cook) in [("distinct", false), ("colliding", true)] {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let recipes = CookRecipeStore::new(context.path_roots());
        let lifecycle = AgentTaskLifecycleStore::new(context.path_roots());
        let mut options = batch_cook_options(case, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = if first_is_cook {
            case.to_string()
        } else {
            format!("{case}-1")
        };
        recipes.persist_initial_recipe(&options).unwrap();
        let mut second = options.identity.initial_plan.clone();
        lifecycle
            .submit_plan_with_runtime_admission(
                &options.identity.initial_plan,
                &options.identity.initial_run_id,
                |_| Ok(serde_json::json!({})),
            )
            .unwrap();
        second.plan_id = "different-policy".to_string();
        let child = format!("{case}-2");
        lifecycle
            .submit_plan_with_runtime_admission(&second, &child, |_| Ok(serde_json::json!({})))
            .unwrap();
        recipes
            .record_recipe_attempt(case, 2, &child, &second)
            .unwrap();
        let error =
            resolve_adoption_target_with_attempt_in_stores(&recipes, &lifecycle, case, None)
                .expect_err(case);
        assert_eq!(error.details["field"], "cook_recipe.attempts", "{case}");
        assert!(error.message.contains("--attempt 1"), "{case}: {error}");
        for (id_case, id, selector, expected) in [
            (
                "first",
                case,
                Some(1),
                options.identity.initial_run_id.as_str(),
            ),
            ("cook", case, Some(2), child.as_str()),
            ("child", child.as_str(), Some(2), child.as_str()),
            ("exact", child.as_str(), None, child.as_str()),
        ] {
            let (record, recipe) =
                resolve_adoption_target_with_attempt_in_stores(&recipes, &lifecycle, id, selector)
                    .expect(case);
            assert_eq!(record.run_id, expected, "{case}/{id_case}");
            assert_eq!(recipe.cook_id, case, "{case}/{id_case}");
        }
        for id in [case, child.as_str()] {
            assert!(
                resolve_adoption_target_with_attempt_in_stores(&recipes, &lifecycle, id, Some(3))
                    .is_err(),
                "{case}/{id}: undeclared attempt"
            );
        }
    }
}

#[test]
fn adoption_refuses_ids_without_an_unambiguous_owner() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let recipe_store = CookRecipeStore::new(context.path_roots());
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let shared_id = "cook-adoption-ambiguous-id";
    let mut cook_options =
        batch_cook_options(shared_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    cook_options.identity.initial_run_id = "cook-adoption-ambiguous-id-attempt-1".to_string();
    recipe_store
        .persist_initial_recipe(&cook_options)
        .expect("persist Cook recipe");

    let foreign_cook_id = "cook-adoption-foreign-owner";
    let foreign_options =
        batch_cook_options(foreign_cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    recipe_store
        .persist_initial_recipe(&foreign_options)
        .expect("persist foreign Cook recipe");
    lifecycle_store
        .submit_plan_with_runtime_admission(
            &foreign_options.identity.initial_plan,
            shared_id,
            |_| Ok(serde_json::json!({})),
        )
        .expect("submit colliding attempt record");
    recipe_store
        .record_recipe_attempt(
            foreign_cook_id,
            2,
            shared_id,
            &foreign_options.identity.initial_plan,
        )
        .expect("record foreign attempt with the colliding id");
    for (id, attempt, expected_message) in [
        (shared_id, Some(1), foreign_cook_id),
        (
            "unknown-adoption-target",
            None,
            "unknown agent-task run or durable cook id",
        ),
    ] {
        let error = resolve_adoption_target_with_attempt_in_stores(
            &recipe_store,
            &lifecycle_store,
            id,
            attempt,
        )
        .expect_err(id);
        assert_eq!(error.details["field"], "run_or_cook_id", "{id}");
        assert!(error.message.contains(expected_message), "{id}: {error}");
        if attempt.is_some() {
            assert!(error.message.contains(shared_id));
        }
    }
}

#[test]
fn adoption_ambiguity_describes_policy_choices_without_sensitive_config() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let recipe_store = CookRecipeStore::new(context.path_roots());
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let cook_id = "cook-adopt-policy-summary";
    let first_run_id = "cook-adopt-policy-summary-attempt-1";
    let second_run_id = "cook-adopt-policy-summary-attempt-2";
    let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    options.identity.initial_run_id = first_run_id.to_string();
    options.workspace.to_worktree = "homeboy@policy-destination".to_string();
    options.finalization.base = "release".to_string();
    options.finalization.head = Some("fix/policy-summary".to_string());
    options.workspace.task_base_sha = Some("base-sha".to_string());
    options.finalization.no_finalize = false;
    options.finalization.protected_branches = vec!["release".to_string()];
    options.gates.verify = vec!["echo super-secret-gate-value".to_string()];
    options.gates.private_verify = vec!["private-check".to_string()];
    options.identity.initial_plan.tasks[0].executor.backend = "provider-one".to_string();
    options.identity.initial_plan.tasks[0].executor.selector = Some("primary".to_string());
    options.identity.initial_plan.tasks[0].executor.model = Some("model-one".to_string());
    options.identity.initial_plan.tasks[0].executor.config = serde_json::json!({
        "api_token": "super-secret-config-value"
    });
    options.identity.initial_plan.tasks[0].policy.apply = "review".to_string();
    recipe_store
        .persist_initial_recipe(&options)
        .expect("persist recipe");

    let mut second_plan = options.identity.initial_plan.clone();
    second_plan.plan_id = "attempt-two-policy".to_string();
    second_plan.tasks[0].executor.backend = "provider-two".to_string();
    second_plan.tasks[0].executor.selector = Some("fallback".to_string());
    second_plan.tasks[0].executor.model = Some("model-two".to_string());
    second_plan.tasks[0].policy.apply = "publish".to_string();
    recipe_store
        .record_recipe_attempt(cook_id, 2, second_run_id, &second_plan)
        .expect("persist policy-different attempt");

    let error = resolve_adoption_target_with_attempt_in_stores(
        &recipe_store,
        &lifecycle_store,
        cook_id,
        None,
    )
    .expect_err("policies require selection");
    assert!(error.message.contains("--attempt 1"));
    assert!(!error.message.contains("super-secret-gate-value"));
    assert!(!error.message.contains("super-secret-config-value"));
    assert!(!error.message.contains("api_token"));
}

#[derive(Default)]
struct CaptureBackend {
    body: String,
    draft: bool,
    title: String,
    committed: bool,
    commit_message: String,
    pushed: bool,
    pushed_sha: Option<String>,
    created: bool,
    create_count: usize,
    updated: bool,
    existing_pr: Option<AgentTaskPrRef>,
    merged_pr: Option<AgentTaskPrRef>,
    committed_sha: Option<String>,
    hydrate_run_id: Option<String>,
    hydrate_gate_proof_run_id: Option<String>,
    synthetic_gate_proof: Option<AgentTaskPromotionReport>,
    commit_error: bool,
    commit_real: bool,
    push_real: bool,
    live_base: Option<String>,
    /// `push_branch` errors after its push landed, like a process that died there.
    lost_after_push: bool,
    create_error: bool,
}

impl AgentTaskPrFinalizationBackend for CaptureBackend {
    fn prepare_manual_candidate(
        &mut self,
        _path: &str,
        base: &str,
    ) -> Result<(crate::agent_task::AgentTaskCandidate, Vec<String>)> {
        Ok((
            crate::agent_task::AgentTaskCandidate {
                excluded_dependency_paths: 0,
                base_sha: base.into(),
                candidate_sha: "candidate-sha".into(),
                tree_sha: "candidate-tree".into(),
            },
            vec!["src/lib.rs".into()],
        ))
    }
    fn candidate_dates(&mut self, _path: &str, _candidate_sha: &str) -> Result<(String, String)> {
        Ok(("2026-01-01T00:00:00Z".into(), "2026-01-01T00:00:00Z".into()))
    }
    fn publish_tree(
        &mut self,
        _path: &str,
        _candidate: &crate::agent_task::AgentTaskCandidate,
        _parent: &str,
        _head: Option<&str>,
        _message: &str,
        _dates: &(String, String),
    ) -> Result<String> {
        if self.commit_error {
            return Err(Error::git_command_failed("git commit failed"));
        }
        self.committed = true;
        self.commit_message = _message.to_string();
        if self.commit_real {
            let sha = RealAgentTaskPrFinalizationBackend
                .publish_tree(_path, _candidate, _parent, _head, _message, _dates)?;
            if !self.push_real {
                homeboy_core::git::run_git(
                    std::path::Path::new(_path),
                    &["update-ref", "HEAD", &sha],
                    "track published candidate",
                )?;
            }
            self.committed_sha = Some(sha.clone());
            return Ok(sha);
        }
        Ok(self
            .committed_sha
            .clone()
            .unwrap_or_else(|| "candidate-sha".into()))
    }

    fn hydrate_run_in_store(
        &mut self,
        lifecycle_store: &AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<crate::agent_task_finalization::AgentTaskPrDurableRun> {
        if self.hydrate_run_id.is_some() {
            return RealAgentTaskPrFinalizationBackend
                .hydrate_run_in_store(lifecycle_store, run_id);
        }
        Ok(crate::agent_task_finalization::AgentTaskPrDurableRun {
            lifecycle: RunLifecycleRecord {
                execution: RunExecutionLifecycle {
                    state: RunExecutionState::Succeeded,
                    started_at: None,
                    finished_at: Some("2026-07-14T00:00:00Z".to_string()),
                    updated_at: None,
                },
                ..RunLifecycleRecord::default()
            },
            provider_runtime: vec![ProviderRuntimeLifecycle {
                task_id: "task".to_string(),
                backend: "pi".to_string(),
                state: ProviderRuntimeState::Succeeded,
                stream_uri: None,
                external_runtime_ids: Vec::new(),
                metadata: serde_json::json!({"model": "openai/gpt-5.6-terra"}),
            }],
        })
    }
    fn hydrate_gate_proof_in_store(
        &mut self,
        lifecycle_store: &AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<AgentTaskPrDurableGateProof> {
        if self.hydrate_run_id.is_some() || self.hydrate_gate_proof_run_id.is_some() {
            return RealAgentTaskPrFinalizationBackend
                .hydrate_gate_proof_in_store(lifecycle_store, run_id);
        }
        if let Some(mut promotion) = self.synthetic_gate_proof.clone() {
            promotion.source.run_id = Some(run_id.to_string());
            if let Ok(Some(persisted)) =
                persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)
            {
                if let Some(follow_up) = persisted.provenance.get("cook_follow_up") {
                    promotion.provenance["cook_follow_up"] = follow_up.clone();
                }
            }
            return Ok(AgentTaskPrDurableGateProof {
                run_id: run_id.to_string(),
                promotion,
            });
        }
        Ok(AgentTaskPrDurableGateProof {
            run_id: run_id.to_string(),
            promotion: promotion(run_id),
        })
    }
    fn publication_base_sha(&mut self, _path: &str, _base: &str) -> Result<Option<String>> {
        if self.push_real {
            return RealAgentTaskPrFinalizationBackend.publication_base_sha(_path, _base);
        }
        Ok(self.live_base.clone())
    }
    fn publication_head_sha(&mut self, path: &str, head: &str) -> Result<Option<String>> {
        if self.push_real {
            return RealAgentTaskPrFinalizationBackend.publication_head_sha(path, head);
        }
        Ok(None)
    }
    fn publication_divergence(
        &mut self,
        path: &str,
        branch: &str,
        base: &str,
        live: &str,
    ) -> Option<(u64, u64)> {
        RealAgentTaskPrFinalizationBackend.publication_divergence(path, branch, base, live)
    }
    fn publication_contains(
        &mut self,
        path: &str,
        base: &str,
        live: &str,
        candidate: &crate::agent_task::AgentTaskCandidate,
    ) -> Result<bool> {
        RealAgentTaskPrFinalizationBackend.publication_contains(path, base, live, candidate)
    }
    fn reconcile_with_target(
        &mut self,
        options: &crate::agent_task_finalization::AgentTaskPrFinalizationOptions,
        target: &crate::agent_task_finalization::PublicationTarget,
        candidate: &crate::agent_task::AgentTaskCandidate,
        gated_base: &str,
        original_commit: &str,
        promotion: Option<&AgentTaskPromotionReport>,
        store: &AgentTaskLifecycleStore,
    ) -> Result<crate::agent_task_finalization::TargetMove> {
        RealAgentTaskPrFinalizationBackend.reconcile_with_target(
            options,
            target,
            candidate,
            gated_base,
            original_commit,
            promotion,
            store,
        )
    }
    fn current_branch(&mut self, _path: &str) -> Result<String> {
        Ok("fix/8058".to_string())
    }
    fn validate_publication_identity(
        &mut self,
        _path: &str,
    ) -> Result<homeboy_core::git::GitIdentityProof> {
        Ok(homeboy_core::git::GitIdentityProof {
            host: "git.example.test".to_string(),
            name: "Homeboy Bot".to_string(),
            email: "bot@example.test".to_string(),
            committer_name: "Homeboy Bot".to_string(),
            committer_email: "bot@example.test".to_string(),
            commit_sha: None,
            scope: "repository_local".to_string(),
        })
    }
    fn push_branch(
        &mut self,
        _path: &str,
        _commit_sha: &str,
        head: &str,
        expected: Option<&str>,
    ) -> Result<AgentTaskPublicationGitTracking> {
        self.pushed = true;
        self.pushed_sha = Some(_commit_sha.to_string());
        if self.push_real {
            let tracking = RealAgentTaskPrFinalizationBackend.push_branch(
                _path,
                _commit_sha,
                head,
                expected,
            )?;
            if self.lost_after_push {
                return Err(Error::git_command_failed("publisher died"));
            }
            return Ok(tracking);
        }
        Ok(AgentTaskPublicationGitTracking {
            local_branch: head.to_string(),
            remote: "origin".to_string(),
            upstream_ref: format!("refs/remotes/origin/{head}"),
            verified_remote_sha: _commit_sha.to_string(),
            worktree_warning: None,
        })
    }
    fn find_open_pr(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        _base: &str,
        _head: &str,
    ) -> Result<Option<AgentTaskPrRef>> {
        Ok(self.existing_pr.clone())
    }
    fn find_merged_pr(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        _base: &str,
        _head: &str,
    ) -> Result<Option<AgentTaskPrRef>> {
        Ok(self.merged_pr.clone())
    }
    fn create_pr(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        _base: &str,
        _head: &str,
        _title: &str,
        body: &str,
        draft: bool,
    ) -> Result<AgentTaskPrRef> {
        if self.create_error {
            return Err(Error::internal_io("`gh` is not authenticated", None));
        }
        self.created = true;
        self.draft = draft;
        self.title = _title.to_string();
        self.create_count += 1;
        self.body = body.to_string();
        Ok(AgentTaskPrRef {
            number: 8058,
            url: "https://github.com/Extra-Chill/homeboy/pull/8058".to_string(),
            is_draft: draft,
        })
    }
    fn update_pr(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        number: u64,
        _title: &str,
        body: &str,
    ) -> Result<AgentTaskPrRef> {
        self.updated = true;
        self.body = body.to_string();
        Ok(AgentTaskPrRef {
            number,
            url: format!("https://github.com/Extra-Chill/homeboy/pull/{number}"),
            is_draft: self.existing_pr.as_ref().is_some_and(|pr| pr.is_draft),
        })
    }
    fn verify_publication_binding(
        &mut self,
        _path: &str,
        _base: &str,
        _head: &str,
        candidate_sha: &str,
        changed_files: &[String],
        _pr: &AgentTaskPrRef,
    ) -> Result<AgentTaskPublicationBinding> {
        Ok(AgentTaskPublicationBinding {
            candidate_sha: candidate_sha.to_string(),
            candidate_tree: match crate::agent_task_promotion::candidate_fingerprint(_path)? {
                crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { fingerprint } => {
                    fingerprint.tree
                }
                crate::agent_task_promotion::AgentTaskPromotionCandidate::NonGit { .. } => {
                    "candidate-tree".to_string()
                }
            },
            remote_sha: if self.push_real {
                homeboy_core::git::run_git_trimmed(
                    Path::new(_path),
                    &["ls-remote", "origin", &format!("refs/heads/{_head}")],
                )?
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string()
            } else {
                candidate_sha.to_string()
            },
            pr_head_sha: candidate_sha.to_string(),
            repository: "Extra-Chill/homeboy".to_string(),
            head_repository: "Extra-Chill/homeboy".to_string(),
            changed_files: changed_files.to_vec(),
        })
    }
}

/// A real, existing directory for promotion fixtures to point at.
///
/// `--path` overrides are validated for existence (`a50702c9d`), so a fixture
/// that names a literal like `/repo` now fails resolution rather than being
/// treated as opaque test data. These tests already run inside
/// `with_isolated_home`, which sets `HOME`, so materialize the directory there
/// and let every fixture share it.
fn promotion_worktree_path() -> String {
    let home = std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let path = home.join("promotion-fixture-worktree");
    std::fs::create_dir_all(&path).expect("promotion fixture worktree");
    path.display().to_string()
}

pub(crate) fn promotion(run_id: &str) -> AgentTaskPromotionReport {
    let worktree_path = promotion_worktree_path();
    serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-promotion-report/v1",
            "status": "applied",
            "source": {"kind": "aggregate", "task_id": "task", "run_id": run_id},
            "to_worktree": "homeboy@8058",
            "target": {"worktree": "homeboy@8058", "path": worktree_path},
            "candidate": {"base_sha": "base", "candidate_sha": "patch", "tree_sha": "fixture-patch-sha"},
            "changed_files": ["src/lib.rs"],
            "deterministic_gates": [{"id": "gate", "visibility": "visible", "reveal_policy": "full_evidence", "status": "succeeded", "command": ["sh", "-c", "cargo test --locked agent_task_promotion --lib"], "exit_code": 0, "candidate_checkout": {"schema": "homeboy/agent-task-gate-candidate-checkout/v2", "commit": "candidate", "tree": "candidate-tree"}}],
            "gate_results": [{"id": "gate", "name": "cargo test --locked agent_task_promotion --lib", "kind": "command", "status": "passed"}],
            "operator_notification": {"status": "completed", "message": "complete"},
            "verified_base": {"base": "main", "sha": "verified-base"},
            "provenance": {"worktree_path": worktree_path, "candidate_checkout": {"schema": "homeboy/agent-task-gate-candidate-checkout/v2", "commit": "candidate", "tree": "candidate-tree"}}
        })).unwrap()
}

fn promotion_with_existing_path(run_id: &str, path: &std::path::Path) -> AgentTaskPromotionReport {
    let mut promotion = promotion(run_id);
    let path = path.display().to_string();
    promotion.target.path = Some(path.clone());
    promotion.provenance["worktree_path"] = serde_json::json!(path);
    promotion
}

/// #15881: the follow-up Cook attempt an abstaining model's verified empty
/// attempt dispatches actually carries the next configured rotation route,
/// with the durable routing state advanced for the runner.
#[test]
fn timed_out_attempt_follow_up_retries_the_same_provider_instead_of_rotating() {
    let options = compile_options("timeout-rotation-remediation");
    let mut plan = options.identity.initial_plan;
    plan.options.rotation = Some(
        crate::agent_task_scheduler::AgentTaskProviderRotationPolicy {
            entries: vec![
                crate::agent_task_scheduler::AgentTaskProviderRotationEntry {
                    model: Some("fixture-primary".to_string()),
                    ..Default::default()
                },
                crate::agent_task_scheduler::AgentTaskProviderRotationEntry {
                    model: Some("fixture-fallback".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    let mut aggregate = review_form_aggregate(&plan);
    aggregate.outcomes[0].metadata = serde_json::json!({
        "executor": {"backend": "fixture", "model": "fixture-primary"}
    });
    aggregate.outcomes[0].failure_classification =
        Some(crate::agent_task::AgentTaskFailureClassification::Timeout);
    let mut promotion = promotion("timeout-rotation-remediation-run");
    promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
    promotion.deterministic_gates.clear();
    promotion.gate_results.clear();

    assert!(
        !no_change_remediation(&promotion, &aggregate),
        "a timed-out attempt is not a verified no-change"
    );
    assert_eq!(
        cook_remediation_same_provider(&promotion, &aggregate, &plan, &[], &plan.tasks[0].executor,),
        Some(true),
        "a timed-out route still retries itself"
    );
}

/// #21213: the scheduler logs a second `running` event when a provider passes
/// its deadline. That is still one execution, so a refused candidate gets the
/// attempt it has left. When none is left, status names the gate and why.
#[test]
fn timed_out_gate_refused_candidate_uses_the_attempts_it_has_left() {
    use crate::agent_task_scheduler::{AgentTaskExecutionBudget, AgentTaskProgressEvent};
    for (name, running_attempts, max_attempts, refusal) in [
        ("retry", [1, 1], 2, None),
        ("budget", [1, 2], 2, Some("max_provider_executions")),
        ("last", [1, 1], 1, Some("attempt budget ran out")),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = format!("cook-21213-{name}");
            let run_id = format!("{cook_id}-attempt-1");
            let dispatches = Arc::new(AtomicUsize::new(0));
            let (options, mut red) = seed_moving_base_attempt_with(&cook_id, &run_id, |options| {
                options.retry_policy.max_attempts = max_attempts;
                options.identity.initial_plan.options.execution_budget =
                    AgentTaskExecutionBudget::new(max_attempts, max_attempts - 1, 0);
                options.provider_transport.attempt_dispatcher =
                    Some(Arc::new(RecordingDetachedAttemptDispatcher {
                        dispatches: Arc::clone(&dispatches),
                    }));
            });

            let store = test_lifecycle_store();
            let mut aggregate = store.read_aggregate(&run_id).unwrap();
            aggregate.totals.succeeded = 0;
            aggregate.totals.candidate_recoverable = 1;
            let outcome = &mut aggregate.outcomes[0];
            outcome.status = crate::agent_task::AgentTaskOutcomeStatus::CandidateRecoverable;
            outcome.failure_classification =
                Some(crate::agent_task::AgentTaskFailureClassification::Timeout);
            outcome.outputs["review_form"]["completion"] = "incomplete".into();
            outcome.outputs["review_form"]["incomplete_reason"] = "docs are not written".into();
            aggregate.events = running_attempts
                .map(|attempt| AgentTaskProgressEvent {
                    task_id: "provider".to_string(),
                    state: ControlPlaneState::Running,
                    attempt,
                    message: None,
                })
                .to_vec();
            store
                .record_run_aggregate(&run_id, &options.identity.initial_plan, &aggregate)
                .unwrap();

            // The seed is already promoted; this attempt has yet to be.
            agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
                *record.cook_delivery_for_test() = Default::default();
            })
            .unwrap();

            let temp = tempfile::tempdir().unwrap();
            let repo = temp.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            for args in [
                vec!["init", "--quiet"],
                vec!["config", "user.name", "Test"],
                vec!["config", "user.email", "test@example.com"],
                vec!["commit", "--quiet", "--allow-empty", "-m", "base"],
            ] {
                homeboy_test_support::git::run(&repo, &args);
            }
            let head = homeboy_test_support::git::output(&repo, &["rev-parse", "HEAD"]);
            red.source.task_id = "provider".to_string();
            red.target.path = Some(repo.display().to_string());
            red.provenance["worktree_path"] = repo.display().to_string().into();
            red.provenance["candidate_commit"] = serde_json::to_value(
                crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
                    &repo, &head, &run_id,
                ),
            )
            .unwrap();
            red.deterministic_gates = vec![crate::agent_task_gate::run_gate_command(
                &repo,
                0,
                "echo 'error: missing semicolon' >&2; exit 1",
            )
            .unwrap()];
            red.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
            red.normalize_gate_outcome();
            let gate = red.deterministic_gates[0].id.clone();

            let report = run_cook(CookContext {
                side_effects: Some(CookSideEffects::for_test(
                    move |store, _, id| {
                        store.record_promotion(id, serde_json::to_value(&red).unwrap())?;
                        Ok(red.clone())
                    },
                    |_, _, _, _| panic!("red gates must never reach finalization"),
                )),
                ..CookContext::new(options, Arc::new(UnusedExecutor))
            })
            .unwrap();

            let recipe = load_recipe(&cook_id).unwrap();
            let next = recipe.attempts.iter().find(|attempt| attempt.attempt == 2);
            let Some(refusal) = refusal else {
                assert_eq!(dispatches.load(Ordering::SeqCst), 1, "{report:#?}");
                let task = &next.expect("attempt 2").plan.tasks[0];
                assert!(
                    serde_json::to_string(task)
                        .unwrap()
                        .contains("missing semicolon"),
                    "{task:#?}"
                );
                return;
            };
            assert!(next.is_none(), "{name}: {report:#?}");
            assert_eq!(dispatches.load(Ordering::SeqCst), 0);
            let run = crate::orchestration::OrchestrationService::new(
                crate::orchestration::LifecycleStoreLookup::new(store),
            )
            .run(&homeboy_control_plane_contract::RunId::new(&run_id).unwrap())
            .unwrap();
            let blocker = run.blocker.expect("gate blocker");
            assert_eq!(blocker.code.as_deref(), Some("gate_failed"));
            assert!(blocker.message.contains(&gate), "{blocker:#?}");
            assert!(blocker.message.contains(refusal), "{blocker:#?}");
            assert_eq!(
                blocker.details.unwrap()["incomplete_reason"],
                "docs are not written"
            );
        });
    }
}

#[test]
fn verified_empty_attempt_dispatches_the_next_rotation_route() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-15881-rotate";
        let run_id = format!("{cook_id}-attempt-1");
        let dispatches = Arc::new(AtomicUsize::new(0));
        #[derive(Debug)]
        struct SchedulingBoundaryDispatcher {
            source_run_id: String,
            inner: RecordingDetachedAttemptDispatcher,
        }

        impl AgentTaskCookAttemptDispatcher for SchedulingBoundaryDispatcher {
            fn durable_recipe(&self) -> Result<Value> {
                self.inner.durable_recipe()
            }

            fn dispatch_attempt(
                &self,
                plan: AgentTaskPlan,
                run_id: &str,
                baseline: Option<&DerivedCookBaselineCapability>,
            ) -> Result<()> {
                let phases = test_lifecycle_store()
                    .open_observation_initialized()?
                    .phase_spans(&self.source_run_id)?;
                for phase in ["terminal.decision", "terminal.schedule_next_attempt"] {
                    assert!(
                        phases.spans.iter().any(|span| span.id == phase),
                        "{phase} must finish before receiver staging, capacity waits, or provider execution"
                    );
                }
                self.inner.dispatch_attempt(plan, run_id, baseline)
            }
        }
        let mut options = batch_cook_options(
            cook_id,
            Arc::new(SchedulingBoundaryDispatcher {
                source_run_id: run_id.clone(),
                inner: RecordingDetachedAttemptDispatcher {
                    dispatches: Arc::clone(&dispatches),
                },
            }),
        );
        options.identity.initial_run_id = run_id.clone();
        options.retry_policy.max_attempts = 2;
        options.identity.initial_plan.options.rotation = Some(
            crate::agent_task_scheduler::AgentTaskProviderRotationPolicy {
                entries: vec![
                    crate::agent_task_scheduler::AgentTaskProviderRotationEntry {
                        model: Some("fixture-primary".to_string()),
                        ..Default::default()
                    },
                    crate::agent_task_scheduler::AgentTaskProviderRotationEntry {
                        model: Some("fixture-fallback".to_string()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        let mut task = options.identity.initial_plan.tasks[0].clone();
        task.policy.write = "patch".to_string();
        task.policy.apply = "manual".to_string();
        task.expected_artifacts = vec!["patch".to_string()];
        options.identity.initial_plan.tasks[0] = task.clone();
        persist_initial_recipe(&options).expect("persist Cook recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
            .expect("submit Cook attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            &run_id,
        )
        .expect("record Cook attempt");

        // Attempt 1 ran the first configured route and was proved unchanged.
        let mut aggregate = review_form_aggregate(&options.identity.initial_plan);
        aggregate.outcomes[0].metadata = serde_json::json!({
            crate::agent_task::HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY: true,
            "provider_rotation": {
                "attempts": [{
                    "attempt": 1,
                    "rotation_index": 0,
                    "backend": "fixture",
                    "model": "fixture-primary",
                    "status": "succeeded",
                    "summary": null
                }]
            }
        });
        agent_task_lifecycle::record_run_aggregate(
            &run_id,
            &options.identity.initial_plan,
            &aggregate,
        )
        .expect("persist verified-empty aggregate");

        // The promotion fixture must be durable enough for the follow-up
        // baseline to measure: a real Git worktree whose HEAD is unchanged by
        // the (empty) promoted patch — exactly what a verified no-change
        // attempt leaves behind.
        let temp = tempfile::tempdir().expect("follow-up baseline repo");
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).expect("create fixture repo");
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
        ] {
            homeboy_test_support::git::run(&repo, &args);
        }
        std::fs::write(repo.join("base.txt"), "base\n").expect("base file");
        homeboy_test_support::git::run(&repo, &["add", "."]);
        homeboy_test_support::git::run(&repo, &["commit", "-m", "base"]);
        let target_head = homeboy_test_support::git::output(&repo, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        // The PR advances after the previous promotion was recorded.
        let previous_candidate = crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
            &repo,
            &target_head,
            &run_id,
        );
        std::fs::write(repo.join("unrelated.txt"), "maintainer change\n").unwrap();
        homeboy_test_support::git::output(&repo, &["add", "."]);
        homeboy_test_support::git::output(&repo, &["commit", "-m", "advance published PR"]);
        let advanced_head = homeboy_test_support::git::output(&repo, &["rev-parse", "HEAD"]);
        let provenance_worktree = repo.display().to_string();
        let finalizations = Arc::new(AtomicUsize::new(0));
        let finalize_count = Arc::clone(&finalizations);
        let side_effects = CookSideEffects::for_test(
            move |lifecycle_store, _, run_id| {
                let report: crate::agent_task_promotion::AgentTaskPromotionReport =
                    serde_json::from_value(serde_json::json!({
                        "schema": "homeboy/agent-task-promotion-report/v1",
                        "status": "no_changes",
                        "source": {"kind": "aggregate", "task_id": "provider", "run_id": run_id},
                        "to_worktree": "fixture@target",
                        "target": {"worktree": "fixture@target", "head": target_head},
                        "candidate": null,
                        "changed_files": [],
                        "deterministic_gates": [],
                        "gate_results": [],
                        "operator_notification": {"status": "completed", "message": "complete"},
                        "verified_base": {"base": "main", "sha": target_head},
                        "provenance": {"worktree_path": provenance_worktree, "candidate_commit": previous_candidate}
                    }))
                    .expect("no-change promotion fixture");
                lifecycle_store.record_promotion(
                    run_id,
                    serde_json::to_value(&report).expect("serialize promotion"),
                )?;
                Ok(report)
            },
            move |_, _, _, _| {
                finalize_count.fetch_add(1, Ordering::SeqCst);
                unreachable!("an unchanged attempt must not finalize")
            },
        );
        let result = run_cook(CookContext {
            side_effects: Some(side_effects),
            ..CookContext::new(options.clone(), Arc::new(UnusedExecutor))
        });
        let report = result.expect("run_cook report");
        assert_eq!(
            report.value.status.as_str(),
            "in_flight",
            "the detached follow-up is accepted: {report:?}"
        );

        assert_eq!(
            dispatches.load(Ordering::SeqCst),
            1,
            "only the no-change follow-up dispatches through the detached transport"
        );
        let recipe = load_recipe(cook_id).expect("durable recipe");
        let follow_up = recipe
            .attempts
            .iter()
            .find(|attempt| attempt.attempt == 2)
            .expect("persisted follow-up attempt");
        let follow_up_task = &follow_up.plan.tasks[0];
        let admitted_root = std::path::Path::new(follow_up_task.workspace.root.as_deref().unwrap());
        assert_eq!(
            homeboy_test_support::git::output(admitted_root, &["rev-parse", "HEAD"]),
            advanced_head
        );
        assert_eq!(
            std::fs::read_to_string(admitted_root.join("unrelated.txt")).unwrap(),
            "maintainer change\n"
        );
        assert_eq!(
            follow_up_task.executor.model(),
            Some("fixture-fallback"),
            "the follow-up runs the next configured route, not the abstaining model"
        );
        assert_eq!(finalizations.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn cook_observation_agrees_across_real_stores_without_mutation() {
    homeboy_core::test_support::with_isolated_home(|_| {
        use homeboy_control_plane_contract::MissionId;
        crate::orchestration::register();

        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::new(store.roots().clone());
        for (name, gate_status, no_finalize, receipt, success, live_owner) in [
            ("pending", "deferred", false, false, false, false),
            // A completed publication wins over an older failed-gate snapshot.
            (
                "published-after-failed-gate",
                "failed",
                false,
                true,
                true,
                false,
            ),
            ("failed", "failed", false, false, false, false),
            ("no-changes", "succeeded", false, false, false, false),
            (
                "missing-finalization",
                "succeeded",
                false,
                false,
                false,
                false,
            ),
            ("no-finalize", "succeeded", true, false, true, false),
            ("finalized", "succeeded", false, true, true, false),
            (
                "intentional-no-change",
                "succeeded",
                false,
                false,
                true,
                false,
            ),
            ("live-verification", "deferred", false, false, false, true),
            ("live-finalization", "succeeded", false, false, false, true),
        ] {
            let mut options = compile_options(&format!("observe-{name}"));
            options.finalization.no_finalize = no_finalize;
            let mission = MissionId::new(format!("observe-mission-{name}")).unwrap();
            options.identity.initial_plan.metadata["fanout"] = serde_json::json!({
                "id": mission.as_str(), "plane": "isolated_tasks",
            });
            let run_id = &options.identity.initial_run_id;
            let outcome = match name {
                "intentional-no-change" => Some((CookStatus::IntentionalNoChange, 0)),
                "no-changes" => Some((CookStatus::Gate(GateVerdict::NoChanges), 2)),
                _ if no_finalize => Some((CookStatus::GreenNoFinalize, 0)),
                _ => None,
            };
            recipes.persist_initial_recipe(&options).unwrap();
            agent_task_lifecycle::record_completed_run(
                &options.identity.initial_plan,
                &review_form_aggregate(&options.identity.initial_plan),
                Some(run_id),
            )
            .unwrap();
            let mut proof = serde_json::to_value(promotion(run_id)).unwrap();
            proof["deterministic_gates"][0]["status"] = serde_json::json!(gate_status);
            proof["deterministic_gates"][0]["exit_code"] =
                serde_json::json!(if gate_status == "failed" { 1 } else { 0 });
            store
                .rewrite_record_for_test(run_id, |record| {
                    record.set_cook_id_for_test(&options.identity.cook_id);
                    // Readers see the outcome already persisted by the writer (#19398).
                    record.set_state_for_test(if success {
                        RunExecutionState::Succeeded
                    } else {
                        RunExecutionState::CandidateRecoverable
                    });
                    crate::agent_task_service::set_cook_delivery_artifact_for_test(
                        record.cook_delivery_for_test(),
                        "/promotion",
                        proof.clone(),
                    );
                    if outcome.is_some() {
                        record.cook_progress_for_test().phase = "terminal".into();
                    }
                    if live_owner {
                        let pid = std::process::id();
                        record.set_run_owner_for_test(
                            agent_task_lifecycle::StoredRunOwner::for_test(
                                agent_task_lifecycle::RunOwnerRole::Runner,
                                pid,
                                homeboy_core::process::process_start_identity(pid).unwrap(),
                            ),
                        );
                    }
                    if receipt {
                        crate::agent_task_service::set_cook_delivery_artifact_for_test(
                            record.cook_delivery_for_test(),
                            "/finalization",
                            serde_json::json!({
                                "status": "review_ready", "pr_url": "https://example.test/pull/42",
                            }),
                        );
                    }
                    true
                })
                .unwrap();
            if let Some((status, exit_code)) = outcome {
                agent_task_lifecycle::record_cook_terminal_result_with_reason_in_store(
                    &store, run_id, status, exit_code, None,
                )
                .unwrap();
            }
            store
                .record_cook_attempt(&options.identity.cook_id, 1, run_id)
                .unwrap();
            let retry_id = format!("{}-retry", options.identity.cook_id);
            submit_plan_in_test_store(&store, &options.identity.initial_plan, Some(&retry_id))
                .unwrap();
            recipes
                .record_recipe_attempt(
                    &options.identity.cook_id,
                    2,
                    &retry_id,
                    &options.identity.initial_plan,
                )
                .unwrap();
            store
                .record_cook_attempt(&options.identity.cook_id, 2, &retry_id)
                .unwrap();
            // A launcher row shares the logical Cook alias, but discovery must
            // retain that row rather than substituting the selected attempt.
            submit_plan_in_test_store(
                &store,
                &options.identity.initial_plan,
                Some(&options.identity.cook_id),
            )
            .unwrap();
            let ids = [
                run_id.as_str(),
                retry_id.as_str(),
                options.identity.cook_id.as_str(),
            ];
            let before: Vec<_> = ids
                .iter()
                .map(|id| {
                    (
                        store.read_record_bounded(id).unwrap(),
                        serde_json::to_value(agent_task_lifecycle::logs(id).unwrap()).unwrap(),
                    )
                })
                .collect();
            let recipe_before = recipes.load_recipe(&options.identity.cook_id).unwrap();
            let index_before =
                serde_json::to_value(store.read_cook_index(&options.identity.cook_id).unwrap())
                    .unwrap();
            for requested in [run_id.as_str(), options.identity.cook_id.as_str()] {
                let observed = cook_observation_in_store(&store, requested).unwrap();
                let canonical = crate::agent_task_service::control_plane_run(requested).unwrap();
                assert_eq!(observed.run_id, *run_id);
                assert_eq!(canonical.run.as_str(), run_id);
                assert_eq!(
                    observed.state() == homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                    success,
                    "{name}"
                );
                assert_eq!(
                    canonical.state == homeboy_control_plane_contract::ControlPlaneState::Succeeded,
                    success,
                    "{name}"
                );
                assert_eq!(
                    canonical.state,
                    if success {
                        homeboy_control_plane_contract::ControlPlaneState::Succeeded
                    } else if name == "no-changes" {
                        homeboy_control_plane_contract::ControlPlaneState::PartialFailure
                    } else {
                        homeboy_control_plane_contract::ControlPlaneState::CandidateRecoverable
                    },
                    "{name}"
                );
                if live_owner {
                    // A leftover runner PID does not override a terminal
                    // Cook phase. Only the classifier's continuation owner
                    // can project a terminal attempt as still running.
                    assert_eq!(canonical.state, crate::orchestration::run_state(&observed));
                    assert_eq!(
                        canonical.state,
                        homeboy_control_plane_contract::ControlPlaneState::CandidateRecoverable
                    );
                }
            }
            for (id, (record, events)) in ids.iter().zip(before) {
                assert_eq!(
                    store.read_record_bounded(id).unwrap(),
                    record,
                    "{name}: {id} record"
                );
                assert_eq!(
                    serde_json::to_value(agent_task_lifecycle::logs(id).unwrap()).unwrap(),
                    events,
                    "{name}: {id} events"
                );
            }
            assert_eq!(
                cook_observation_in_store(&store, &retry_id).unwrap().run_id,
                retry_id,
                "{name}: queued retry"
            );
            assert_eq!(
                recipes.load_recipe(&options.identity.cook_id).unwrap(),
                recipe_before,
                "{name}: recipe"
            );
            assert_eq!(
                serde_json::to_value(store.read_cook_index(&options.identity.cook_id).unwrap())
                    .unwrap(),
                index_before,
                "{name}: index"
            );
        }
    });
}

#[test]
fn production_cook_loop_loads_terminal_promotion_without_source_aggregate() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-loop-persisted-promotion";
        let run_id = "run-loop-persisted-promotion";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        let expected = promotion(run_id);
        options.identity.initial_run_id = run_id.to_string();
        options.provider_transport.attempt_dispatcher = None;
        options.workspace.to_worktree = expected.target.worktree.clone();
        homeboy_core::worktree::adopt(homeboy_core::worktree::WorktreeAdoptOptions {
            handle: expected.target.worktree.clone(),
            path: expected.target.path.clone().expect("promotion target path"),
            kind: Some("test-fixture".to_string()),
            provenance: None,
        })
        .expect("register persisted promotion target");
        super::super::persist_initial_recipe(&options).expect("persist Cook recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("persist terminal attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("index terminal attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Succeeded);
        })
        .expect("terminalize fixture");
        agent_task_lifecycle::record_promotion(
            run_id,
            serde_json::to_value(expected).expect("serialize promotion fixture"),
        )
        .expect("persist terminal promotion");

        let store = CookRecipeStore::from_current_data_root().expect("recipe store");
        let lifecycle_store = test_lifecycle_store();
        assert!(lifecycle_store.read_aggregate(run_id).is_err());
        lifecycle_store
            .submit_plan_with_runtime_admission(&options.identity.initial_plan, cook_id, |_| {
                Ok(serde_json::json!({}))
            })
            .unwrap();
        let result = CookService::run(
            options.clone(),
            CookRuntime::production(Arc::new(UnusedExecutor), &store, &lifecycle_store),
        )
        .expect("production Cook loop loads persisted promotion");
        CookService::run(
            options,
            CookRuntime::production(Arc::new(UnusedExecutor), &store, &lifecycle_store),
        )
        .expect("terminal retry is idempotent");
        let observation = lifecycle_store.open_observation_initialized().unwrap();
        let spans = observation.phase_spans(cook_id).unwrap();
        assert_eq!(spans.spans.len(), 1);
        assert_eq!(spans.spans[0].id, "cook");
        assert_eq!(serde_json::to_value(spans.spans[0].status).unwrap(), "ok");
        assert_eq!(
            spans.spans[0].started_at,
            chrono::DateTime::parse_from_rfc3339(
                &observation.get_run(cook_id).unwrap().unwrap().started_at
            )
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        );
        assert!(!observation
            .phase_spans(run_id)
            .unwrap()
            .spans
            .iter()
            .any(|span| span.id == "cook"));

        assert_eq!(result.exit_code, 0, "{result:#?}");
        assert_eq!(result.value.status.as_str(), "green_no_finalize");
        assert_eq!(result.value.attempts.len(), 1);
        assert_eq!(
            result.value.attempts[0]
                .promotion
                .as_ref()
                .expect("persisted promotion reported")
                .status,
            AgentTaskPromotionStatus::Applied
        );
        assert!(lifecycle_store.read_aggregate(run_id).is_err());
    });
}

#[test]
fn production_cook_terminal_failure_and_cancellation_record_mission_span() {
    homeboy_core::test_support::with_isolated_home(|_| {
        for (cook_id, state) in [
            (
                "cook-timing-failed",
                homeboy_lifecycle_contract::RunExecutionState::Failed,
            ),
            (
                "cook-timing-cancelled",
                homeboy_lifecycle_contract::RunExecutionState::Cancelled,
            ),
        ] {
            let run_id = format!("{cook_id}-attempt-1");
            let mut options =
                batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
            options.identity.initial_run_id = run_id.clone();
            options.provider_transport.attempt_dispatcher = None;
            super::super::persist_initial_recipe(&options).unwrap();
            let lifecycle_store = test_lifecycle_store();
            for id in [cook_id, run_id.as_str()] {
                lifecycle_store
                    .submit_plan_with_runtime_admission(&options.identity.initial_plan, id, |_| {
                        Ok(serde_json::json!({}))
                    })
                    .unwrap();
            }
            lifecycle_store
                .record_cook_attempt(cook_id, 1, &run_id)
                .unwrap();
            if state == homeboy_lifecycle_contract::RunExecutionState::Cancelled {
                agent_task_lifecycle::cancel_run(&run_id, Some("timing fixture")).unwrap();
            } else {
                agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
                    record.set_state_for_test(state);
                })
                .unwrap();
            }
            let store = CookRecipeStore::from_current_data_root().unwrap();
            for _ in 0..2 {
                let result = CookService::run(
                    options.clone(),
                    CookRuntime::production(Arc::new(UnusedExecutor), &store, &lifecycle_store),
                )
                .unwrap();
                assert!(result.value.disposition.is_terminal(), "{result:#?}");
                assert_ne!(result.exit_code, 0);
            }
            let observation = lifecycle_store.open_observation_initialized().unwrap();
            let expected_row = if state == RunExecutionState::Cancelled {
                "skipped"
            } else {
                "fail"
            };
            for id in [cook_id, run_id.as_str()] {
                let row = observation.get_run(id).unwrap().unwrap();
                assert_eq!(row.status, expected_row, "{id}");
                assert!(row.finished_at.is_some(), "{id}");
            }
            let spans = observation.phase_spans(cook_id).unwrap();
            assert_eq!(spans.spans.len(), 1);
            assert_eq!(spans.spans[0].id, "cook");
            assert_eq!(
                serde_json::to_value(spans.spans[0].status).unwrap(),
                "failed"
            );
            assert!(!observation
                .phase_spans(&run_id)
                .unwrap()
                .spans
                .iter()
                .any(|span| span.id == "cook"));
        }
    });
}

/// Performs only the replacement-gate and publication steps, through their
/// default service handlers; every other step is a test failure.
struct ReplacementOnlyRecoveryPerformer;

impl crate::agent_task_service::CookRecoveryPerformer for ReplacementOnlyRecoveryPerformer {
    fn preflight_continue_cook(
        &self,
        run_id: &str,
        _rearm: bool,
    ) -> Result<(serde_json::Value, i32)> {
        panic!("replacement recovery must not preflight continuation of {run_id}")
    }

    fn retry(&self, run_id: &str) -> Result<(serde_json::Value, i32)> {
        panic!("replacement recovery must not retry {run_id}")
    }

    fn reconcile(&self, run_id: &str) -> Result<(serde_json::Value, i32)> {
        panic!("replacement recovery must not reconcile {run_id}")
    }

    fn adopt(&self, run_id: &str, candidate_ref: &str) -> Result<(serde_json::Value, i32)> {
        panic!("replacement recovery must not adopt {candidate_ref} into {run_id}")
    }

    /// Authorized replacement proof that passes publishes in the same
    /// recovery; record that instead of reaching a real forge.
    fn publish(
        &self,
        run_id: &str,
        _request: &crate::agent_task_service::CookPublishRequest,
        preflight: bool,
    ) -> Result<(serde_json::Value, i32)> {
        assert!(!preflight, "replacement recovery publishes for real");
        Ok((
            serde_json::json!({ "status": "review_ready", "published_run": run_id }),
            0,
        ))
    }
}

#[path = "cook_tests/candidate_continuation.rs"]
mod candidate_continuation;

#[path = "cook_tests/operator_override.rs"]
mod operator_override;

#[path = "cook_tests/self_review.rs"]
mod self_review;

#[path = "cook_tests/verify_ci.rs"]
mod verify_ci;

#[path = "cook_tests/external_resolution.rs"]
mod external_resolution;

/// Run operator gates on the applied candidate through the regate gate path,
/// placed where a regate of the recorded Cook places them.
fn regate_with_gates(
    cook_or_attempt_id: &str,
    mut gates: VerifyGateOptions,
    authorization: &str,
) -> Result<AgentTaskPromotionReport> {
    let run_id = super::super::cook_recipe::resolve_cook_continuation_run_id(cook_or_attempt_id)?;
    if let Some(recipe) = super::super::cook_recipe::load_recipe_for_attempt(&run_id, None)? {
        super::super::cook_recipe::default_gate_lab_runner_from_attempt_dispatch(
            &mut gates,
            &recipe.promotion_transport["attempt_dispatch"],
        );
    }
    super::super::cook_promotion::regate_candidate_gates(
        &run_id,
        gates,
        (
            crate::agent_task_service::ReplacementGateProofKind::Replaced,
            authorization.to_string(),
        ),
        None,
    )
}

fn with_corrected_gate_candidate(
    test: impl FnOnce(CookRequest, PathBuf, AgentTaskPromotionReport),
) {
    with_corrected_gate_candidate_placement(false, test);
}

fn with_corrected_gate_candidate_placement(
    lab: bool,
    test: impl FnOnce(CookRequest, PathBuf, AgentTaskPromotionReport),
) {
    with_corrected_gate_failure(lab, |options, target| {
        let replacement = regate_with_gates(
            &options.identity.initial_run_id,
            VerifyGateOptions {
                verify: vec!["test \"$(cat tracked.txt)\" = promoted".to_string()],
                gate_environment: crate::agent_task_gate::AgentTaskGateEnvironmentPolicy {
                    shared_cargo_target: Some(lab),
                    ..Default::default()
                },
                ..Default::default()
            },
            "operator authorized corrected candidate-bound gates",
        )
        .unwrap();
        assert_eq!(replacement.status, AgentTaskPromotionStatus::Applied);
        test(options, target, replacement);
    });
}

fn replacement_gate_fence(run_id: &str) -> serde_json::Value {
    test_lifecycle_store()
        .read_record(run_id)
        .unwrap()
        .replacement_gate_execution()
        .fence
        .as_ref()
        .map_or(
            serde_json::Value::Null,
            agent_task_lifecycle::ReplacementGateFence::evidence,
        )
}

/// A gate whose declaration is broken: its command refuses its own arguments,
/// so no candidate can pass it.
const INVALID_GATE: &str = "echo 'error: unexpected argument' >&2; exit 2";

/// A candidate whose original gates failed, before any replacement gates run.
fn with_corrected_gate_failure(lab: bool, test: impl FnOnce(CookRequest, PathBuf)) {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("candidate");
        std::fs::create_dir(&target).unwrap();
        for args in [
            vec!["init", "--quiet", "-b", "main"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Homeboy Test"],
        ] {
            homeboy_test_support::git::run(&target, &args);
        }
        std::fs::write(target.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(target.join("tracked.txt"), "base\n").unwrap();
        for args in [
            vec!["add", "."],
            vec!["commit", "--quiet", "-m", "base"],
            vec!["checkout", "--quiet", "-b", "fix/8058"],
        ] {
            homeboy_test_support::git::run(&target, &args);
        }
        homeboy_test_support::git::run(
            &target,
            &["remote", "add", "origin", &target.to_string_lossy()],
        );
        let invalid_gate =
            crate::agent_task_gate::run_gate_command(&target, 0, INVALID_GATE).unwrap();
        assert_eq!(
            invalid_gate
                .failure_evidence
                .as_ref()
                .unwrap()
                .classification,
            crate::agent_task_gate::AgentTaskGateFailureClassification::GateDeclaration
        );
        std::fs::write(target.join("tracked.txt"), "promoted\n").unwrap();
        let mut options = batch_cook_options(
            "cook-corrected-gate",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.identity.initial_run_id = "run-corrected-gate".to_string();
        options.identity.initial_plan.tasks[0].executor.model =
            Some("openai/gpt-6.1-sol".to_string());
        options.workspace.to_worktree = "fixture@fix-8058".to_string();
        options.workspace.source_worktree_path = Some(target.clone());
        options.finalization.head = Some("fix/8058".to_string());
        options.finalization.no_finalize = false;
        options.gates.verify = vec![INVALID_GATE.to_string()];
        persist_initial_recipe(&options).unwrap();
        record_tracked_promotion_continuation(&options, &target);
        let run_id = &options.identity.initial_run_id;
        let patch_path = temp.path().join("candidate.patch");
        seed_candidate_commit_aggregate(
            run_id,
            &options.identity.initial_plan,
            &patch_path.with_extension("repo"),
        );
        let store = test_lifecycle_store();
        let mut aggregate = store.read_aggregate(run_id).unwrap();
        aggregate.totals.succeeded = 0;
        aggregate.totals.recoverable_candidates = 1;
        aggregate.outcomes[0].status =
            crate::agent_task::AgentTaskOutcomeStatus::CandidateRecoverable;
        let checkpoint = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        aggregate.outcomes[0].candidate = Some(
            serde_json::from_value(checkpoint.provenance["candidate_commit"].clone()).unwrap(),
        );
        aggregate.outcomes[0].artifacts.clear();
        std::fs::remove_file(&patch_path).unwrap();
        store
            .record_run_aggregate(run_id, &options.identity.initial_plan, &aggregate)
            .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            let task_id = &options.identity.initial_plan.tasks[0].task_id;
            *record.provider_executions_for_test() =
                vec![agent_task_lifecycle::ProviderExecutionEntry {
                    backend: "pi".to_string(),
                    model: Some("openai/gpt-6.1-sol".to_string()),
                    ..agent_task_lifecycle::ProviderExecutionEntry::for_test(
                        run_id,
                        task_id,
                        1,
                        agent_task_lifecycle::ProviderExecutionState::Failed,
                    )
                }];
        })
        .unwrap();
        let mut failed = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        failed.source.task_id = options.identity.initial_plan.tasks[0].task_id.clone();
        failed.verified_base.as_mut().unwrap().sha =
            homeboy_test_support::git::output(&target, &["rev-parse", "HEAD"]);
        failed.deterministic_gates = vec![invalid_gate];
        failed.normalize_gate_outcome();
        store
            .record_promotion(run_id, serde_json::to_value(&failed).unwrap())
            .unwrap();
        if lab {
            let recipe_store = CookRecipeStore::from_current_data_root().unwrap();
            let mut recipe = recipe_store.load_recipe(&options.identity.cook_id).unwrap();
            recipe.promotion_transport["attempt_dispatch"] = serde_json::json!({
                "kind": "lab", "runner_id": "replacement-placement-runner"
            });
            recipe_store.persist_recipe(&recipe).unwrap();
            let mut config = homeboy_core::defaults::load_config();
            config.retention.shared_store_reserve_bytes = u64::MAX;
            homeboy_core::defaults::save_config(&config).unwrap();
        }
        test(options, target);
    });
}

fn corrected_replacement_gates(run_id: &str, verify: &str) -> Result<AgentTaskPromotionReport> {
    regate_with_gates(
        run_id,
        VerifyGateOptions {
            verify: vec![verify.to_string()],
            ..Default::default()
        },
        "operator authorized corrected candidate-bound gates",
    )
}

#[test]
fn gate_feedback_refused_successor_leaves_cook_regateable() {
    use crate::agent_task_service::{recover_cook, CookRecoveryRequest, CookRecoveryStep};
    with_corrected_gate_failure(false, |options, _| {
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);
        let cook = &options.identity.cook_id;
        let source = &options.identity.initial_run_id;
        let retry = "refused-gate-feedback";
        let mut plan = options.identity.initial_plan.clone();
        plan.tasks[0].metadata["cook_loop"] =
            serde_json::json!({"kind": "deterministic-gate-feedback"});
        recipes
            .record_recipe_attempt(cook, 2, retry, &plan)
            .unwrap();
        store
            .submit_plan_with_runtime_admission(&plan, retry, |_| Ok(serde_json::json!({})))
            .unwrap();
        store.record_cook_attempt(cook, 2, retry).unwrap();
        let mut failed = review_form_aggregate(&plan);
        failed.totals.succeeded = 0;
        failed.totals.failed = 1;
        failed.outcomes[0] = crate::agent_task::AgentTaskOutcome {
            task_id: plan.tasks[0].task_id.clone(),
            status: crate::agent_task::AgentTaskOutcomeStatus::Failed,
            evidence_refs: vec![crate::agent_task::AgentTaskEvidenceRef {
                kind: "scheduler".into(),
                uri: "homeboy://agent-task/committed-harvest-preflight".into(),
                label: None,
            }],
            ..Default::default()
        };
        store.record_run_aggregate(retry, &plan, &failed).unwrap();
        let recovery = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(&recovery.run_id, source);
        assert_eq!(recovery.step, CookRecoveryStep::Regate);
        let (report, exit) = recover_cook(
            cook,
            CookRecoveryRequest {
                preflight: true,
                regate: true,
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(&report.run_id, source);
        assert_eq!(report.step, CookRecoveryStep::Regate);
        assert_eq!(
            store
                .read_record(retry)
                .unwrap()
                .provider_executions_consumed(),
            0
        );
    });
}

/// `cook-feedback --verify` replaces a gate that modified the candidate's files,
/// regates the same candidate and publishes it. `recover --regate --verify`
/// passes the same inputs to the same regate; its route is covered by
/// `failed_or_deferred_candidate_regates_with_operator_gates_and_publishes`.
#[test]
fn tracked_file_gate_amendment_rescues_the_same_candidate() {
    use crate::agent_task_gate::{placement, AgentTaskGateRevealPolicy, AgentTaskGateVisibility};
    use crate::agent_task_service as service;
    use service::{CookRecoveryPerformer, ExecutionStepMode};

    with_corrected_gate_failure(false, |options, target| {
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);
        let mut promotion = persisted_promotion_for_attempt(run).unwrap().unwrap();
        let candidate = promotion.candidate.clone().unwrap();
        let declared = "rm tracked.txt";
        let fixed = "test \"$(cat tracked.txt)\" = promoted";
        let mut recipe = recipes.load_recipe(cook).unwrap();
        recipe.gate_policy["verify"] = serde_json::json!([declared]);
        recipes.persist_recipe(&recipe).unwrap();

        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().join("lab");
        homeboy_test_support::git::run(
            &target,
            &[
                "worktree",
                "add",
                "--detach",
                path.to_str().unwrap(),
                &candidate.candidate_sha,
            ],
        );
        let context =
            homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                Some(run),
                "lab",
                "job",
                "homeboy",
                "reservation",
            )
            .unwrap();
        let gate = placement::execute_with_context(
            placement::LabGateRequest {
                schema: placement::LabGateRequestSchema::V2,
                preflight_only: false,
                toolchains: vec![],
                runner_id: "lab".into(),
                candidate: crate::agent_task_promotion::candidate_fingerprint(
                    path.to_str().unwrap(),
                )
                .unwrap(),
                index: 0,
                argv: vec!["sh".into(), "-c".into(), declared.into()],
                label: declared.into(),
                visibility: AgentTaskGateVisibility::Visible,
                reveal_policy: AgentTaskGateRevealPolicy::FullEvidence,
                environment: Default::default(),
                required_environment_features: vec![],
                package_artifacts: vec![],
                declared_plan: None,
                timeout_seconds: 30,
                no_progress_timeout_seconds: 30,
                candidate_subpath: None,
            },
            &path,
            &context,
        )
        .unwrap()
        .report;
        assert_eq!(
            gate.workspace_mutation.as_ref().unwrap().differing_paths,
            ["tracked.txt"]
        );
        promotion.deterministic_gates = vec![gate];
        promotion.normalize_gate_outcome();
        store
            .record_promotion(run, serde_json::to_value(&promotion).unwrap())
            .unwrap();
        let before = store.read_record(run).unwrap();
        let summary = service::cook_summary(&before);
        let why = summary.why_no_pr.unwrap();
        assert!(
            why.contains("modified tracked files (tracked.txt)"),
            "{why}"
        );

        let gates = VerifyGateOptions {
            verify: vec![fixed.into()],
            ..Default::default()
        };
        let origin = candidate_continuation::publication_origin(&target);
        let performer = candidate_continuation::PublishCandidate(Mutex::new(CaptureBackend {
            hydrate_run_id: Some(run.clone()),
            commit_real: true,
            push_real: true,
            ..Default::default()
        }));
        let admitted = std::sync::Arc::new(std::sync::Mutex::new(None));
        let capture = admitted.clone();
        service::with_scheduling_daemon_start(
            || Ok(()),
            || {
                service::with_recovery_step_submit_for_test(
                    move |intent| {
                        *capture.lock().unwrap() = Some(intent.mode.clone());
                        Ok("fixture-job".into())
                    },
                    || {
                        let receipt =
                            service::submit_cook_gate_feedback(cook, None, gates.clone()).unwrap();
                        let report = published_review_feedback::dispatch_feedback(&receipt);
                        assert_eq!(report["step"]["kind"], "regate", "{report}");
                    },
                );
            },
        );
        let Some(ExecutionStepMode::Recovery { regate, .. }) = admitted.lock().unwrap().take()
        else {
            panic!("feedback must admit a regate, not a provider attempt");
        };
        assert_eq!(regate.gates, Some(gates));
        let (result, code) = performer.regate(run, &regate).unwrap();
        assert_eq!(code, 0, "{result}");
        assert_eq!(result["status"], "draft_published", "{result}");
        let backend = performer.0.lock().unwrap();
        assert!(backend.created);
        assert!(
            backend.body.contains("Gate-policy amendment"),
            "{}",
            backend.body
        );
        candidate_continuation::assert_published_candidate(
            &target,
            origin.path(),
            &backend,
            &promotion,
        );
        let latest = persisted_promotion_for_attempt(run).unwrap().unwrap();
        assert_eq!(latest.candidate, Some(candidate));
        assert!(latest.applied_with_passing_verdict());
        let after = store.read_record(run).unwrap();
        assert_eq!(
            after.provider_executions_consumed(),
            before.provider_executions_consumed()
        );
        assert_eq!(
            after.state(),
            homeboy_lifecycle_contract::RunExecutionState::Succeeded
        );
        let recipe = recipes.load_recipe(cook).unwrap();
        assert_eq!(recipe.attempts.len(), 1);
        assert_eq!(recipe.gate_policy["verify"], serde_json::json!([fixed]));
        let amendments = recipe.gate_policy["amendments"].as_array().unwrap();
        assert_eq!(amendments.len(), 1);
        assert_eq!(amendments[0]["old_commands"], serde_json::json!([declared]));
        assert_eq!(amendments[0]["new_commands"], serde_json::json!([fixed]));
    });
}

fn persist_deferred_fixture(run_id: &str) {
    let mut promotion = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
    promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable);
    for gate in &mut promotion.deterministic_gates {
        gate.status = crate::agent_task_gate::AgentTaskGateStatus::Unavailable;
        gate.failure_evidence = None;
        gate.exit_code = 1;
    }
    promotion.normalize_gate_outcome();
    test_lifecycle_store()
        .record_promotion(run_id, serde_json::to_value(promotion).unwrap())
        .unwrap();
}

/// #20397: two gates passed and the third never executed because the Lab
/// transport was unavailable, so the candidate is `gate_environment_unavailable`.
fn persist_lab_transport_unavailable_fixture(
    run_id: &str,
    target: &std::path::Path,
) -> AgentTaskPromotionReport {
    use crate::agent_task_gate::AgentTaskGateStatus;
    let mut original = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
    let passed = |index| crate::agent_task_gate::run_gate_command(target, index, "true").unwrap();
    let mut unavailable = passed(2);
    // Historical reports recorded even this runner non-execution as red.
    unavailable.status = AgentTaskGateStatus::Failed;
    unavailable.stdout.clear();
    unavailable.failure_evidence = None;
    unavailable.lab_receipt = Some(serde_json::json!({
        "schema": crate::agent_task_gate::placement::LAB_GATE_DISPOSITION_SCHEMA,
        "executed": false,
        "diagnostic": {"code": "runner.lab_transport_failure", "stage": "admission"},
    }));
    original.deterministic_gates = vec![passed(0), passed(1), unavailable];
    original.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
    test_lifecycle_store()
        .record_promotion(run_id, serde_json::to_value(&original).unwrap())
        .unwrap();
    let read = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
    assert_eq!(
        read.status,
        AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
    );
    read
}

/// #20397: a green `recover --regate` of all three gates is accepted as
/// replacement proof and publishes the candidate in the same recovery.
#[test]
fn regate_after_lab_transport_failure_accepts_green_proof_and_publishes() {
    use crate::agent_task_service::{recover_cook, CookRecoveryRequest, CookRegateInputs};
    with_corrected_gate_failure(false, |options, target| {
        let run_id = &options.identity.initial_run_id;
        persist_lab_transport_unavailable_fixture(run_id, &target);

        let (published, exit) = recover_cook(
            run_id,
            CookRecoveryRequest {
                regate: true,
                regate_inputs: CookRegateInputs {
                    gates: Some(VerifyGateOptions {
                        verify: vec![
                            "test \"$(cat tracked.txt)\" = promoted".to_string(),
                            "true".to_string(),
                            "true".to_string(),
                        ],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{published:#?}");
        assert!(published.failure.is_none(), "{published:#?}");
        assert_eq!(
            published.result.as_ref().unwrap()["published_run"],
            run_id.as_str()
        );
        let promotion = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        assert!(promotion.applied_with_passing_verdict(), "{promotion:#?}");
        assert_eq!(promotion.deterministic_gates.len(), 3);
        assert_eq!(
            promotion.provenance["replacement_gate_proof"]["original_history"]["status"],
            "gate_environment_unavailable"
        );
    });
}

/// #20461: a declared gate fails, and `recover --regate --reason` reruns it
/// green while the Cook's own pass still holds the first run's red report.
/// That pass's finalization publishes the regate's verdict instead of ending
/// the Cook `gate_failed` on the first run's red gate.
#[test]
fn failed_gate_then_green_regate_publishes() {
    use crate::agent_task_service::{recover_cook, CookRecoveryRequest, CookRegateInputs};
    with_corrected_gate_failure(false, |options, target| {
        let run_id = &options.identity.initial_run_id;
        // An ignored path: creating it repairs the gate without changing the
        // candidate tree.
        let marker = target.join("target/runner-repaired");
        let flaky = "test -f target/runner-repaired".to_string();
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
        recipe.gate_policy["verify"] = serde_json::json!([flaky]);
        recipes.persist_recipe(&recipe).unwrap();
        let mut failed = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        failed.deterministic_gates =
            vec![crate::agent_task_gate::run_gate_command(&target, 0, &flaky).unwrap()];
        failed.normalize_gate_outcome();
        assert_eq!(
            failed.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        );
        test_lifecycle_store()
            .record_promotion(run_id, serde_json::to_value(&failed).unwrap())
            .unwrap();

        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "").unwrap();
        let (regated, exit) = recover_cook(
            run_id,
            CookRecoveryRequest {
                regate: true,
                regate_inputs: CookRegateInputs {
                    interrupted_rerun_authorization: Some("runner repaired".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{regated:#?}");
        assert!(persisted_promotion_for_attempt(run_id)
            .unwrap()
            .unwrap()
            .applied_with_passing_verdict());

        let finalized = std::cell::RefCell::new(Vec::new());
        let mut side_effects = CookSideEffects::for_test(
            |_, _, _| unreachable!("publication does not promote"),
            |_, _, _, promotion| {
                finalized.borrow_mut().push(promotion.clone());
                Ok(serde_json::json!({
                    "status": "review_ready",
                    "pr_number": 20461,
                    "pr_url": "https://github.com/Extra-Chill/homeboy/pull/20461",
                }))
            },
        );
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut attempts = Vec::new();
        let report = super::super::cook_delivery::ensure_published(
            &mut super::super::cook_delivery::CookDeliveryContext {
                store: &recipes,
                lifecycle_store: &test_lifecycle_store(),
                options: &options,
                side_effects: &mut side_effects,
                observer: None,
                cook_id: &options.identity.cook_id,
                run_id,
                attempt: 1,
                attempts: &mut attempts,
            },
            failed,
        )
        .expect("finalization");

        assert_eq!(report.exit_code, 0, "{:#?}", report.value);
        assert_eq!(report.value.status, CookStatus::ReviewReady);
        drop(side_effects);
        let finalized = finalized.into_inner();
        assert_eq!(finalized.len(), 1, "the candidate publishes once");
        assert!(finalized[0].finalization_eligible(), "{:#?}", finalized[0]);
    });
}

/// #20397: while the regate's gates ran, the Cook's continuation re-verified
/// the same candidate and recorded its green verdict. The regate's green
/// 3/3 proof is accepted rather than refused as a proof for a candidate whose
/// verification "did not fail, defer or stay incomplete", and the candidate's
/// recorded verdict is what publication reads.
#[test]
fn replacement_proof_accepts_candidate_reverified_green_while_regate_ran() {
    with_corrected_gate_failure(false, |options, target| {
        let run_id = &options.identity.initial_run_id;
        let original = persist_lab_transport_unavailable_fixture(run_id, &target);
        let mut green = original.clone();
        green.deterministic_gates = (0..3)
            .map(|index| crate::agent_task_gate::run_gate_command(&target, index, "true").unwrap())
            .collect();
        green.normalize_gate_outcome();
        assert_eq!(green.status, AgentTaskPromotionStatus::Applied);
        // The concurrent continuation's resume persists its green verdict.
        test_lifecycle_store()
            .record_promotion(run_id, serde_json::to_value(&green).unwrap())
            .unwrap();

        let accepted = super::super::record_replacement_gate_proof(
            run_id,
            green.clone(),
            crate::agent_task_service::ReplacementGateProofKind::Declared,
            "operator regate after runner reconnect".to_string(),
        )
        .expect("a green proof of the same unjudged candidate is accepted");
        assert!(accepted.applied_with_passing_verdict(), "{accepted:#?}");
        let proof = crate::agent_task_service::candidate_proof(run_id)
            .expect("the candidate is publishable without another gate pass");
        assert_eq!(
            proof.gates,
            crate::agent_task_service::CandidateGateProof::Declared
        );
        assert!(proof.promotion.applied_with_passing_verdict());
    });
}

#[test]
fn recover_refuses_to_repeat_a_wall_clock_timeout_without_a_raised_budget() {
    use crate::agent_task_service::{recover_cook, CookRecoveryRequest, CookRegateInputs};
    with_corrected_gate_failure(false, |options, _| {
        let run_id = &options.identity.initial_run_id;
        persist_deferred_fixture(run_id);
        let mut promotion = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        let gate = &mut promotion.deterministic_gates[0];
        gate.termination = crate::agent_task_gate::AgentTaskGateTermination::TimedOut;
        gate.timeout = Some(crate::agent_task_gate::GateTimeoutEvidence::new(
            Duration::from_secs(3600),
            crate::agent_task_gate::GateTimeoutSource::Flag,
            Duration::from_secs(3603),
        ));
        promotion.normalize_gate_outcome();
        test_lifecycle_store()
            .record_promotion(run_id, serde_json::to_value(promotion).unwrap())
            .unwrap();

        for (regate, seconds) in [(false, None), (true, None), (true, Some(3600))] {
            let error = recover_cook(
                run_id,
                CookRecoveryRequest {
                    regate,
                    regate_inputs: CookRegateInputs {
                        gate_timeout_seconds: seconds,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &ReplacementOnlyRecoveryPerformer,
            )
            .unwrap_err();
            assert!(
                error.message.contains("without a higher limit"),
                "{error:?}"
            );
            assert!(
                error.message.contains("--gate-timeout-seconds 7206"),
                "{error:?}"
            );
        }
        let (_, exit) = recover_cook(
            run_id,
            CookRecoveryRequest {
                preflight: true,
                regate: true,
                regate_inputs: CookRegateInputs {
                    gate_timeout_seconds: Some(3601),
                    ..Default::default()
                },
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0);
    });
}

/// #19427: the provider committed a candidate, then gate dispatch failed with a
/// Lab transport error before promotion persisted. The attempt keeps its
/// candidate but has no promotion; recovery must re-gate that attempt instead
/// of refusing with "no candidate-bearing attempt" or planning a rearm.
#[test]
fn stranded_candidate_after_gate_transport_failure_selects_regate() {
    with_corrected_gate_failure(false, |options, target| {
        let run = &options.identity.initial_run_id;
        let cook = &options.identity.cook_id;
        let candidate = persisted_promotion_for_attempt(run)
            .unwrap()
            .unwrap()
            .provenance["candidate_commit"]
            .clone();
        agent_task_lifecycle::rewrite_record_for_test(run, |record| {
            *record.candidate_for_test() = Some(serde_json::from_value(candidate.clone()).unwrap());
            record.cook_delivery_for_test().artifacts_mut().promotion = None;
            record.controller_record_for_test().failure = Some(crate::agent_task_lifecycle::CookControllerFailure::new(serde_json::json!({
                "status": "failed",
                "code": "ValidationInvalidArgument",
                "message": "Lab gate transport did not produce verified passing evidence: Invalid argument 'at_file': failed to upload file",
            })));
        })
        .unwrap();
        assert!(persisted_promotion_for_attempt(run).unwrap().is_none());
        let record = test_lifecycle_store().read_record(run).unwrap();
        assert!(super::super::cook_promotion::stranded_gate_candidate(
            &record
        ));

        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(
            plan.step,
            crate::agent_task_service::CookRecoveryStep::Regate,
            "{plan:#?}"
        );
        let (report, exit) = crate::agent_task_service::recover_cook(
            cook,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                preflight: true,
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .expect("a committed candidate without a promotion is re-gateable");
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(report.run_id, *run);
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );

        // Performing the regate runs the recorded gates on the recorded
        // candidate, persisting the promotion the transport failure never
        // wrote; the operator's replacement then passes as an authorized
        // replacement proof, not as the declared gates.
        let recipe_store = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipe_store.load_recipe(cook).unwrap();
        recipe.finalization["to_worktree"] = serde_json::json!(target.display().to_string());
        recipe_store.persist_recipe(&recipe).unwrap();
        homeboy_test_support::git::output(&target, &["checkout", "--", "tracked.txt"]);
        let (performed, exit) = crate::agent_task_service::recover_cook(
            cook,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                regate_inputs: crate::agent_task_service::CookRegateInputs {
                    gates: Some(VerifyGateOptions {
                        verify: vec!["test \"$(cat tracked.txt)\" = promoted".to_string()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .expect("regate runs the recorded candidate's gates");
        assert_eq!(exit, 0, "{performed:#?}");
        assert_eq!(performed.run_id, *run);
        assert!(performed.failure.is_none(), "{performed:#?}");
        let promotion = persisted_promotion_for_attempt(run)
            .unwrap()
            .expect("the regate persists the promotion");
        assert_eq!(
            promotion
                .candidate
                .as_ref()
                .map(|c| c.candidate_sha.as_str()),
            candidate["candidate_sha"].as_str()
        );
        assert!(promotion.applied_with_passing_verdict(), "{promotion:#?}");
        assert!(promotion.provenance["replacement_gate_proof"]["operator_authorization"]
            .as_str()
            .is_some_and(|authorization| authorization
                .contains("replaced the declared verify commands with: `test \"$(cat tracked.txt)\" = promoted`")),
            "{promotion:#?}");
    });
}

fn regate_refusal(id: &str, next: &str) -> String {
    let (report, code) = crate::recovery_action::execute(
        id,
        serde_json::from_value(
            serde_json::json!({"regate": true, "gate_placement": {"kind": "local"}}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(code, 1, "{report:#}");
    assert_eq!(report["failure"]["next_command"], next);
    let message = report["failure"]["message"].as_str().unwrap();
    assert!(message.contains(next), "{message}");
    message.to_string()
}

#[test]
fn regate_refusal_names_live_successor_attempt_and_owner() {
    with_corrected_gate_failure(false, |options, _| {
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);
        let cook = &options.identity.cook_id;
        let run = "retry-live-regate";
        let mut recipe = recipes.load_recipe(cook).unwrap();
        let mut later = recipe.attempts[0].clone();
        later.attempt = 2;
        later.run_id = run.into();
        recipe.attempts.push(later);
        recipes.persist_recipe(&recipe).unwrap();
        agent_task_lifecycle::submit_plan_in_store(
            &store,
            &options.identity.initial_plan,
            Some(run),
        )
        .unwrap();
        store.record_cook_attempt(cook, 2, run).unwrap();
        agent_task_lifecycle::mark_running_in_store(&store, run).unwrap();

        let message = regate_refusal(cook, &format!("homeboy agent-task status {run} --watch"));
        assert!(
            message.contains(&format!("attempt `{run}` is in flight")),
            "{message}"
        );
        assert!(message.contains("phase `running`"), "{message}");
        assert!(
            message.contains(&format!("owner pid {}", std::process::id())),
            "{message}"
        );
    });
}

#[test]
fn regate_refusal_names_cancellation_fence() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let options =
            batch_cook_options("fenced-regate", Arc::new(AcceptedDetachedAttemptDispatcher));
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        persist_initial_recipe(&options).unwrap();
        agent_task_lifecycle::submit_plan_in_store(
            &store,
            &options.identity.initial_plan,
            Some(run),
        )
        .unwrap();
        store.record_cook_attempt(cook, 1, run).unwrap();
        agent_task_lifecycle::persist_cook_cancellation_fence(
            &store,
            cook,
            "test-operator",
            Some("stop work"),
        )
        .unwrap();
        let fence = store
            .read_cook_index(cook)
            .unwrap()
            .cancellation_fence
            .unwrap();

        let message = regate_refusal(cook, &format!("homeboy agent-task status {cook} --full"));
        assert!(
            message.contains("fenced by a cancellation from `test-operator`"),
            "{message}"
        );
        assert!(
            message.contains(fence["cancelled_at"].as_str().unwrap()),
            "{message}"
        );
        assert!(message.contains("stop work"), "{message}");
    });
}

#[test]
fn regate_refusal_names_held_promotion_claim() {
    with_corrected_gate_failure(false, |options, _| {
        let store = test_lifecycle_store();
        let run = &options.identity.initial_run_id;
        let key = format!("promote:{run}");
        let agent_task_lifecycle::ClaimOutcome::Acquired(_lease) =
            agent_task_lifecycle::claim_cook_operation_in_store(
                &store,
                run,
                &key,
                std::time::Duration::from_secs(60),
            )
            .unwrap()
        else {
            panic!("expected to acquire the promotion claim");
        };
        let claim = store.operation_claim(run, &key).unwrap().unwrap();

        let message = regate_refusal(run, &format!("homeboy agent-task reconcile {run} --apply"));
        assert!(
            message.contains("held promotion claim (holder `cook`"),
            "{message}"
        );
        assert!(
            message.contains(claim.lease_deadline.as_deref().unwrap()),
            "{message}"
        );
    });
}

/// #19108: while the promoted candidate's gates still run under a live,
/// heartbeating owner, recovery plans no step and `recover --regate` refuses
/// with a pointer to the live gate instead of starting a second gate run.
/// Once the gate phase ends, the candidate is recoverable again.
#[test]
fn live_gate_owner_refuses_regate_and_plans_no_recovery() {
    with_corrected_gate_failure(false, |options, _| {
        let run = &options.identity.initial_run_id;
        let cook = &options.identity.cook_id;
        let store = test_lifecycle_store();
        let mut promotion = persisted_promotion_for_attempt(run).unwrap().unwrap();
        promotion.status = AgentTaskPromotionStatus::VerificationPending;
        store
            .record_promotion(run, serde_json::to_value(promotion).unwrap())
            .unwrap();
        agent_task_lifecycle::record_promotion_progress_in_store(
            &store,
            run,
            "gate",
            Some("cargo check"),
            Some("gate process started"),
            None,
        )
        .unwrap();
        let record = store.read_record(run).unwrap();
        assert!(agent_task_lifecycle::live_gate_owner(&record).is_some());

        let plan = crate::agent_task_service::plan_cook_recovery(run).unwrap();
        match &plan.step {
            crate::agent_task_service::CookRecoveryStep::None { reason } => {
                assert!(
                    reason.starts_with("gating: gate `cargo check` running"),
                    "{reason}"
                );
                assert!(reason.contains("--watch"), "{reason}");
            }
            step => panic!("a live gate plans no recovery, got {step:?}"),
        }
        let regate = || {
            crate::agent_task_service::recover_cook(
                cook,
                crate::agent_task_service::CookRecoveryRequest {
                    regate: true,
                    ..Default::default()
                },
                &ReplacementOnlyRecoveryPerformer,
            )
        };
        let refused = regate().expect_err("regate over a live gate");
        assert!(
            refused.message.contains("gates are still running"),
            "{}",
            refused.message
        );
        assert_eq!(refused.details["live_gate"]["run_id"], run.as_str());
        assert!(refused.details["live_gate"]["status_command"]
            .as_str()
            .is_some_and(|command| command.ends_with("--watch")));

        // The gate phase ends: nothing is gating any more.
        agent_task_lifecycle::record_promotion_progress_in_store(
            &store, run, "terminal", None, None, None,
        )
        .unwrap();
        let record = store.read_record(run).unwrap();
        assert!(agent_task_lifecycle::live_gate_owner(&record).is_none());
        let plan = crate::agent_task_service::plan_cook_recovery(run).unwrap();
        assert!(
            !matches!(
                &plan.step,
                crate::agent_task_service::CookRecoveryStep::None { reason }
                    if reason.starts_with("gating")
            ),
            "{plan:?}"
        );
    });
}

#[test]
fn recover_selects_regate_only_for_unjudged_complete_candidates() {
    use crate::agent_task_gate::AgentTaskGateStatus as Gate;
    use crate::agent_task_service::{CookRecoveryRequest, CookRecoveryStep};
    with_corrected_gate_failure(false, |options, _| {
        let run = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        // Planning and preflight only read, so each status is recorded over
        // the last one on the same candidate.
        for (status, expected) in [
            (Gate::Unavailable, CookRecoveryStep::Regate),
            (Gate::Deferred, CookRecoveryStep::Regate),
            (Gate::Skipped, CookRecoveryStep::Regate),
            (Gate::Failed, CookRecoveryStep::Continue { rearm: false }),
        ] {
            let mut promotion = persisted_promotion_for_attempt(run).unwrap().unwrap();
            promotion.deterministic_gates[0].status = status;
            promotion.normalize_gate_outcome();
            store
                .record_promotion(run, serde_json::to_value(promotion).unwrap())
                .unwrap();
            let plan = crate::agent_task_service::plan_cook_recovery(run).unwrap();
            assert_eq!(plan.step, expected, "{status:?}");
            let context = crate::agent_task_service::cook_failure_context(
                &options.identity.cook_id,
                Some(run),
                &plan.status,
            )
            .unwrap();
            assert_eq!(context.recovery_step, Some(expected.clone()), "{status:?}");
            if expected == CookRecoveryStep::Regate {
                assert!(
                    context
                        .next_actions
                        .iter()
                        .any(|action| action.action == "regate"),
                    "{status:?}"
                );
                let (report, exit) = crate::agent_task_service::recover_cook(
                    run,
                    CookRecoveryRequest {
                        preflight: true,
                        ..Default::default()
                    },
                    &ReplacementOnlyRecoveryPerformer,
                )
                .unwrap();
                assert_eq!(exit, 0, "{status:?}");
                assert_eq!(report.step, CookRecoveryStep::Regate, "{status:?}");
            }
        }
    });
}

/// #19788: a recovery step that reproduces the identical deterministic gate
/// blocker on the identical candidate is not offered or admitted again.
/// `recover` names the blocker, the attempts that repeated it and the operator
/// action; status stops advertising `recover`; `--replace --reason` admits it once more.
#[test]
fn recover_stops_when_recovery_reproduces_the_same_deterministic_blocker() {
    use crate::agent_task_service::{CookRecoveryRequest, CookRecoveryStep};
    struct AdmittingPerformer(std::sync::atomic::AtomicUsize);
    impl crate::agent_task_service::CookRecoveryPerformer for AdmittingPerformer {
        fn admit_step(
            &self,
            _: &crate::agent_task_service::CookRecoveryReport,
            _: &crate::agent_task_service::CookRecoveryOverrides,
        ) -> Result<Option<Value>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(serde_json::json!({"status": "admitted"})))
        }
        fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn retry(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
        fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
            unreachable!()
        }
    }
    with_corrected_gate_failure(false, |options, _| {
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        let performer = AdmittingPerformer(Default::default());
        let admitted = || performer.0.load(std::sync::atomic::Ordering::SeqCst);
        let recover = |request| crate::agent_task_service::recover_cook(cook, request, &performer);

        let (first, exit) = recover(CookRecoveryRequest::default()).unwrap();
        assert_eq!(exit, 0, "{first:#?}");
        assert_eq!(first.step, CookRecoveryStep::Continue { rearm: false });
        assert_eq!(admitted(), 1);
        // Until the admitted step re-runs the gates, nothing was reproduced.
        let plan = crate::agent_task_service::plan_cook_recovery(cook).unwrap();
        assert_eq!(
            plan.step,
            CookRecoveryStep::Continue { rearm: false },
            "{plan:?}"
        );

        // The continuation gates the same candidate and fails the same gate.
        let mut promotion =
            serde_json::to_value(persisted_promotion_for_attempt(run).unwrap().unwrap()).unwrap();
        promotion["deterministic_gates"][0]["elapsed_ms"] = serde_json::json!(4321);
        store.record_promotion(run, promotion).unwrap();

        let (second, exit) = recover(CookRecoveryRequest::default()).unwrap();
        assert_eq!(exit, 1, "{second:#?}");
        assert_eq!(
            admitted(),
            1,
            "the reproduced blocker is not recovered again"
        );
        let CookRecoveryStep::Blocked { attempts, .. } = &second.step else {
            panic!("a reproduced deterministic blocker must stop recovery: {second:#?}");
        };
        assert_eq!(attempts, &vec![run.clone()]);
        let failure = second.failure.as_ref().unwrap();
        assert_eq!(failure["code"], "agent_task.recovery_no_progress");
        assert_eq!(failure["details"]["attempts"], serde_json::json!([run]));
        assert!(failure["details"]["blocker"]
            .as_str()
            .is_some_and(|blocker| !blocker.is_empty()));
        assert!(failure["details"]["operator_action"]
            .as_str()
            .unwrap()
            .contains("--replace --reason"));

        let context =
            crate::agent_task_service::cook_failure_context(cook, Some(run), &second.status)
                .unwrap();
        assert_eq!(context.recovery_step, Some(second.step.clone()));
        for actions in [&context.legal_actions, &context.next_actions] {
            assert!(
                !actions
                    .iter()
                    .any(|action| action.command.contains(" recover ")),
                "{actions:?}"
            );
        }

        let (unblocked, exit) = recover(CookRecoveryRequest {
            unblock: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(exit, 0, "{unblocked:#?}");
        assert_eq!(admitted(), 2);
    });
}

#[test]
fn post_agent_failure_recovers_existing_candidate_through_gates_and_publication() {
    use crate::agent_task_service::{CookRecoveryRequest, CookRecoveryStep};

    with_corrected_gate_failure(false, |options, _| {
        let run_id = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
        recipe.gate_policy["verify"] =
            serde_json::json!(["test \"$(cat tracked.txt)\" = promoted"]);
        recipes.persist_recipe(&recipe).unwrap();
        // A transport error after provider work must preserve the candidate
        // and persist its recoverable outcome before status reads the record.
        store
            .mutate_record(run_id, |record| {
                record.set_state_for_test(RunExecutionState::Failed);
                true
            })
            .unwrap();
        agent_task_lifecycle::record_pre_execution_failure_in_store(
            &store,
            run_id,
            &options.identity.initial_plan,
            "transport_dispatch",
            &Error::internal_unexpected("gate launch failed after the agent ran")
                .with_retryable(true),
        )
        .unwrap();
        let record = store.read_record(run_id).unwrap();
        assert_eq!(record.state(), RunExecutionState::CandidateRecoverable);
        let status = crate::orchestration::project_in_store(&store, &record).unwrap();
        assert_eq!(status.phase.as_deref(), Some("candidate_recoverable"));

        let plan = crate::agent_task_service::plan_cook_recovery(run_id).unwrap();
        assert_ne!(plan.status, "pre_execution_failure");
        assert_eq!(plan.step, CookRecoveryStep::Regate);

        let (report, exit) = crate::agent_task_service::recover_cook(
            run_id,
            CookRecoveryRequest::default(),
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(report.step, CookRecoveryStep::Regate);
        assert_eq!(report.result.unwrap()["published_run"], run_id.as_str());
        let promotion = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        assert!(promotion.finalization_eligible());
        assert!(promotion.provenance["replacement_gate_proof"].is_object());
    });
}

#[test]
fn operator_attempt_cancel_preserves_earlier_candidate_for_recovery() {
    with_corrected_gate_failure(false, |options, _| {
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(cook).unwrap();
        let mut later = recipe.attempts[0].clone();
        later.attempt = 2;
        later.run_id = "cancelled-later-attempt".into();
        agent_task_lifecycle::submit_plan_in_store(
            &store,
            &crate::agent_task_schedule::AgentTaskPlan::new("queued-regate", Vec::new()),
            Some(&later.run_id),
        )
        .unwrap();
        store
            .rewrite_record_for_test(&later.run_id, |record| {
                record.set_cook_id_for_test(cook);
                true
            })
            .unwrap();
        recipe.attempts.push(later.clone());
        recipes.persist_recipe(&recipe).unwrap();
        let index = store.record_cook_attempt(cook, 2, &later.run_id).unwrap();
        // The later cancelled record has no candidate of its own.
        agent_task_lifecycle::rewrite_record_for_test(&index.latest_run_id, |record| {
            *record.cook_delivery_for_test() = Default::default();
        })
        .unwrap();
        use homeboy_control_plane_contract::{
            ControlPlaneActionRequest, RunId, CONTROL_PLANE_ACTION_REQUEST_SCHEMA,
            CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA,
        };
        let service = crate::orchestration::OrchestrationService::new(
            crate::orchestration::LifecycleStoreLookup::new(store.clone()),
        );
        let request: ControlPlaneActionRequest = serde_json::from_value(serde_json::json!({
            "schema": CONTROL_PLANE_ACTION_REQUEST_SCHEMA,
            "effect_id": "test:cancel-second-attempt",
            "action": "cancel",
            "idempotency_key": "cancel-second-attempt",
            "actor": "test",
            "parameters": {
                "schema": CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA,
                "data": {"reason": "operator stop"}
            },
            "confirmed": true
        }))
        .unwrap();
        let cancelled = service
            .execute_action(&RunId::new(&later.run_id).unwrap(), &request)
            .unwrap();
        assert_eq!(cancelled.result.data["cook_id"], cook.as_str());
        assert_eq!(cancelled.result.data["cook_stopped"], false);
        assert!(cancelled
            .message
            .as_deref()
            .unwrap()
            .contains("does not automatically retry"));
        assert!(store
            .read_cook_index(cook)
            .unwrap()
            .cancellation_fence
            .is_none());
        let candidate = store.read_record(run).unwrap();
        assert_eq!(
            candidate.state(),
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable
        );
        assert!(candidate.metadata().get("candidate_retirement").is_none());
        assert_eq!(
            crate::agent_task_service::plan_cook_recovery(cook)
                .unwrap()
                .run_id,
            *run
        );
        let (report, exit) = crate::agent_task_service::recover_cook(
            cook,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                preflight: true,
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(report.run_id, *run);
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );
    });
}

/// `workflow cancel` cancels each fanout child's Cook by ID; the mission fence
/// must leave its existing candidate reachable through `recover --regate`.
#[test]
fn mission_cancel_keeps_candidate_regate_admissible() {
    with_corrected_gate_failure(false, |options, _| {
        let cook = &options.identity.cook_id;
        let run = &options.identity.initial_run_id;
        let store = test_lifecycle_store();
        agent_task_lifecycle::cancel_run_in_store(
            &store,
            cook,
            Some("workflow Cook step cancelled"),
        )
        .unwrap();
        assert!(store
            .read_cook_index(cook)
            .unwrap()
            .cancellation_fence
            .is_some());
        assert_eq!(
            store.read_record(run).unwrap().state(),
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable
        );
        let (report, exit) = crate::agent_task_service::recover_cook(
            cook,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                preflight: true,
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(report.run_id, *run);
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );
    });
}

/// #19776: one verify step. `recover --regate --verify` re-verifies an
/// applied candidate whether its original gates failed or deferred, with no
/// external-proof authorization: the supplied commands are the operator
/// authorization the replacement proof records, and the candidate publishes.
#[test]
fn failed_or_deferred_candidate_regates_with_operator_gates_and_publishes() {
    for deferred in [false, true] {
        with_corrected_gate_failure(false, |options, target| {
            let run_id = &options.identity.initial_run_id;
            if deferred {
                persist_deferred_fixture(run_id);
            }
            let gate_file = target.parent().unwrap().join("replacement.sh");
            std::fs::write(&gate_file, "test \"$(cat tracked.txt)\" = promoted").unwrap();
            // The CLI snapshots --verify-file before handing this exact request
            // to the service.
            let command = std::fs::read_to_string(gate_file).unwrap();
            let (report, exit) = crate::agent_task_service::recover_cook(
                run_id,
                crate::agent_task_service::CookRecoveryRequest {
                    regate: true,
                    regate_inputs: crate::agent_task_service::CookRegateInputs {
                        gates: Some(VerifyGateOptions {
                            verify: vec![command.clone()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &ReplacementOnlyRecoveryPerformer,
            )
            .unwrap();
            assert_eq!(exit, 0, "deferred={deferred}: {report:?}");
            assert_eq!(
                report.step,
                crate::agent_task_service::CookRecoveryStep::Regate,
                "deferred={deferred}"
            );
            assert_eq!(
                report.result.as_ref().unwrap()["status"],
                "review_ready",
                "deferred={deferred}"
            );
            let stored = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
            assert!(stored.finalization_eligible(), "deferred={deferred}");
            assert_eq!(
                stored.provenance["replacement_gate_proof"]["kind"],
                "replaced"
            );
            let authorization = stored.provenance["replacement_gate_proof"]
                ["operator_authorization"]
                .as_str()
                .unwrap_or_default();
            assert!(
                authorization.contains(&format!("`{command}`")),
                "deferred={deferred}: {authorization}"
            );
            let recipe_store = CookRecipeStore::from_current_data_root().unwrap();
            let store = test_lifecycle_store();
            let mut backend = CaptureBackend {
                hydrate_run_id: Some(run_id.clone()),
                ..Default::default()
            };
            let runtime = CookRuntime::with_finalizer(
                Arc::new(UnusedExecutor),
                &recipe_store,
                &store,
                |store, options, run_id, promotion| {
                    publish_cook_candidate(
                        run_id,
                        CookPublication::Automatic(options, promotion),
                        &mut backend,
                        CookStores {
                            recipe: &recipe_store,
                            lifecycle: store,
                        },
                    )
                },
                &noop_cook_progress_observer,
            );
            let result =
                CookService::run(options, runtime.replay_keeping_recorded_transport()).unwrap();
            assert_eq!(
                result.value.status.as_str(),
                "draft_published",
                "deferred={deferred}: {:#?}",
                result.value
            );
            assert_eq!(backend.create_count, 1, "deferred={deferred}");
        });
    }
}

/// #18315: a regate whose fresh gates fail is the latest gate run in the
/// recover report and the persisted promotion status reads, not the stale
/// deferred receipt it replaced; that receipt stays in promotion history.
#[test]
fn failing_regate_is_the_latest_gate_run_not_the_stale_receipt() {
    with_corrected_gate_failure(false, |options, _| {
        let run_id = &options.identity.initial_run_id;
        persist_deferred_fixture(run_id);
        let stale = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        let command = "test \"$(cat tracked.txt)\" != promoted";
        let (report, exit) = crate::agent_task_service::recover_cook(
            run_id,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                regate_inputs: crate::agent_task_service::CookRegateInputs {
                    gates: Some(VerifyGateOptions {
                        verify: vec![command.to_string()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_ne!(exit, 0, "{report:#?}");
        assert_eq!(
            report.failure.as_ref().unwrap()["code"],
            "agent_task.regate_gates_not_passing"
        );
        let result = report.result.as_ref().unwrap();
        assert_eq!(
            result["deterministic_gates"][0]["invocation"]["command"],
            command
        );

        let latest = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        assert_eq!(
            latest.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        );
        assert_eq!(
            latest.deterministic_gates[0]
                .invocation()
                .unwrap()
                .reviewer_command(),
            command
        );
        assert_ne!(latest.deterministic_gates, stale.deterministic_gates);
        // Exercise the same persisted reader as `agent-task status`, not just
        // the recovery response: the old unavailable verdict must be gone.
        let store = test_lifecycle_store();
        let record = store.read_record(run_id).unwrap();
        let status = crate::orchestration::project_in_store(&store, &record).unwrap();
        assert!(status.gates.iter().any(|gate| gate.state == "failed"));
        assert!(!status.gates.iter().any(|gate| gate.state == "unavailable"));
        let run = &latest.provenance["regate_gate_run"];
        assert_eq!(run["commands"][0], command);
        assert_eq!(
            run["superseded_gate_run"]["status"],
            "gate_environment_unavailable"
        );
        assert!(latest.provenance.get("replacement_gate_proof").is_none());
        let record = test_lifecycle_store().read_record(run_id).unwrap();
        let history = crate::agent_task_service::recorded_promotion_history(record.cook_delivery())
            .unwrap()
            .unwrap();
        assert!(history
            .iter()
            .any(|promotion| promotion["status"] == "gate_environment_unavailable"));
        assert!(replacement_gate_fence(run_id).is_null());
    });
}

/// #19701: a Lab Cook's regate follows its recorded Lab runner, and the
/// recover report names it. An operator's local placement replaces it: the
/// gates run on this controller and never wait in that runner's queue.
#[test]
fn regate_local_placement_overrides_the_recorded_lab_runner() {
    use crate::agent_task_gate::placement;
    use homeboy_control_plane_contract::ControlPlaneGatePlacement;
    struct SaturatedLab;
    impl placement::LabGateTransport for SaturatedLab {
        fn execute(
            &self,
            _: &std::path::Path,
            _: &placement::LabGateRequest,
            _: Option<&crate::agent_task_gate::GateSupervision>,
        ) -> Result<placement::LabGateReceipt> {
            panic!("a locally placed regate must not dispatch to the Lab runner")
        }
    }
    struct Restore(Arc<dyn placement::LabGateTransport>);
    impl Drop for Restore {
        fn drop(&mut self) {
            placement::register_lab_gate_transport(self.0.clone());
        }
    }
    with_corrected_gate_failure(false, |options, _| {
        let run_id = &options.identity.initial_run_id;
        persist_deferred_fixture(run_id);
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
        recipe.promotion_transport["attempt_dispatch"] =
            serde_json::json!({ "kind": "lab", "runner_id": "saturated-lab" });
        recipes.persist_recipe(&recipe).unwrap();
        let _restore = Restore(placement::active_transport());
        placement::register_lab_gate_transport(Arc::new(SaturatedLab));

        let (preview, exit) = recover_regate(run_id, true);
        assert_eq!(exit, 0, "{preview:#?}");
        assert_eq!(
            preview.gate_placement,
            Some(ControlPlaneGatePlacement::Lab {
                runner_id: "saturated-lab".to_string()
            })
        );

        let (report, _) = crate::agent_task_service::recover_cook(
            run_id,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                regate_inputs: crate::agent_task_service::CookRegateInputs {
                    gates: Some(VerifyGateOptions {
                        verify: vec!["test \"$(cat tracked.txt)\" = promoted".to_string()],
                        ..Default::default()
                    }),
                    placement: Some(ControlPlaneGatePlacement::Local),
                    ..Default::default()
                },
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(
            report.gate_placement,
            Some(ControlPlaneGatePlacement::Local)
        );
        let latest = persisted_promotion_for_attempt(run_id).unwrap().unwrap();
        assert!(latest.finalization_eligible(), "{latest:#?}");
    });
}

/// #18042 / #18075: an interrupted regate leaves a start fence whose owner is
/// gone. Require a reason before rerunning gates and keep it with the proof.
#[test]
fn regate_after_interrupted_regate_fence_requires_reason() {
    with_corrected_gate_failure(false, |mut options, _| {
        let run_id = options.identity.initial_run_id.clone();
        persist_deferred_fixture(&run_id);
        let runs = tempfile::tempdir().unwrap();
        let ledger = runs.path().join("runs");
        // The machine-local ledger path travels as gate env so the visible
        // gate stays reviewer-safe.
        options
            .gates
            .gate_environment
            .variables
            .insert("GATE_RUN_LEDGER".to_string(), ledger.display().to_string());
        options.gates.verify = vec![
            "echo run >> \"$GATE_RUN_LEDGER\"; test \"$(cat tracked.txt)\" = promoted".to_string(),
        ];
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
        recipe.gate_policy = serde_json::to_value(&options.gates).unwrap();
        recipes.persist_recipe(&recipe).unwrap();
        // The interrupted regate's owner process is gone.
        let store = test_lifecycle_store();
        mark_replacement_gate_execution_started(&store, &run_id).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
            set_replacement_gate_owner(record, u32::MAX);
        })
        .unwrap();

        let (refused, exit) = recover_regate_with_reason(&run_id, false, None);
        assert_ne!(exit, 0, "{refused:#?}");
        assert!(refused.failure.unwrap()["message"]
            .as_str()
            .unwrap()
            .contains("requires --reason"));
        assert!(!ledger.exists());
        assert!(!replacement_gate_fence(&run_id).is_null());
        let (report, exit) =
            recover_regate_with_reason(&run_id, false, Some("rerun interrupted gate"));
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );
        assert_eq!(std::fs::read_to_string(&ledger).unwrap().lines().count(), 1);
        assert!(replacement_gate_fence(&run_id).is_null());
        let record = store.read_record(&run_id).unwrap();
        let supersession = &record.replacement_gate_execution().supersessions[0];
        assert_eq!(
            supersession.owner.as_ref().and_then(|owner| owner.pid()),
            Some(u32::MAX)
        );
        let promotion = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        assert_eq!(promotion.status, AgentTaskPromotionStatus::Applied);
        assert_eq!(
            promotion.provenance["replacement_gate_execution_recovery"]["superseded_by"],
            "regate"
        );
        assert_eq!(
            promotion.provenance["replacement_gate_execution_recovery"]["operator_authorization"],
            "rerun interrupted gate"
        );
    });
}

/// A Lab runner fake for replacement gates on `replacement-placement-runner`:
/// it can refuse admission for capacity, reports a scripted daemon job record,
/// and otherwise runs the gate locally.
struct FakeLabRunner {
    previous: Arc<dyn crate::agent_task_gate::placement::LabGateTransport>,
    at_capacity: AtomicBool,
    lose_next_terminal_result: AtomicBool,
    daemon_job: Mutex<Option<crate::agent_task_gate::placement::LabGateJobState>>,
    /// The gate a finished daemon job ran, whose receipt the runner can still
    /// serve; `None` when the finished job's receipt is unretrievable.
    finished_gate: Mutex<Option<FinishedGate>>,
}

/// What the daemon's finished gate job ran (#18727): its gate appended to
/// `ledger`, and with `foreign_candidate` it ran another candidate SHA.
#[derive(Clone)]
struct FinishedGate {
    ledger: PathBuf,
    foreign_candidate: bool,
}

impl FakeLabRunner {
    fn register(at_capacity: bool) -> (Arc<Self>, RestoreLabTransport) {
        use crate::agent_task_gate::placement;
        let restore = RestoreLabTransport(placement::active_transport());
        let transport = Arc::new(Self {
            previous: placement::active_transport(),
            at_capacity: AtomicBool::new(at_capacity),
            lose_next_terminal_result: AtomicBool::new(false),
            daemon_job: Mutex::new(None),
            finished_gate: Mutex::new(None),
        });
        placement::register_lab_gate_transport(transport.clone());
        (transport, restore)
    }
}

struct RestoreLabTransport(Arc<dyn crate::agent_task_gate::placement::LabGateTransport>);

impl Drop for RestoreLabTransport {
    fn drop(&mut self) {
        crate::agent_task_gate::placement::register_lab_gate_transport(self.0.clone());
    }
}

impl crate::agent_task_gate::placement::LabGateTransport for FakeLabRunner {
    fn declared_runner(&self, command: &str) -> Result<Option<String>> {
        self.previous.declared_runner(command)
    }
    fn gate_job(
        &self,
        runner_id: &str,
        _job_id: &str,
    ) -> Result<Option<crate::agent_task_gate::placement::LabGateJobState>> {
        if runner_id != "replacement-placement-runner" {
            return Ok(None);
        }
        Ok(*self.daemon_job.lock().unwrap())
    }
    fn finished_gate_receipt(
        &self,
        cwd: &std::path::Path,
        request: &crate::agent_task_gate::placement::LabGateRequest,
        job: &crate::agent_task_gate::placement::LabGateSubmittedJob,
    ) -> Result<Option<crate::agent_task_gate::placement::LabGateReceipt>> {
        if job.runner_id != "replacement-placement-runner" {
            return self.previous.finished_gate_receipt(cwd, request, job);
        }
        let Some(finished) = self.finished_gate.lock().unwrap().clone() else {
            return Ok(None);
        };
        // This local stand-in represents a receipt produced by the old daemon job,
        // not a fresh dispatch by the recovering controller.
        let mut receipt =
            crate::agent_task_gate::execution_start::without_candidate_tracking(|| {
                self.run_gate(cwd, request, None, Some(&finished.ledger))
            })?;
        if finished.foreign_candidate {
            if let crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { fingerprint } =
                &mut receipt.candidate
            {
                fingerprint.head = "0".repeat(40);
            }
        }
        Ok(Some(receipt))
    }
    fn execute(
        &self,
        cwd: &std::path::Path,
        request: &crate::agent_task_gate::placement::LabGateRequest,
        supervision: Option<&crate::agent_task_gate::GateSupervision>,
    ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
        if request.runner_id != "replacement-placement-runner" {
            return self.previous.execute(cwd, request, supervision);
        }
        if self.at_capacity.load(Ordering::SeqCst) {
            return Err(crate::agent_task_gate::placement::lab_gate_admission_error(
                &request.runner_id,
                "capacity_reached",
                "fresh",
                None,
            ));
        }
        if !request.preflight_only && self.lose_next_terminal_result.swap(false, Ordering::SeqCst) {
            return Err(Error::new(
                homeboy_core::ErrorCode::RunnerLabTransportFailure,
                "terminal runner gate has no result event",
                serde_json::json!({"stage": "terminal_projection", "job_id": "lost-result", "gate_disposition": "unavailable"}),
            ).with_retryable(true));
        }
        self.run_gate(cwd, request, supervision, None)
    }
}

impl FakeLabRunner {
    /// Run the gate locally as the runner would. `ledger` redirects the
    /// gate's run ledger, standing in for the daemon job that ran it earlier.
    fn run_gate(
        &self,
        cwd: &std::path::Path,
        request: &crate::agent_task_gate::placement::LabGateRequest,
        supervision: Option<&crate::agent_task_gate::GateSupervision>,
        ledger: Option<&std::path::Path>,
    ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
        let mut environment = request.environment.clone();
        if let Some(ledger) = ledger {
            environment
                .variables
                .insert("GATE_RUN_LEDGER".to_string(), ledger.display().to_string());
        }
        environment.lab_runner = None;
        environment.shared_cargo_target = Some(false);
        let mut report = crate::agent_task_gate::run_gate_command_with_supervision(
            cwd,
            request.index,
            if request.preflight_only {
                "true"
            } else {
                &request.label
            },
            request.visibility,
            request.reveal_policy,
            None,
            supervision,
            &environment,
            &[],
        )?;
        report.environment.lab_runner = Some(request.runner_id.clone());
        if request.preflight_only {
            report.status = crate::agent_task_gate::AgentTaskGateStatus::Skipped;
        }
        Ok(crate::agent_task_gate::placement::LabGateReceipt {
            schema: crate::agent_task_gate::placement::LAB_GATE_RECEIPT_SCHEMA.to_string(),
            request_sha256: request.identity()?,
            candidate: request.candidate.clone(),
            execution_context: homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                Some("controller-run"), &request.runner_id, "job", "homeboy", "reservation",
            )?.evidence_record()?,
            report, setup: vec![], readiness: request.preflight_only.then(|| serde_json::json!({"status":"ready"})), materialization: None, artifact_ref: None,
        })
    }
}

/// #18042: a regate whose Lab admission wait is stopped (here by the
/// client's admission bound; SIGINT/SIGTERM stop it the same way) reports
/// what it waited for, fails without a start fence, releases its operation
/// lease and records no "no progress" marker, so the `recover --regate` that
/// follows runs its gates without any authorization.
#[test]
fn regate_whose_admission_wait_is_stopped_leaves_no_fence_and_regate_reruns() {
    use homeboy_core::foreground_wait;
    with_corrected_gate_failure(false, |mut options, _| {
        let run_id = options.identity.initial_run_id.clone();
        persist_deferred_fixture(&run_id);
        let runs = tempfile::tempdir().unwrap();
        let ledger = runs.path().join("runs");
        options
            .gates
            .gate_environment
            .variables
            .insert("GATE_RUN_LEDGER".to_string(), ledger.display().to_string());
        options.gates.gate_environment.lab_runner =
            Some("replacement-placement-runner".to_string());
        options.gates.verify = vec![
            "echo run >> \"$GATE_RUN_LEDGER\"; test \"$(cat tracked.txt)\" = promoted".to_string(),
        ];
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
        recipe.gate_policy = serde_json::to_value(&options.gates).unwrap();
        recipes.persist_recipe(&recipe).unwrap();
        let (transport, _restore) = FakeLabRunner::register(true);
        let regate = || {
            crate::agent_task_service::recover_cook(
                &run_id,
                crate::agent_task_service::CookRecoveryRequest {
                    regate: true,
                    ..Default::default()
                },
                &ReplacementOnlyRecoveryPerformer,
            )
            .unwrap()
        };

        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = {
            let lines = lines.clone();
            Arc::new(move |line: &str| lines.lock().unwrap().push(line.to_string()))
        };
        let policy = foreground_wait::ForegroundWaitPolicy {
            admission_timeout: Some(std::time::Duration::from_millis(50)),
        };
        let (stopped, exit) =
            foreground_wait::with_foreground_wait_reporting(policy, sink, &regate);
        assert_ne!(exit, 0, "{stopped:#?}");
        let failure = stopped.failure.clone().expect("the stop is the failure");
        let wait = &failure["details"]["foreground_wait"];
        assert_eq!(wait["stop"], "admission_timeout", "{failure:#}");
        assert_eq!(wait["subject"]["runner_id"], "replacement-placement-runner");
        assert_eq!(wait["subject"]["reason"], "capacity_reached");
        let line = lines.lock().unwrap().first().cloned().unwrap_or_default();
        assert!(
            line.contains("runner `replacement-placement-runner`"),
            "{line}"
        );
        assert!(line.contains("capacity_reached"), "{line}");
        assert!(
            replacement_gate_fence(&run_id).is_null(),
            "no gate ever started"
        );
        assert!(!ledger.exists(), "no gate ever ran");

        // `recover --regate --preflight` still admits the regate it prints,
        // needing no authority.
        let (preview, preview_exit) = crate::agent_task_service::recover_cook(
            &run_id,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                preflight: true,
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(
            preview.step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );
        assert_eq!(preview_exit, 0, "{preview:#?}");
        let next = preview.step.next_action("homeboy", &run_id).command;
        assert!(!next.contains("authorize"), "{next}");

        // Capacity clears: the printed `recover --regate` runs as printed.
        transport.at_capacity.store(false, Ordering::SeqCst);
        let (report, exit) = regate();
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(
            report.step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );
        assert_eq!(std::fs::read_to_string(&ledger).unwrap().lines().count(), 1);
        assert!(replacement_gate_fence(&run_id).is_null());
        let promotion = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        assert_eq!(promotion.status, AgentTaskPromotionStatus::Applied);
    });
}

/// Persist a deferred candidate whose recipe gate runs on the fake Lab
/// runner and appends to a gate-run ledger; returns the ledger path.
fn lab_regate_fixture(options: &mut CookRequest, run_id: &str) -> (tempfile::TempDir, PathBuf) {
    persist_deferred_fixture(run_id);
    let runs = tempfile::tempdir().unwrap();
    let ledger = runs.path().join("runs");
    options
        .gates
        .gate_environment
        .variables
        .insert("GATE_RUN_LEDGER".to_string(), ledger.display().to_string());
    options.gates.gate_environment.lab_runner = Some("replacement-placement-runner".to_string());
    options.gates.verify = vec![
        "echo run >> \"$GATE_RUN_LEDGER\"; test \"$(cat tracked.txt)\" = promoted".to_string(),
    ];
    let recipes = CookRecipeStore::from_current_data_root().unwrap();
    let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
    recipe.gate_policy = serde_json::to_value(&options.gates).unwrap();
    recipes.persist_recipe(&recipe).unwrap();
    (runs, ledger)
}

#[test]
fn cancel_step_does_not_report_done_with_a_lingering_regate_lease() {
    use crate::agent_task_service::cancel_recovery_step;
    with_corrected_gate_failure(false, |options, _| {
        let run_id = &options.identity.initial_run_id;
        let key = super::super::cook_promotion::replacement_gate_operation_key(run_id);
        let store = test_lifecycle_store();
        let agent_task_lifecycle::ClaimOutcome::Acquired(lease) = store
            .claim_cook_operation(run_id, &key, std::time::Duration::from_secs(30))
            .unwrap()
        else {
            panic!("expected a new regate claim");
        };
        let cancel = || cancel_recovery_step(run_id, std::time::Duration::ZERO).unwrap();
        assert_eq!(cancel()["status"], "cancel_pending");
        lease
            .fail(serde_json::json!({"code": "cancelled"}))
            .unwrap();
        assert_eq!(cancel()["status"], "no_step_in_flight");
    });
}

#[test]
fn lab_regate_retries_a_terminal_job_with_no_result_event() {
    with_corrected_gate_failure(false, |mut options, target| {
        let run_id = options.identity.initial_run_id.clone();
        let (_runs, ledger) = lab_regate_fixture(&mut options, &run_id);
        persist_lab_transport_unavailable_fixture(&run_id, &target);
        let (runner, _restore) = FakeLabRunner::register(false);
        runner
            .lose_next_terminal_result
            .store(true, Ordering::SeqCst);
        let (report, exit) = recover_regate(&run_id, false);
        assert_eq!(exit, 0, "{report:#?}");
        assert!(!runner.lose_next_terminal_result.load(Ordering::SeqCst));
        assert_eq!(std::fs::read_to_string(ledger).unwrap().lines().count(), 1);
    });
}

/// A controller recorded its submitted gate job and died before its next
/// poll, so it never wrote the start fence.
fn submitted_gate_job_of_dead_controller(run_id: &str, job_id: &str) {
    mark_replacement_gate_job_submitted(
        &test_lifecycle_store(),
        run_id,
        "replacement-placement-runner",
        job_id,
        &serde_json::json!({}),
    )
    .unwrap();
    agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
        set_replacement_gate_owner(record, u32::MAX);
    })
    .unwrap();
}

/// Hand the replacement gates to `pid`, recorded without start evidence.
fn set_replacement_gate_owner(record: &mut agent_task_lifecycle::AgentTaskRunRecord, pid: u32) {
    record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
        agent_task_lifecycle::RunOwnerRole::ReplacementGate,
        pid,
        None,
    ));
}

fn recover_regate(
    run_id: &str,
    preflight: bool,
) -> (crate::agent_task_service::CookRecoveryReport, i32) {
    recover_regate_with_reason(run_id, preflight, None)
}

fn recover_regate_with_reason(
    run_id: &str,
    preflight: bool,
    reason: Option<&str>,
) -> (crate::agent_task_service::CookRecoveryReport, i32) {
    crate::agent_task_service::recover_cook(
        run_id,
        crate::agent_task_service::CookRecoveryRequest {
            regate: true,
            preflight,
            regate_inputs: crate::agent_task_service::CookRegateInputs {
                interrupted_rerun_authorization: reason.map(str::to_owned),
                ..Default::default()
            },
            ..Default::default()
        },
        &ReplacementOnlyRecoveryPerformer,
    )
    .unwrap()
}

/// #18709: the daemon admitted a queued gate job after the controller that
/// submitted it died, before any controller poll wrote the start fence.
/// `recover --preflight` reports that gate instead of a fresh regate: a
/// running gate is waited for and never run twice; a finished gate becomes the
/// fence it never wrote, so the regate supersedes it on the record.
#[test]
fn regate_reports_a_gate_the_daemon_admitted_after_its_controller_died() {
    use crate::agent_task_gate::placement::LabGateJobState;
    use homeboy_core::api_jobs::JobStatus;
    with_corrected_gate_failure(false, |mut options, _| {
        let run_id = options.identity.initial_run_id.clone();
        let (_runs, ledger) = lab_regate_fixture(&mut options, &run_id);
        let (transport, _restore) = FakeLabRunner::register(false);
        submitted_gate_job_of_dead_controller(&run_id, "job-7");
        let admitted = |status| {
            *transport.daemon_job.lock().unwrap() = Some(LabGateJobState {
                status,
                started: true,
            })
        };

        admitted(JobStatus::Running);
        let (report, exit) = recover_regate(&run_id, true);
        assert_eq!(exit, 0);
        assert_eq!(report.result.unwrap()["admitted_gate_job"]["running"], true);
        let error = crate::agent_task_service::recover_cook(
            &run_id,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap_err();
        assert!(error.message.contains("job-7"), "{error:?}");
        assert_eq!(
            error.details["next_command"],
            format!("homeboy agent-task status {run_id} --watch")
        );
        assert!(
            !ledger.exists(),
            "no second gate ran beside the admitted one"
        );

        admitted(JobStatus::Succeeded);
        let (preview, exit) = recover_regate(&run_id, true);
        assert_eq!(exit, 0, "{preview:#?}");
        let job = &preview.result.as_ref().unwrap()["admitted_gate_job"];
        assert_eq!(job["job_id"], "job-7");
        assert_eq!(job["status"], "succeeded");
        assert_eq!(job["running"], false);

        let (report, exit) =
            recover_regate_with_reason(&run_id, false, Some("receipt unavailable"));
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(std::fs::read_to_string(&ledger).unwrap().lines().count(), 1);
        let record = test_lifecycle_store().read_record(&run_id).unwrap();
        let fence = record.replacement_gate_execution().supersessions[0]
            .fence
            .evidence();
        assert_eq!(fence["reconciled_from"], "daemon_job_start", "{fence:#}");
        assert_eq!(fence["runner_job"]["job_id"], "job-7");
        assert!(record.replacement_gate_execution().jobs.is_empty());
        let promotion = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        assert_eq!(promotion.status, AgentTaskPromotionStatus::Applied);
    });
}

/// A dead controller's gate job the daemon admitted and finished green.
fn finished_green_gate_job(
    transport: &FakeLabRunner,
    run_id: &str,
    job_id: &str,
    finished: FinishedGate,
) {
    use crate::agent_task_gate::placement::LabGateJobState;
    submitted_gate_job_of_dead_controller(run_id, job_id);
    *transport.daemon_job.lock().unwrap() = Some(LabGateJobState {
        status: homeboy_core::api_jobs::JobStatus::Succeeded,
        started: true,
    });
    *transport.finished_gate.lock().unwrap() = Some(finished);
}

#[test]
fn regate_reuses_a_finished_gate_job_only_for_the_same_candidate() {
    for foreign_candidate in [false, true] {
        with_corrected_gate_failure(false, |mut options, _| {
            let run_id = options.identity.initial_run_id.clone();
            let (runs, ledger) = lab_regate_fixture(&mut options, &run_id);
            let daemon_ledger = runs.path().join("daemon-runs");
            let (transport, _restore) = FakeLabRunner::register(false);
            finished_green_gate_job(
                &transport,
                &run_id,
                "job-9",
                FinishedGate {
                    ledger: daemon_ledger.clone(),
                    foreign_candidate,
                },
            );

            if !foreign_candidate {
                let (preview, exit) = recover_regate(&run_id, true);
                assert_eq!(exit, 0, "{preview:#?}");
                assert_eq!(
                    preview.step,
                    crate::agent_task_service::CookRecoveryStep::Regate
                );
                let result = preview.result.as_ref().unwrap();
                assert_eq!(result["admitted_gate_job"]["adoptable"], true, "{result:#}");
                assert_eq!(result["gate_job_adoption"]["plan"], "adopt", "{result:#}");
                assert_eq!(result["gate_job_adoption"]["job_id"], "job-9");
                assert!(!daemon_ledger.exists(), "preflight reads no receipt");
            }

            let (report, exit) = recover_regate_with_reason(
                &run_id,
                false,
                foreign_candidate.then_some("run against the recorded candidate"),
            );
            assert_eq!(exit, 0, "{report:#?}");
            if foreign_candidate {
                assert_eq!(std::fs::read_to_string(&ledger).unwrap().lines().count(), 1);
            } else {
                assert!(!ledger.exists(), "the adopted gate is not run again");
                assert_eq!(
                    std::fs::read_to_string(&daemon_ledger)
                        .unwrap()
                        .lines()
                        .count(),
                    1,
                    "only the daemon job ran the gate"
                );
            }
            let record = test_lifecycle_store().read_record(&run_id).unwrap();
            let adoptions = &record.replacement_gate_execution().adoptions;
            assert_eq!(adoptions.len(), 1, "{adoptions:#?}");
            assert_eq!(adoptions[0].outcome["job_id"], "job-9");
            assert_eq!(
                adoptions[0].outcome["adopted"], !foreign_candidate,
                "{adoptions:#?}"
            );
            if foreign_candidate {
                assert!(
                    adoptions[0].outcome["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.starts_with("receipt_mismatch")),
                    "{adoptions:#?}"
                );
                let fence = record.replacement_gate_execution().supersessions[0]
                    .fence
                    .evidence();
                assert_eq!(fence["reconciled_from"], "daemon_job_start", "{fence:#}");
                assert_eq!(fence["runner_job"]["job_id"], "job-9");
            }
            assert!(record.replacement_gate_execution().jobs.is_empty());
            if !foreign_candidate {
                assert!(replacement_gate_fence(&run_id).is_null());
            }
            let promotion = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
            assert_eq!(promotion.status, AgentTaskPromotionStatus::Applied);
        });
    }
}

/// A submitted gate job the daemon never admitted (reaped from its
/// queue) started nothing, so the regate runs with no authorization and
/// records no superseded fence.
#[test]
fn regate_after_a_reaped_queued_gate_job_needs_no_authorization() {
    use crate::agent_task_gate::placement::LabGateJobState;
    use homeboy_core::api_jobs::JobStatus;
    with_corrected_gate_failure(false, |mut options, _| {
        let run_id = options.identity.initial_run_id.clone();
        let (_runs, ledger) = lab_regate_fixture(&mut options, &run_id);
        let (transport, _restore) = FakeLabRunner::register(false);
        submitted_gate_job_of_dead_controller(&run_id, "job-8");
        *transport.daemon_job.lock().unwrap() = Some(LabGateJobState {
            status: JobStatus::Cancelled,
            started: false,
        });

        let (preview, exit) = recover_regate(&run_id, true);
        assert_eq!(exit, 0, "{preview:#?}");
        assert_eq!(
            preview.step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );
        assert!(preview.result.is_none(), "{preview:#?}");
        assert!(!preview
            .step
            .next_action("homeboy", &run_id)
            .command
            .contains("authorize"));

        let (report, exit) = recover_regate(&run_id, false);
        assert_eq!(exit, 0, "{report:#?}");
        assert_eq!(std::fs::read_to_string(&ledger).unwrap().lines().count(), 1);
        let record = test_lifecycle_store().read_record(&run_id).unwrap();
        assert!(record.replacement_gate_execution().supersessions.is_empty());
        assert!(record.replacement_gate_execution().jobs.is_empty());
        assert!(replacement_gate_fence(&run_id).is_null());
        let promotion = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        assert_eq!(promotion.status, AgentTaskPromotionStatus::Applied);
    });
}

#[test]
fn deferred_recovery_supervises_declared_gate_and_persists_unavailability() {
    with_corrected_gate_failure(false, |mut options, _| {
        let run_id = options.identity.initial_run_id.clone();
        persist_deferred_fixture(&run_id);
        // An unavailable Lab transport cannot judge the candidate.
        options.gates.verify = vec!["test -f tracked.txt".into()];
        options.gates.gate_environment.lab_runner = Some("unavailable-deferred-runner".into());
        options.gates.gate_timeout_seconds = 2;
        options.gates.gate_no_progress_timeout_seconds = 1;
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
        recipe.gate_policy = serde_json::to_value(&options.gates).unwrap();
        recipes.persist_recipe(&recipe).unwrap();
        let store = test_lifecycle_store();
        let recipe_store = CookRecipeStore::from_current_data_root().unwrap();
        let runtime = CookRuntime::with_finalizer(
            Arc::new(UnusedExecutor),
            &recipe_store,
            &store,
            |_, _, _, _| panic!("unavailable gate must not publish"),
            &noop_cook_progress_observer,
        );
        let result =
            CookService::run(options, runtime.replay_keeping_recorded_transport()).unwrap();
        assert_eq!(
            result.value.status.as_str(),
            "gate_environment_unavailable",
            "{:#?}",
            result.value
        );
        assert_ne!(result.exit_code, 0);
        let record = store.read_record(&run_id).unwrap();
        assert!(record.state().is_terminal());
        let persisted = serde_json::to_string(&record).unwrap();
        let promotion = persisted_promotion_for_attempt_in_store(&store, &run_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            promotion.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        );
        assert!(result
            .value
            .stop_reason
            .as_deref()
            .is_some_and(|reason| !reason.is_empty()));
        assert!(persisted.contains("homeboy agent-task recover"));
    });
}

/// Publishes a regated candidate through the real recovery publication path
/// against a captured forge, optionally into an already-open pull request.
struct RegatePublishRecoveryPerformer {
    existing_pr: Option<AgentTaskPrRef>,
    created: std::cell::Cell<usize>,
    updated: std::cell::Cell<usize>,
}

impl crate::agent_task_service::CookRecoveryPerformer for RegatePublishRecoveryPerformer {
    fn preflight_continue_cook(
        &self,
        run_id: &str,
        _rearm: bool,
    ) -> Result<(serde_json::Value, i32)> {
        panic!("a regate must not continue {run_id}")
    }

    fn retry(&self, run_id: &str) -> Result<(serde_json::Value, i32)> {
        panic!("a regate must not start another agent attempt after {run_id}")
    }

    fn reconcile(&self, run_id: &str) -> Result<(serde_json::Value, i32)> {
        panic!("a regate must not reconcile {run_id}")
    }

    fn adopt(&self, run_id: &str, candidate_ref: &str) -> Result<(serde_json::Value, i32)> {
        panic!("a regate must not adopt {candidate_ref} into {run_id}")
    }

    fn publish(
        &self,
        run_id: &str,
        request: &crate::agent_task_service::CookPublishRequest,
        preflight: bool,
    ) -> Result<(serde_json::Value, i32)> {
        let mut backend = CaptureBackend {
            existing_pr: self.existing_pr.clone(),
            hydrate_gate_proof_run_id: Some(run_id.to_string()),
            ..Default::default()
        };
        let value = test_publish_with_review_inputs(run_id, request, preflight, &mut backend)?;
        self.created.set(self.created.get() + backend.create_count);
        self.updated
            .set(self.updated.get() + usize::from(backend.updated));
        Ok((value, 0))
    }
}

/// #19693: gates that could not execute (a suite deadline under host load, a
/// supervision stop) say nothing about the candidate. The Cook re-gates the
/// same candidate with backoff, each gate running once per promotion, and
/// publishes it once the gates pass. When they stay unavailable it settles
/// recoverable: it names the gate, the feedback the attempt received is
/// pending again, and `recover` re-gates that candidate and publishes it
/// without another agent attempt, into the PR a follow-up's Cook already has.
#[cfg(unix)]
#[test]
fn unavailable_gates_regate_the_same_candidate_before_settling() {
    assert_unavailable_gate_recovery("passes on re-gate", 1, false);
}

#[cfg(unix)]
#[test]
fn unavailable_gates_settle_recoverable_after_regates() {
    assert_unavailable_gate_recovery(
        "stays unavailable",
        1 + super::GATE_UNAVAILABLE_REGATES as usize,
        false,
    );
}

#[cfg(unix)]
#[test]
fn unavailable_gates_on_published_follow_up_settle_recoverable_after_regates() {
    assert_unavailable_gate_recovery(
        "follow-up of a published Cook stays unavailable",
        1 + super::GATE_UNAVAILABLE_REGATES as usize,
        true,
    );
}

/// Run a Cook whose real gate exceeds its wall-clock limit for its first
/// `timed_out_runs` runs. Each promotion resumes the saved checkpoint through
/// the production path; only the host-load sample of a timeout is fixed, since
/// a test cannot load the host. Returns the report and the budgets used.
#[cfg(unix)]
fn run_contended_timeout_cook(
    mut options: CookRequest,
    timed_out_runs: usize,
) -> (AgentTaskRunResult<AgentTaskCookReport>, Vec<u64>) {
    persist_deferred_fixture(&options.identity.initial_run_id);
    let runs = tempfile::tempdir().unwrap();
    let ledger = runs.path().join("runs");
    options.gates.gate_environment.variables.extend([
        ("GATE_RUN_LEDGER".into(), ledger.display().to_string()),
        ("GATE_TIMED_OUT_RUNS".into(), timed_out_runs.to_string()),
    ]);
    options.gates.verify = vec![concat!(
        "echo run >> \"$GATE_RUN_LEDGER\"; ",
        "test \"$(wc -l < \"$GATE_RUN_LEDGER\")\" -gt \"$GATE_TIMED_OUT_RUNS\" || exec sleep 60"
    )
    .to_string()];
    options.gates.gate_timeout_seconds = 2;
    options.gates.gate_no_progress_timeout_seconds = 0;
    let recipes = CookRecipeStore::from_current_data_root().unwrap();
    let mut recipe = recipes.load_recipe(&options.identity.cook_id).unwrap();
    recipe.gate_policy = serde_json::to_value(&options.gates).unwrap();
    recipes.persist_recipe(&recipe).unwrap();
    let budgets = std::cell::RefCell::new(Vec::new());
    let result = run_cook(CookContext {
        side_effects: Some(CookSideEffects::for_test(
            |store, options, run_id| {
                budgets
                    .borrow_mut()
                    .push(options.gates.gate_timeout_seconds);
                let mut report =
                    super::promote_with_operation_claim_in_store(store, options, run_id)?;
                for gate in &mut report.deterministic_gates {
                    gate.environment.host_pressure_end = Some(serde_json::json!({
                        "load": {"one": 40.0, "five": 40.0, "fifteen": 40.0},
                        "cpus": 8,
                    }));
                }
                Ok(report)
            },
            |store, _, id, _| {
                let receipt = serde_json::json!({
                    "status": "review_ready",
                    "run_id": id,
                    "pr_url": "https://github.com/example/repo/pull/1",
                });
                store.record_cook_finalization(id, receipt.clone())?;
                Ok(receipt)
            },
        )),
        replay_keeps_recorded_transport: true,
        ..CookContext::new(options, Arc::new(UnusedExecutor))
    })
    .unwrap();
    (result, budgets.into_inner())
}

/// #21270: a gate that timed out on a contended host is re-gated from its saved
/// checkpoint with a doubled budget, and the checkpoint keeps the budget that
/// worked for a later re-verification.
#[cfg(unix)]
#[test]
fn contended_timeout_resumes_from_its_checkpoint() {
    with_corrected_gate_failure(false, |options, _| {
        let run_id = options.identity.initial_run_id.clone();
        let (result, budgets) = run_contended_timeout_cook(options, 1);
        assert_eq!(result.exit_code, 0, "{result:#?}");
        assert_eq!(result.value.status, CookStatus::ReviewReady);
        assert_eq!(budgets, [2, 4]);
        let promotion = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        assert!(promotion.applied_with_passing_verdict(), "{promotion:#?}");
        assert_eq!(
            promotion.provenance["resume_contract"]["gates"]["gate_timeout_seconds"],
            4
        );
    });
}

/// #21270: when the re-gates run out, the Cook stops with the gate's own
/// timeout and a next step above the last limit. The scaled budget does not
/// loosen the checkpoint: a changed command is still refused.
#[cfg(unix)]
#[test]
fn exhausted_contended_timeout_names_the_gate_and_raises_the_limit() {
    with_corrected_gate_failure(false, |options, _| {
        let run_id = options.identity.initial_run_id.clone();
        let (result, budgets) = run_contended_timeout_cook(options.clone(), usize::MAX >> 1);
        assert_ne!(result.exit_code, 0);
        assert_eq!(budgets, [2, 4, 8]);
        assert_eq!(
            result.value.status,
            CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        );
        let promotion = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        let timeout = promotion.deterministic_gates[0].timeout.unwrap();
        assert_eq!(timeout.limit_seconds, 8);
        assert!(timeout.suggested_seconds > 8, "{timeout:?}");
        let reason = result.value.stop_reason.as_deref().unwrap();
        for expected in ["gate `gate-1` timed out", "Wall-clock limit: 8s"] {
            assert!(reason.contains(expected), "{reason}");
        }
        let next = |id: &str| {
            format!(
                "homeboy agent-task recover {id} --regate --gate-timeout-seconds {}",
                timeout.suggested_seconds
            )
        };
        assert!(reason.contains(&next(&result.value.cook_id)), "{reason}");
        let payload = crate::agent_task_notify::terminal_payload(&result.value, None, 1);
        let body = payload.render_body();
        assert!(body.contains("gate `gate-1` timed out"), "{body}");
        assert_eq!(payload.actions[0].command, next(&run_id), "{body}");

        let projected = crate::orchestration::run_exact_from_current_environment(&run_id).unwrap();
        assert_eq!(
            projected.recovery.unwrap().command,
            next(&result.value.cook_id)
        );

        let mut changed = options;
        changed.gates =
            serde_json::from_value(promotion.provenance["resume_contract"]["gates"].clone())
                .unwrap();
        changed.gates.verify = vec!["true".to_string()];
        let error = promote_or_load_attempt_in_store(&test_lifecycle_store(), &changed, &run_id)
            .unwrap_err();
        assert!(
            error.message.contains("gate contract does not match"),
            "{error:?}"
        );
    });
}

#[cfg(unix)]
fn assert_unavailable_gate_recovery(case: &str, unavailable_runs: usize, follow_up: bool) {
    let regates = super::GATE_UNAVAILABLE_REGATES as usize;
    with_corrected_gate_failure(false, |mut options, target| {
        let cook_id = options.identity.cook_id.clone();
        let first = options.identity.initial_run_id.clone();
        persist_deferred_fixture(&first);
        let runs = tempfile::tempdir().unwrap();
        let ledger = runs.path().join("runs");
        // The candidate's gate stalls past its no-progress window for
        // its first `unavailable_runs` runs, then passes.
        let variables = &mut options.gates.gate_environment.variables;
        variables.insert("GATE_RUN_LEDGER".into(), ledger.display().to_string());
        variables.insert("GATE_UNAVAILABLE_RUNS".into(), unavailable_runs.to_string());
        options.gates.verify = vec![concat!(
                "echo run >> \"$GATE_RUN_LEDGER\"; ",
                "test \"$(wc -l < \"$GATE_RUN_LEDGER\")\" -gt \"$GATE_UNAVAILABLE_RUNS\" || exec sleep 30"
            )
            .to_string()];
        options.gates.gate_timeout_seconds = 30;
        options.gates.gate_no_progress_timeout_seconds = 1;
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&cook_id).unwrap();
        recipe.gate_policy = serde_json::to_value(&options.gates).unwrap();
        recipes.persist_recipe(&recipe).unwrap();
        let store = test_lifecycle_store();
        let feedback_store = crate::agent_task_feedback::CookFeedbackStore::new(store.data_root());
        let pr = AgentTaskPrRef {
            number: 19693,
            url: "https://github.com/Extra-Chill/homeboy/pull/19693".to_string(),
            is_draft: false,
        };
        let (feedback, _) = feedback_store
            .submit(
                cook_id.as_str(),
                "candidate",
                "reviewer",
                "review",
                "Fix the review",
                "review-1",
            )
            .unwrap();
        // The live shape: an earlier attempt published a PR and the
        // review feedback started a retry follow-up on the same
        // candidate worktree.
        let run_id = if follow_up {
            agent_task_lifecycle::record_cook_finalization_in_store(
                &store,
                &first,
                serde_json::json!({"status": "review_ready", "pr_url": pr.url}),
            )
            .unwrap();
            let successor = super::super::retry(&first, Default::default())
                .unwrap()
                .record
                .run_id;
            assert_eq!(
                store.read_record(&successor).unwrap().retry_of(),
                Some(first.as_str())
            );
            let plan = store.read_controller_plan(&successor).unwrap();
            store
                .record_run_aggregate(&successor, &plan, &store.read_aggregate(&first).unwrap())
                .unwrap();
            homeboy_test_support::git::output(
                &target,
                &[
                    "update-ref",
                    &format!("refs/homeboy/candidates/{successor}"),
                    &format!("refs/homeboy/candidates/{first}"),
                ],
            );
            let first_record = store.read_record(&first).unwrap();
            agent_task_lifecycle::rewrite_record_for_test(&successor, |record| {
                *record.candidate_for_test() = first_record.candidate().cloned();
                *record.provider_executions_for_test() =
                    first_record.provider_executions().to_vec();
            })
            .unwrap();
            let mut promotion = persisted_promotion_for_attempt(&first).unwrap().unwrap();
            promotion.source.run_id = Some(successor.clone());
            store
                .record_promotion(&successor, serde_json::to_value(&promotion).unwrap())
                .unwrap();
            let recipe = recipes.load_recipe(&cook_id).unwrap();
            options = super::super::cook_attempt_request(
                &recipe,
                &successor,
                &super::super::CookAttemptTransport::Recorded(
                    options.provider_transport.attempt_dispatcher.clone(),
                ),
            )
            .unwrap();
            successor
        } else {
            first.clone()
        };
        feedback_store
            .acknowledge_attempt(&cook_id, &[feedback], Some(&run_id))
            .unwrap();
        let recipe_store = CookRecipeStore::from_current_data_root().unwrap();
        let finalizations = std::cell::Cell::new(0);
        let runtime = CookRuntime::with_finalizer(
            Arc::new(UnusedExecutor),
            &recipe_store,
            &store,
            |store, _, id, _| {
                finalizations.set(finalizations.get() + 1);
                let receipt = serde_json::json!({"status": "review_ready", "run_id": id, "pr_url": "https://github.com/example/repo/pull/1"});
                store.record_cook_finalization(id, receipt.clone())?;
                Ok(receipt)
            },
            &noop_cook_progress_observer,
        );
        let report =
            CookService::run(options, runtime.replay_keeping_recorded_transport()).unwrap();
        let attempts = recipes.load_recipe(&cook_id).unwrap().attempts.len();
        let gate_runs = || std::fs::read_to_string(&ledger).unwrap().lines().count();
        let feedback_state = || feedback_store.list(&cook_id).unwrap()[0].state.clone();
        // Each promotion runs the stalled gate once: the Cook owns the
        // re-gate, so the gate does not also re-run itself (#19693), and
        // no base checkout runs it either (#20058).
        let passes = unavailable_runs <= regates;
        let promotions = if passes {
            unavailable_runs + 1
        } else {
            1 + regates
        };
        assert_eq!(gate_runs(), promotions, "{case}");
        if passes {
            assert_eq!(report.exit_code, 0, "{case}: {report:#?}");
            assert_eq!(report.value.status, CookStatus::ReviewReady, "{case}");
            assert_eq!(finalizations.get(), 1, "{case}");
            assert_eq!(
                feedback_state(),
                crate::agent_task_feedback::FeedbackState::Consumed,
                "{case}"
            );
            return;
        }
        assert_eq!(finalizations.get(), 0, "{case}");
        assert_eq!(
            report.value.status,
            CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
            "{case}"
        );
        let reason = report.value.stop_reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("homeboy agent-task recover"),
            "{case}: {reason}"
        );
        assert!(
            reason.contains("gate infrastructure timeout"),
            "{case}: {reason}"
        );
        assert_ne!(report.exit_code, 0, "{case}");
        assert!(
            store.read_record(&run_id).unwrap().state().is_terminal(),
            "{case}"
        );
        let stopped = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        assert_eq!(
            stopped.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
            "{case}"
        );
        let gate = &stopped.deterministic_gates[0];
        assert_eq!(
            (gate.status, gate.termination),
            (
                crate::agent_task_gate::AgentTaskGateStatus::Unavailable,
                crate::agent_task_gate::AgentTaskGateTermination::NoProgress
            ),
            "{case}"
        );
        assert_eq!(
            feedback_state(),
            crate::agent_task_feedback::FeedbackState::Pending,
            "{case}"
        );
        // Only the attempt that received the feedback may publish it: any
        // other attempt's candidate never saw it (#19591).
        let unconsumed = |carrier: &str| {
            crate::agent_task_feedback::unconsumed(&store, &cook_id, Some(carrier)).len()
        };
        assert_eq!(unconsumed(&run_id), 0, "{case}");
        if follow_up {
            assert_eq!(unconsumed(&first), 1, "{case}");
        }
        // Not "published, review it there", and not a new agent attempt.
        let plan = crate::agent_task_service::plan_cook_recovery(&cook_id).unwrap();
        assert_eq!(plan.run_id, run_id, "{case}");
        assert_eq!(
            plan.step,
            crate::agent_task_service::CookRecoveryStep::Regate,
            "{case}: {plan:?}"
        );
        let performer = RegatePublishRecoveryPerformer {
            existing_pr: follow_up.then(|| pr.clone()),
            created: Default::default(),
            updated: Default::default(),
        };
        let (recovered, exit) =
            crate::agent_task_service::recover_cook(&cook_id, Default::default(), &performer)
                .unwrap();
        assert_eq!(exit, 0, "{case}: {recovered:#?}");
        assert_eq!(
            recovered.step,
            crate::agent_task_service::CookRecoveryStep::Regate,
            "{case}"
        );
        let published = &recovered.result.as_ref().unwrap()["status"];
        assert!(
            published == "review_ready" || published == "draft_published",
            "{case}: {recovered:#?}"
        );
        assert_eq!(gate_runs(), unavailable_runs + 1, "{case}");
        if follow_up {
            assert_eq!(
                performer.created.get(),
                0,
                "{case}: published into the open PR"
            );
            assert_eq!(performer.updated.get(), 1, "{case}");
        } else {
            assert_eq!(performer.created.get(), 1, "{case}");
        }
        assert_eq!(
            feedback_state(),
            crate::agent_task_feedback::FeedbackState::Consumed,
            "{case}"
        );
        assert_eq!(
            recipes.load_recipe(&cook_id).unwrap().attempts.len(),
            attempts,
            "{case}: no further agent attempt"
        );
    });
}

/// A test runner that cannot launch its Playwright browser never judged the
/// candidate, even if the immutable base passed. Preserve the same attempt.
#[cfg(unix)]
#[test]
fn missing_playwright_browser_blocks_cook_without_another_agent_attempt() {
    use crate::agent_task_service::{recover_cook, CookRecoveryRequest};
    with_corrected_gate_failure(false, |mut options, target| {
        let cook_id = options.identity.cook_id.clone();
        let run_id = options.identity.initial_run_id.clone();
        persist_deferred_fixture(&run_id);
        options.retry_policy.max_attempts = 3;
        options.gates.verify = vec![
            "test ! -f target/browser-installed".to_string(),
            concat!(
                "test -f target/browser-installed && exit 0; ",
                "echo \"Error: browserType.launch: Executable doesn't exist at .cache/ms-playwright/chromium/chrome\" >&2; ",
                "exit 1"
            ).to_string(),
        ];
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&cook_id).unwrap();
        recipe.gate_policy = serde_json::to_value(&options.gates).unwrap();
        recipe.retry_budget["max_attempts"] = serde_json::json!(3);
        recipes.persist_recipe(&recipe).unwrap();
        let store = test_lifecycle_store();
        let recipe_store = CookRecipeStore::from_current_data_root().unwrap();
        let runtime = CookRuntime::with_finalizer(
            Arc::new(UnusedExecutor),
            &recipe_store,
            &store,
            |_, _, _, _| panic!("an infrastructure-failed gate must not publish"),
            &noop_cook_progress_observer,
        );
        let result =
            CookService::run(options, runtime.replay_keeping_recorded_transport()).unwrap();
        assert_eq!(result.value.attempts.len(), 1, "{:#?}", result.value);
        assert!(
            result.value.attempts[0]
                .feedback
                .as_ref()
                .is_some_and(|feedback| feedback.follow_up_request.is_none()),
            "{:#?}",
            result.value
        );
        assert_ne!(result.exit_code, 0);
        assert_eq!(result.value.status, CookStatus::BlockedEnvironment);
        assert_eq!(recipes.load_recipe(&cook_id).unwrap().attempts.len(), 1);
        let reason = result.value.stop_reason.as_deref().unwrap_or_default();
        assert!(reason.contains("npx playwright install"), "{reason}");
        assert!(
            reason.contains(&format!("homeboy agent-task recover {cook_id} --regate")),
            "{reason}"
        );
        let record = store.read_record(&run_id).unwrap();
        let state = agent_task_lifecycle::CookRunState::of(&record);
        assert_eq!(
            state.phase,
            agent_task_lifecycle::CookRunPhase::CandidateRecoverable,
            "{state:?}"
        );
        assert!(state.allows_regate(), "{state:?}");
        assert!(store
            .read_cook_index(&cook_id)
            .map_or(true, |index| index.cancellation_fence.is_none()));

        assert_eq!(
            crate::agent_task_service::plan_cook_recovery(&run_id)
                .unwrap()
                .step,
            crate::agent_task_service::CookRecoveryStep::Regate
        );
        std::fs::create_dir_all(target.join("target")).unwrap();
        std::fs::write(target.join("target/browser-installed"), "").unwrap();
        let (recovery, exit) = recover_cook(
            &run_id,
            CookRecoveryRequest {
                regate: true,
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        assert_eq!(exit, 0, "{recovery:#?}");
        assert!(persisted_promotion_for_attempt(&run_id)
            .unwrap()
            .unwrap()
            .applied_with_passing_verdict());
        assert_eq!(recipes.load_recipe(&cook_id).unwrap().attempts.len(), 1);
    });
}

/// #18556: `recover --regate` with the no-progress window disabled runs the
/// recorded silent gate, which outlasts its declared window, to green and
/// publishes the candidate without a provider attempt; the budget override is
/// recorded as operator authority on the replacement proof.
/// `assert_unavailable_gate_recovery` covers the kill that leads here.
#[cfg(unix)]
#[test]
fn unavailable_candidate_regates_under_operator_no_progress_budget_and_publishes() {
    with_corrected_gate_failure(false, |mut options, _| {
        let cook_id = options.identity.cook_id.clone();
        let run_id = options.identity.initial_run_id.clone();
        persist_deferred_fixture(&run_id);
        let mut stopped = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        stopped.deterministic_gates[0].termination =
            crate::agent_task_gate::AgentTaskGateTermination::NoProgress;
        test_lifecycle_store()
            .record_promotion(&run_id, serde_json::to_value(stopped).unwrap())
            .unwrap();
        let runs = tempfile::tempdir().unwrap();
        let ledger = runs.path().join("runs");
        // The machine-local ledger path travels as gate env so the visible
        // gate stays reviewer-safe.
        options
            .gates
            .gate_environment
            .variables
            .insert("GATE_RUN_LEDGER".to_string(), ledger.display().to_string());
        // Silent and idle past the 1s window, then green on the candidate.
        options.gates.verify = vec![
            "echo run >> \"$GATE_RUN_LEDGER\"; sleep 3; test \"$(cat tracked.txt)\" = promoted"
                .to_string(),
        ];
        options.gates.gate_timeout_seconds = 60;
        options.gates.gate_no_progress_timeout_seconds = 1;
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(&cook_id).unwrap();
        recipe.gate_policy = serde_json::to_value(&options.gates).unwrap();
        recipes.persist_recipe(&recipe).unwrap();

        let plan = crate::agent_task_service::plan_cook_recovery(&run_id).unwrap();
        assert_eq!(
            plan.step,
            crate::agent_task_service::CookRecoveryStep::Regate,
            "{plan:?}"
        );
        let (report, exit) = crate::agent_task_service::recover_cook(
            &run_id,
            crate::agent_task_service::CookRecoveryRequest {
                regate: true,
                regate_inputs: crate::agent_task_service::CookRegateInputs {
                    gate_no_progress_timeout_seconds: Some(0),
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
        assert_eq!(report.result.as_ref().unwrap()["status"], "review_ready");
        assert_eq!(
            report
                .regate
                .as_ref()
                .unwrap()
                .gate_no_progress_timeout_seconds,
            Some(0)
        );
        assert_eq!(std::fs::read_to_string(&ledger).unwrap().lines().count(), 1);
        let promotion = persisted_promotion_for_attempt(&run_id).unwrap().unwrap();
        assert!(promotion.finalization_eligible(), "{promotion:#?}");
        assert_eq!(
            promotion.provenance["replacement_gate_proof"]["kind"],
            "declared"
        );
        let authorization = promotion.provenance["replacement_gate_proof"]
            ["operator_authorization"]
            .as_str()
            .unwrap_or_default();
        assert!(
            authorization.contains("no-progress limit disabled"),
            "{authorization}"
        );
    });
}

#[test]
fn a_finished_failing_replacement_run_is_replaced_without_interrupted_rerun_authority() {
    with_corrected_gate_failure(false, |options, _target| {
        let run_id = &options.identity.initial_run_id;
        let failed = corrected_replacement_gates(run_id, "test \"$(cat tracked.txt)\" != promoted")
            .expect("the failing replacement gate run is recorded");
        assert!(!failed.finalization_eligible(), "{failed:#?}");
        assert!(replacement_gate_fence(run_id).is_null());

        let replacement =
            corrected_replacement_gates(run_id, "test \"$(cat tracked.txt)\" = promoted")
                .expect("a finished failing run is replaced with external-proof authority only");
        assert_eq!(replacement.status, AgentTaskPromotionStatus::Applied);
        assert!(replacement_gate_fence(run_id).is_null());
    });
}

#[test]
fn replacement_disk_preflight_refusal_is_unfenced_and_retryable() {
    use crate::agent_task_gate::placement;
    struct ReserveRecovery;
    impl placement::LabGateTransport for ReserveRecovery {
        fn recovery_runner(&self) -> Option<String> {
            // Observe during refusal, before the public path's returned-error
            // cleanup: preflight must never have written a fence at all.
            assert!(replacement_gate_fence("run-corrected-gate").is_null());
            Some("reserve-recovery-lab".to_string())
        }
        fn execute(
            &self,
            _: &std::path::Path,
            _: &placement::LabGateRequest,
            _: Option<&crate::agent_task_gate::GateSupervision>,
        ) -> Result<placement::LabGateReceipt> {
            unreachable!("local refusal must not dispatch")
        }
    }
    struct Restore(Arc<dyn placement::LabGateTransport>);
    impl Drop for Restore {
        fn drop(&mut self) {
            placement::register_lab_gate_transport(self.0.clone());
        }
    }
    with_corrected_gate_failure(false, |options, _target| {
        let _restore = Restore(placement::active_transport());
        placement::register_lab_gate_transport(Arc::new(ReserveRecovery));
        let mut config = homeboy_core::defaults::load_config();
        config.retention.shared_store_reserve_bytes = u64::MAX;
        homeboy_core::defaults::save_config(&config).unwrap();
        let run_id = &options.identity.initial_run_id;
        let refused = regate_with_gates(
            run_id,
            VerifyGateOptions {
                verify: vec!["test \"$(cat tracked.txt)\" = promoted".to_string()],
                gate_environment: crate::agent_task_gate::AgentTaskGateEnvironmentPolicy {
                    shared_cargo_target: Some(true),
                    ..Default::default()
                },
                ..Default::default()
            },
            "operator authorized corrected candidate-bound gates",
        )
        .expect_err("impossible reserve refuses before command start");
        assert!(format!("{refused:?}").contains("--gate-runner reserve-recovery-lab"));
        assert!(replacement_gate_fence(run_id).is_null());
        let replacement =
            corrected_replacement_gates(run_id, "test \"$(cat tracked.txt)\" = promoted")
                .expect("refusal must not require interrupted-rerun authorization");
        assert_eq!(replacement.status, AgentTaskPromotionStatus::Applied);
    });
}

#[test]
fn a_replacement_refused_before_its_gates_leaves_no_fence() {
    with_corrected_gate_failure(false, |options, target| {
        let run_id = &options.identity.initial_run_id;
        // A destination tree that diverged from the candidate's refuses
        // before any gate runs.
        let tracked = target.join("tracked.txt");
        let promoted = std::fs::read_to_string(&tracked).unwrap();
        std::fs::write(&tracked, "diverged\n").unwrap();
        let refused = corrected_replacement_gates(run_id, "test \"$(cat tracked.txt)\" = promoted")
            .expect_err("a diverged destination refuses before any gate runs");
        assert!(format!("{refused:?}").contains("but the promotion destination tree is"));
        assert!(replacement_gate_fence(run_id).is_null());

        std::fs::write(&tracked, promoted).unwrap();
        let replacement =
            corrected_replacement_gates(run_id, "test \"$(cat tracked.txt)\" = promoted")
                .expect("the retry needs no interrupted-rerun authority");
        assert_eq!(replacement.status, AgentTaskPromotionStatus::Applied);
    });
}

#[test]
fn replacement_gates_follow_lab_placement_without_controller_reserve_preflight() {
    use crate::agent_task_gate::placement;
    struct RunnerTransport {
        previous: Arc<dyn placement::LabGateTransport>,
        requests: Arc<std::sync::Mutex<Vec<placement::LabGateRequest>>>,
    }
    impl placement::LabGateTransport for RunnerTransport {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &std::path::Path,
            request: &placement::LabGateRequest,
            supervision: Option<&crate::agent_task_gate::GateSupervision>,
        ) -> Result<placement::LabGateReceipt> {
            if request.runner_id != "replacement-placement-runner" {
                return self.previous.execute(cwd, request, supervision);
            }
            self.requests.lock().unwrap().push(request.clone());
            // Simulate the runner's independent environment. The controller's
            // deliberately impossible reserve must never be admitted locally.
            let mut environment = request.environment.clone();
            environment.lab_runner = None;
            environment.shared_cargo_target = Some(false);
            let mut report = crate::agent_task_gate::run_gate_command_with_supervision(
                cwd,
                request.index,
                if request.preflight_only {
                    "true"
                } else {
                    &request.label
                },
                request.visibility,
                request.reveal_policy,
                None,
                supervision,
                &environment,
                &[],
            )?;
            report.environment.lab_runner = Some(request.runner_id.clone());
            if request.preflight_only {
                report.status = crate::agent_task_gate::AgentTaskGateStatus::Skipped;
            }
            Ok(placement::LabGateReceipt {
                schema: placement::LAB_GATE_RECEIPT_SCHEMA.to_string(),
                request_sha256: request.identity()?,
                candidate: request.candidate.clone(),
                execution_context: homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                    Some("controller-run"), &request.runner_id, "job", "homeboy", "reservation",
                )?.evidence_record()?,
                report, setup: vec![], readiness: request.preflight_only.then(|| serde_json::json!({"status":"ready"})), materialization: None, artifact_ref: None,
            })
        }
    }
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    placement::register_lab_gate_transport(Arc::new(RunnerTransport {
        previous: placement::active_transport(),
        requests: requests.clone(),
    }));
    with_corrected_gate_candidate_placement(true, |_, _, replacement| {
        let requests = requests.lock().unwrap();
        assert!(!requests.is_empty());
        assert!(requests
            .iter()
            .all(|request| request.runner_id == "replacement-placement-runner"));
        let proof = &replacement.provenance["replacement_gate_proof"]["environment_policy"][0];
        assert_eq!(proof["runner_id"], "replacement-placement-runner");
        assert_eq!(
            proof["lab_receipt"]["execution_context"]["context"]["runner_id"],
            "replacement-placement-runner"
        );
        assert!(replacement.deterministic_gates[0].lab_receipt.is_some());
    });
}

#[test]
fn replacement_gates_for_local_cooks_remain_local() {
    with_corrected_gate_candidate(|_, _, replacement| {
        assert!(replacement.deterministic_gates[0]
            .environment
            .lab_runner
            .is_none());
        assert!(replacement.deterministic_gates[0].lab_receipt.is_none());
    });
}

#[test]
fn corrected_gate_guided_continuation_publishes_without_provider_redispatch_and_replays() {
    with_corrected_gate_candidate(|options, _, _| {
        let recipe_store = CookRecipeStore::from_current_data_root().unwrap();
        let lifecycle_store = test_lifecycle_store();
        let mut backend = CaptureBackend {
            hydrate_run_id: Some(options.identity.initial_run_id.clone()),
            ..Default::default()
        };
        for _ in 0..2 {
            let runtime = CookRuntime::with_finalizer(
                Arc::new(UnusedExecutor),
                &recipe_store,
                &lifecycle_store,
                |store, options, run_id, promotion| {
                    publish_cook_candidate(
                        run_id,
                        CookPublication::Automatic(options, promotion),
                        &mut backend,
                        CookStores {
                            recipe: &recipe_store,
                            lifecycle: store,
                        },
                    )
                },
                &noop_cook_progress_observer,
            );
            let result =
                CookService::run(options.clone(), runtime.replay_keeping_recorded_transport())
                    .unwrap();
            assert_eq!(
                result.value.status.as_str(),
                "draft_published",
                "{:#?}",
                result.value
            );
            assert_eq!(result.exit_code, 0);
        }
        assert_eq!(backend.create_count, 1);
        assert!(backend.draft, "corrected gates do not verify a repro");
        assert!(backend
            .body
            .contains("test \"$(cat tracked.txt)\" = promoted"));
        assert!(!backend.body.contains(INVALID_GATE));
    });
}

#[test]
fn corrected_gate_recovery_rejects_missing_authority_history_and_candidate_drift() {
    with_corrected_gate_candidate(|options, target, replacement| {
        let store = test_lifecycle_store();
        let run_id = &options.identity.initial_run_id;
        for pointer in [
            "/provenance/replacement_gate_proof/operator_authorization",
            "/provenance/replacement_gate_proof/original_history/sha256",
        ] {
            let mut invalid = serde_json::to_value(&replacement).unwrap();
            *invalid.pointer_mut(pointer).unwrap() = Value::Null;
            store.record_promotion(run_id, invalid).unwrap();
            assert!(promote_or_load_attempt_in_store(&store, &options, run_id).is_err());
        }
        store
            .record_promotion(run_id, serde_json::to_value(&replacement).unwrap())
            .unwrap();
        std::fs::write(target.join("tracked.txt"), "drift\n").unwrap();
        assert!(promote_or_load_attempt_in_store(&store, &options, run_id).is_err());
        let candidate = homeboy_test_support::git::output(&target, &["rev-parse", "HEAD"]);
        assert!(adopt_cook_candidate(
            &options.identity.cook_id,
            &candidate,
            AgentTaskCandidateAdoptionOptions {
                executor: Some(Arc::new(UnusedExecutor)),
                backend: Some(&mut CaptureBackend::default()),
                ..Default::default()
            }
        )
        .is_err());
    });
}

#[test]
fn live_replacement_gate_fence_owner_vetoes_regate_without_rerunning() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-replacement-fence";
        let run_id = "run-replacement-fence";
        let target = tempfile::tempdir().expect("target");
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit run");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("link attempt");

        let mut failed = promotion_with_existing_path(run_id, target.path());
        failed.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
        failed.deterministic_gates[0].status = crate::agent_task_gate::AgentTaskGateStatus::Failed;
        failed.deterministic_gates[0].exit_code = 1;
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(failed).unwrap())
            .expect("record failed promotion");
        let lifecycle_store = AgentTaskLifecycleStore::from_environment().expect("store");
        mark_replacement_gate_execution_started(&lifecycle_store, run_id)
            .expect("persist start fence");
        let set_owner = |pid: u32| {
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                set_replacement_gate_owner(record, pid);
            })
            .expect("set fence owner");
        };
        set_owner(std::process::id());

        let gate_log = target.path().join("must-not-run");
        let live_error = super::super::cook_promotion::regate_candidate_gates(
            cook_id,
            VerifyGateOptions {
                verify: vec![format!("printf ran > {}", gate_log.display())],
                ..Default::default()
            },
            (
                crate::agent_task_service::ReplacementGateProofKind::Replaced,
                "Chris approved corrected gate evidence".to_string(),
            ),
            Some("Chris approved rerunning after the interrupted executor".to_string()),
        )
        .expect_err("a live interrupted owner must veto an authorized rerun");
        assert_eq!(
            live_error.details["recovery"]["kind"],
            "replacement_gate_execution_live"
        );
        assert!(!gate_log.exists());
        assert!(
            agent_task_lifecycle::operation_claim(
                run_id,
                "verify-replacement:run-replacement-fence"
            )
            .expect("read claim")
            .expect("claim retained")
            .state
                == agent_task_lifecycle::ClaimState::Failed
        );
    });
}

#[test]
fn cook_follow_up_store_boundary_accepts_local_execution_and_rejects_split_roots() {
    let first = homeboy_core::test_support::HermeticTestContext::new();
    let second = homeboy_core::test_support::HermeticTestContext::new();
    let recipe_store = CookRecipeStore::new(first.path_roots());
    let lifecycle_store = AgentTaskLifecycleStore::new(first.path_roots());
    let other_lifecycle_store = AgentTaskLifecycleStore::new(second.path_roots());

    validate_cook_follow_up_stores(&recipe_store, &lifecycle_store).unwrap();

    let split_root_error =
        validate_cook_follow_up_stores(&recipe_store, &other_lifecycle_store).unwrap_err();
    assert!(split_root_error
        .to_string()
        .contains("recipe and lifecycle stores must share one data root"));
}

#[test]
fn persisted_promotion_from_another_attempt_is_rejected() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-persisted";
        let run_id = "run-persisted";
        let plan = AgentTaskPlan::new(cook_id, Vec::new());
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .unwrap();
        agent_task_lifecycle::record_promotion(
            run_id,
            serde_json::to_value(promotion("different-run")).unwrap(),
        )
        .unwrap();

        let error = persisted_promotion_for_attempt(cook_id).unwrap_err();
        assert!(error.message.contains("does not belong to this attempt"));
        assert_eq!(error.details["requested_run_id"], cook_id);
        assert_eq!(error.details["resolved_run_id"], run_id);
        assert_eq!(error.details["promotion_run_id"], "different-run");
        assert!(persisted_promotion_for_attempt(run_id).is_err());
    });
}

#[test]
fn cook_observer_failures_record_non_authoritative_delivery_events() {
    let left_context = homeboy_core::test_support::HermeticTestContext::new();
    let left = AgentTaskLifecycleStore::new(left_context.path_roots());
    let run_id = "same-cook-observer-run";
    let plan = AgentTaskPlan::new("observer-root-proof", Vec::new());

    left.submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(serde_json::json!({})))
        .expect("seed the run");
    let observer = |_: &CookProgressEvent<'_>| {
        Err(Error::internal_io(
            "Broken pipe (os error 32)",
            Some("write submitting client stdout".to_string()),
        ))
    };

    report_cook_progress_with_activity(
        &left,
        Some(&observer),
        "same-cook-observer",
        run_id,
        "promotion",
        1,
        None,
        None,
        None,
        None,
    )
    .expect("observer failure remains non-authoritative");

    let left_record = left.read_record(run_id).expect("left record after");
    assert_eq!(
        left_record.metadata()["cook_observer_events"][0]["kind"],
        "delivery_failed"
    );
    assert_eq!(
        left_record.metadata()["cook_observer_events"][0]["phase"],
        "promotion"
    );
}

#[test]
fn finalization_dossier_and_backend_hydration_use_explicit_lifecycle_store() {
    let left_context = homeboy_core::test_support::HermeticTestContext::new();
    let left_recipe_store = CookRecipeStore::new(left_context.path_roots());
    let left_lifecycle_store = AgentTaskLifecycleStore::new(left_context.path_roots());
    let cook_id = "same-cook-finalization-dossier";
    let run_id = "same-run-finalization-dossier";
    let target = tempfile::tempdir().expect("fixture target");

    let mut left_options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    left_options.identity.initial_run_id = run_id.to_string();
    left_options.identity.initial_plan.tasks[0].executor.model = Some("left-model".to_string());
    {
        let (recipe_store, lifecycle_store, options, artifact_id) = (
            &left_recipe_store,
            &left_lifecycle_store,
            &left_options,
            "left-patch",
        );
        recipe_store.persist_initial_recipe(options).unwrap();
        lifecycle_store
            .submit_plan_with_runtime_admission(&options.identity.initial_plan, run_id, |_| {
                Ok(serde_json::json!({}))
            })
            .unwrap();
        lifecycle_store
            .record_cook_attempt(cook_id, 1, run_id)
            .unwrap();
        lifecycle_store
            .record_run_aggregate(
                run_id,
                &options.identity.initial_plan,
                &review_form_aggregate(&options.identity.initial_plan),
            )
            .unwrap();
        let mut rooted_promotion = promotion_with_existing_path(run_id, target.path());
        rooted_promotion.candidate.as_mut().unwrap().candidate_sha = artifact_id.to_string();
        lifecycle_store
            .record_promotion(run_id, serde_json::to_value(rooted_promotion).unwrap())
            .unwrap();
    }

    let promotion = promotion_with_existing_path(run_id, target.path());
    let left = cook_finalization_options_with_stores(
        &left_recipe_store,
        &left_lifecycle_store,
        &left_options,
        run_id,
        &promotion,
        Vec::new(),
        None,
    )
    .unwrap();
    assert_eq!(
        left.review_dossier.ai_assistance.model,
        "fixture · route left-model"
    );

    let mut backend = RealAgentTaskPrFinalizationBackend;
    let left_proof = backend
        .hydrate_gate_proof_in_store(&left_lifecycle_store, run_id)
        .unwrap();
    assert_eq!(
        left_proof
            .promotion
            .candidate
            .as_ref()
            .unwrap()
            .candidate_sha,
        "left-patch"
    );

    {
        let (recipe_store, lifecycle_store, options) =
            (&left_recipe_store, &left_lifecycle_store, &left_options);
        let mut backend = CaptureBackend {
            synthetic_gate_proof: Some(promotion.clone()),
            ..Default::default()
        };
        let finalization = publish_cook_candidate(
            run_id,
            CookPublication::Automatic(options, &promotion),
            &mut backend,
            CookStores {
                recipe: recipe_store,
                lifecycle: lifecycle_store,
            },
        )
        .unwrap();

        assert_eq!(finalization["status"], "draft_published");
        assert!(backend.created);
        assert!(lifecycle_store
            .read_record(run_id)
            .unwrap()
            .cook_delivery()
            .artifacts()
            .finalization
            .is_some());
    }
}

/// Register a repository-root component and a nested component sharing one
/// Git remote, plus a separate checkout with the identical remote: the
/// overlapping-registration case where Cook carries its selected component
/// through admission, gates, and finalization.
fn register_shared_repository_components(home: &std::path::Path) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("fixture root");
    let primary_a = dir.path().join("blocks-engine");
    let primary_b = primary_a.join("packages/php-transformer");
    let checkout = dir.path().join("checkout");
    for path in [&primary_a, &checkout] {
        std::fs::create_dir_all(path).expect("checkout dir");
        homeboy_core::test_support::run_git_fixture_command(path, &["init", "-q"]);
        homeboy_core::test_support::run_git_fixture_command(
            path,
            &[
                "remote",
                "add",
                "origin",
                "https://example.test/org/shared-repo.git",
            ],
        );
    }
    std::fs::create_dir_all(&primary_b).expect("nested component checkout");
    let registrations = home.join(".config/homeboy/components");
    std::fs::create_dir_all(&registrations).expect("component registrations");
    for (id, path) in [
        ("blocks-engine", &primary_a),
        ("php-transformer", &primary_b),
    ] {
        std::fs::write(
            registrations.join(format!("{id}.json")),
            serde_json::json!({
                "local_path": path,
                "remote_url": "https://github.com/example/shared-repo.git",
            })
            .to_string(),
        )
        .expect("register component");
    }
    (dir, checkout)
}

/// Finalization uses the admitted component instead of rediscovering it from
/// a checkout shared by multiple components.
#[test]
fn cook_promotion_finalization_resolves_review_profile_via_recorded_component_identity_for_shared_repository_worktree(
) {
    homeboy_core::test_support::with_isolated_home(|home| {
        let (_fixture_root, checkout) = register_shared_repository_components(home.path());

        // Cook durably records the component it admitted the run against, and
        // finalization reuses that recorded identity instead of re-deriving it
        // from the bare worktree path.
        let cook_id = "cook-14725-recorded";
        let run_id = "cook-14725-recorded-run";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
        // The controller's selected component can be carried in the gate
        // environment without repository-identity metadata (as with an
        // explicit --repo selection). Finalization must preserve it instead
        // of inferring from the overlapping checkout path.
        options.gates.gate_environment.admitted_component_id = Some("php-transformer".to_string());
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit run");
        seed_review_form_aggregate(run_id, &options.identity.initial_plan);
        let promotion = promotion_with_existing_path(run_id, &checkout);
        // Building the finalization options is exactly where `resolve_review_profile`
        // is called (`cook_finalization_options_with_stores_and_review_form`); a
        // real end-to-end publish is unrelated git-identity/drift machinery this
        // test does not need to exercise.
        let finalization = cook_finalization_options(&options, run_id, &promotion, Vec::new())
            .expect("recorded component identity resolves the shared-repository worktree");
        assert_eq!(finalization.path, checkout.to_str().unwrap());
    });
}

/// #20471: a component whose CI runs Homeboy's release derives the bump from
/// commit subjects, so a declared title with no type prefix never reaches the
/// publisher unchanged; publication stops for `recover --title`, as recovery
/// itself would.
#[test]
fn ci_released_component_never_publishes_a_title_without_a_type_prefix() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let checkout = tempfile::tempdir().expect("checkout");
        homeboy_core::test_support::run_git_fixture_command(checkout.path(), &["init", "-q"]);
        let registrations = home.path().join(".config/homeboy/components");
        std::fs::create_dir_all(&registrations).expect("component registrations");
        std::fs::write(
            registrations.join("ci-released.json"),
            serde_json::json!({
                "local_path": checkout.path(),
                "remote_url": "https://github.com/example/ci-released.git",
                "release": { "owner": "ci" },
            })
            .to_string(),
        )
        .expect("register component");

        let cook_id = "cook-20471";
        let run_id = "cook-20471-attempt-1";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
        options.finalization.title = String::new();
        options.gates.gate_environment.admitted_component_id = Some("ci-released".to_string());
        options.finalization.no_finalize = false;
        project_initial_finalizing_review_form_contract(&mut options)
            .expect("project review-form contract");
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit run");
        let mut aggregate = review_form_aggregate(&options.identity.initial_plan);
        let prose = "Fold wrappers by geometry alone when their rules are compiled";
        aggregate.outcomes[0].outputs["review_form"]["pr_title"] = prose.into();
        agent_task_lifecycle::record_run_aggregate(
            run_id,
            &options.identity.initial_plan,
            &aggregate,
        )
        .unwrap();
        let promotion = promotion_with_existing_path(run_id, checkout.path());

        let error = cook_finalization_options(&options, run_id, &promotion, Vec::new())
            .expect_err("a title without a type prefix is not published");
        assert_eq!(error.details["field"], "title");
        assert!(
            error.message.contains("recover <ID> --title"),
            "{}",
            error.message
        );
    });
}

#[test]
fn cook_publishes_task_worktree_that_predates_controller_manifest() {
    homeboy_core::test_support::with_isolated_home(|_| {
        use homeboy_core::{component, deps, worktree};

        let repo = tempfile::tempdir().unwrap();
        let primary = repo.path().join("fixture");
        std::fs::create_dir(&primary).unwrap();
        let git =
            |path: &std::path::Path, args: &[&str]| homeboy_test_support::git::output(path, args);
        git(&primary, &["init", "-b", "main"]);
        git(&primary, &["config", "user.name", "Test"]);
        git(&primary, &["config", "user.email", "test@example.com"]);
        std::fs::write(primary.join("tracked.txt"), "base\n").unwrap();
        git(&primary, &["add", "tracked.txt"]);
        git(&primary, &["commit", "-m", "base"]);
        let base_sha = git(&primary, &["rev-parse", "HEAD"]);
        let run_id = "cook-19278-attempt-1";
        component::write_standalone_component_config(&component::Component {
            id: "fixture".into(),
            local_path: primary.display().to_string(),
            ..Default::default()
        })
        .unwrap();
        let record = worktree::create(worktree::WorktreeCreateOptions {
            component_id: "fixture".into(),
            branch: "fix/8058".into(),
            from: Some("main".into()),
            task_url: None,
            run_id: Some(run_id.into()),
            cleanup_policy: None,
            require_handoff_freshness: false,
            source_path: primary.to_str().map(str::to_owned),
        })
        .unwrap()
        .record;
        let target = std::path::Path::new(&record.worktree_path);
        std::fs::write(
            primary.join("homeboy.json"),
            r#"{"id":"fixture","remote_path":"from-controller-manifest"}"#,
        )
        .unwrap();
        git(&primary, &["add", "homeboy.json"]);
        git(&primary, &["commit", "-m", "register component upstream"]);

        let component = deps::resolve_checkout_component(Some("fixture"), target).unwrap();
        assert_eq!(component.local_path, record.worktree_path);
        assert_eq!(component.remote_path, "from-controller-manifest");

        let unmanaged = repo.path().join("fixture@unmanaged");
        git(
            &primary,
            &[
                "worktree",
                "add",
                "--detach",
                unmanaged.to_str().unwrap(),
                &base_sha,
            ],
        );
        let error = deps::resolve_checkout_component(Some("fixture"), &unmanaged).unwrap_err();
        assert!(
            error.to_string().contains("has no portable manifest"),
            "{error}"
        );

        std::fs::write(target.join("tracked.txt"), "candidate\n").unwrap();
        git(target, &["commit", "-am", "candidate"]);
        let candidate_sha = git(target, &["rev-parse", "HEAD"]);
        let tree_sha = git(target, &["rev-parse", "HEAD^{tree}"]);
        let mut options =
            batch_cook_options("cook-19278", Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.into();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".into());
        options.gates.gate_environment.admitted_component_id = Some("fixture".into());
        options.workspace.to_worktree = record.id.clone();
        options.workspace.source_worktree_path = Some(target.to_path_buf());
        persist_initial_recipe(&options).unwrap();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id)).unwrap();
        seed_review_form_aggregate(run_id, &options.identity.initial_plan);

        let mut proof = serde_json::to_value(promotion_with_existing_path(run_id, target)).unwrap();
        proof["to_worktree"] = serde_json::json!(record.id);
        proof["target"]["worktree"] = serde_json::json!(record.id);
        proof["changed_files"] = serde_json::json!(["tracked.txt"]);
        proof["verified_base"] = serde_json::json!({"base": "main", "sha": base_sha});
        proof["candidate"] = serde_json::json!({
            "base_sha": base_sha, "candidate_sha": candidate_sha, "tree_sha": tree_sha,
        });
        let checkout = serde_json::json!({
            "schema": "homeboy/agent-task-gate-candidate-checkout/v2",
            "commit": candidate_sha, "tree": tree_sha,
        });
        proof["deterministic_gates"][0]["candidate_checkout"] = checkout.clone();
        proof["provenance"]["candidate_checkout"] = checkout;
        let promotion: AgentTaskPromotionReport = serde_json::from_value(proof).unwrap();
        let mut backend = CaptureBackend {
            synthetic_gate_proof: Some(promotion.clone()),
            commit_real: true,
            ..Default::default()
        };
        publish_cook_candidate(
            run_id,
            CookPublication::Automatic(&options, &promotion),
            &mut backend,
            test_publication_stores(
                &CookRecipeStore::from_current_data_root().unwrap(),
                &test_lifecycle_store(),
            ),
        )
        .expect("publish the verified candidate from its manifest-less base");
        assert!(backend.created);
        let published = backend.pushed_sha.as_deref().expect("published commit");
        assert_eq!(
            git(target, &["diff", "--name-only", &base_sha, published]),
            "tracked.txt"
        );
        assert!(!target.join("homeboy.json").exists());
    });
}

/// #14725: the recovered-candidate branch after a Cook gate failure
/// (`manual_finalization: true`) must reuse the component identity Cook
/// recorded at admission with no new required `--recover` argument.

/// #14725: when the durable record predates the recorded-identity fix (or is a
/// standalone manual finalization with no Cook lineage), `--component` may be
/// supplied alongside `--recover` instead of the combination being rejected.

#[test]
fn interrupted_attempt_does_not_change_the_only_substantive_disclosure() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-11252-interrupted";
        let first_run_id = cook_id;
        let second_run_id = "cook-11252-interrupted-attempt-2";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = first_run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.backend = "second-provider".to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("second-model".to_string());
        options.gates.verify = vec!["cargo test --locked agent_task_promotion --lib".to_string()];
        persist_initial_recipe(&options).expect("persist interrupted recipe");
        // The retry names the interrupted source, which produced no candidate,
        // so its binding carries a null tree (#18256).
        let mut second_plan = options.identity.initial_plan.clone();
        second_plan.tasks[0].inputs["cook_loop"]["artifact_provenance"] = serde_json::json!({
            "source_run_id": first_run_id,
            "source_task_id": second_plan.tasks[0].task_id,
            "source_candidate_tree_sha": null,
        });
        super::super::record_recipe_attempt(cook_id, 2, second_run_id, &second_plan)
            .expect("persist substantive retry");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(first_run_id))
            .expect("materialize interrupted attempt");
        agent_task_lifecycle::submit_plan(&second_plan, Some(second_run_id))
            .expect("materialize substantive retry");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            first_run_id,
        )
        .expect("index interrupted attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            2,
            second_run_id,
        )
        .expect("index substantive retry");
        seed_review_form_aggregate(second_run_id, &second_plan);

        let mut backend = CaptureBackend::default();
        publish_cook_candidate(
            second_run_id,
            CookPublication::Automatic(&options, &promotion(second_run_id)),
            &mut backend,
            test_publication_stores(
                &CookRecipeStore::from_current_data_root().unwrap(),
                &test_lifecycle_store(),
            ),
        )
        .expect("finalize the only authenticated implementation");

        assert!(
            backend.body.contains("second-provider") && backend.body.contains("route second-model"),
            "{}",
            backend.body
        );
        assert!(
            !backend.body.contains("Implementation 1:"),
            "{}",
            backend.body
        );
    });
}

#[test]
fn green_retry_after_verified_no_change_attempt_finalizes_its_contribution_chain() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-15923-no-change-chain";
        let first_run_id = "cook-15923-no-change-chain-attempt-1";
        let unchanged_run_id = "cook-15923-no-change-chain-attempt-2";
        let green_run_id = "cook-15923-no-change-chain-attempt-3";
        let first_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let unchanged_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = first_run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.backend = "first-provider".to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("first-model".to_string());
        options.finalization.title.clear();
        options.finalization.commit_message.clear();
        options.gates.verify = vec!["cargo test --locked agent_task_promotion --lib".to_string()];
        let first_plan = options.identity.initial_plan.clone();
        let task_id = first_plan.tasks[0].task_id.clone();
        persist_initial_recipe(&options).expect("persist recipe");

        let mut unchanged_plan = first_plan.clone();
        unchanged_plan.tasks[0].executor.backend = "abstaining-provider".to_string();
        unchanged_plan.tasks[0].executor.model = Some("abstaining-model".to_string());
        unchanged_plan.tasks[0].inputs["cook_loop"]["artifact_provenance"] = serde_json::json!({
            "source_run_id": first_run_id,
            "source_task_id": task_id,
            "source_candidate_tree_sha": first_sha,
        });
        let mut green_plan = first_plan.clone();
        green_plan.tasks[0].executor.backend = "third-provider".to_string();
        green_plan.tasks[0].executor.model = Some("third-model".to_string());
        green_plan.tasks[0].inputs["cook_loop"]["artifact_provenance"] = serde_json::json!({
            "source_run_id": unchanged_run_id,
            "source_task_id": task_id,
            "source_candidate_tree_sha": unchanged_sha,
        });
        for (attempt, run_id, plan) in [
            (1, first_run_id, &first_plan),
            (2, unchanged_run_id, &unchanged_plan),
            (3, green_run_id, &green_plan),
        ] {
            if attempt > 1 {
                super::super::record_recipe_attempt(cook_id, attempt, run_id, plan)
                    .expect("persist bound retry");
            }
            agent_task_lifecycle::submit_plan(plan, Some(run_id)).expect("materialize attempt");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                attempt,
                run_id,
            )
            .expect("index attempt");
        }
        for (run_id, plan, title, summary, change, delivery) in [
            (
                first_run_id,
                &first_plan,
                "feat(events): separate venue and address",
                "Split the venue name from its address.",
                "Add coverage for same-place evidence.",
                serde_json::json!([
                    {"item": "Split venue and address", "status": "delivered"},
                    {"item": "Pass style checks", "status": "not_delivered", "reason": "Pending formatting"}
                ]),
            ),
            (
                green_run_id,
                &green_plan,
                "fix(events): align assignments",
                "Align assignments for the style check.",
                "Format the new assignment.",
                serde_json::json!([{"item": "Pass style checks", "status": "delivered"}]),
            ),
        ] {
            let mut aggregate = review_form_aggregate(plan);
            let form = &mut aggregate.outcomes[0].outputs["review_form"];
            form["pr_title"] = serde_json::json!(title);
            form["summary"] = serde_json::json!(summary);
            form["what_changed"] = serde_json::json!([change]);
            form["delivery"] = delivery;
            agent_task_lifecycle::record_run_aggregate(run_id, plan, &aggregate).unwrap();
        }
        seed_review_form_aggregate(unchanged_run_id, &unchanged_plan);

        let mut first_promotion = promotion(first_run_id);
        first_promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
        first_promotion.source.task_id = task_id.clone();
        first_promotion.candidate.as_mut().unwrap().tree_sha = first_sha.to_string();
        agent_task_lifecycle::record_promotion(
            first_run_id,
            serde_json::to_value(first_promotion).unwrap(),
        )
        .expect("persist gate-failed source promotion");
        let mut unchanged_promotion = promotion(unchanged_run_id);
        unchanged_promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges);
        unchanged_promotion.source.task_id = task_id.clone();
        unchanged_promotion.candidate.as_mut().unwrap().tree_sha = unchanged_sha.to_string();
        unchanged_promotion.changed_files.clear();
        unchanged_promotion.deterministic_gates.clear();
        unchanged_promotion.gate_results.clear();
        let record_unchanged_promotion = |promotion: &AgentTaskPromotionReport| {
            agent_task_lifecycle::record_promotion(
                unchanged_run_id,
                serde_json::to_value(promotion).unwrap(),
            )
            .expect("persist no-change promotion");
        };
        let assert_binding_fails_closed = |reason: &str| {
            let error = publish_cook_candidate(
                green_run_id,
                CookPublication::Automatic(&options, &promotion(green_run_id)),
                &mut CaptureBackend::default(),
                test_publication_stores(
                    &CookRecipeStore::from_current_data_root().unwrap(),
                    &test_lifecycle_store(),
                ),
            )
            .expect_err(reason);
            assert!(
                error
                    .to_string()
                    .contains("does not match its persisted promotion"),
                "{reason}: {error}"
            );
        };
        // An empty promotion without Homeboy's unchanged-checkout proof is not
        // a verified no-change link.
        record_unchanged_promotion(&unchanged_promotion);
        assert_binding_fails_closed("an unverified empty source fails closed");
        let mut unchanged_aggregate = review_form_aggregate(&unchanged_plan);
        unchanged_aggregate.outcomes[0].metadata
            [crate::agent_task::HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY] = Value::Bool(true);
        agent_task_lifecycle::record_run_aggregate(
            unchanged_run_id,
            &unchanged_plan,
            &unchanged_aggregate,
        )
        .expect("persist verified unchanged aggregate");
        // Passing through a no-change link stays bound to its persisted
        // promotion: a digest that does not match still fails closed.
        let mut drifted = unchanged_promotion.clone();
        drifted.candidate.as_mut().unwrap().tree_sha = first_sha.to_string();
        record_unchanged_promotion(&drifted);
        assert_binding_fails_closed("a drifted no-change binding fails closed");
        record_unchanged_promotion(&unchanged_promotion);

        let mut backend = CaptureBackend::default();
        publish_cook_candidate(
            green_run_id,
            CookPublication::Automatic(&options, &promotion(green_run_id)),
            &mut backend,
            test_publication_stores(
                &CookRecipeStore::from_current_data_root().unwrap(),
                &test_lifecycle_store(),
            ),
        )
        .expect("a green candidate after a verified no-change attempt finalizes");
        assert_eq!(backend.title, "feat(events): separate venue and address");
        assert_eq!(backend.commit_message, backend.title);
        assert!(!backend.body.contains("Pending formatting"));
        for expected in [
            "Split the venue name from its address. Align assignments for the style check.",
            "Add coverage for same-place evidence.",
            "Format the new assignment.",
            "Delivered: Split venue and address",
            "Delivered: Pass style checks",
            "Implementation 1: first-provider · route first-model",
            "Implementation 2: third-provider · route third-model",
        ] {
            assert!(
                backend.body.contains(expected),
                "missing {expected}: {}",
                backend.body
            );
        }
        assert!(
            !backend.body.contains("abstaining") && !backend.body.contains("Implementation 3"),
            "a no-change attempt authored nothing: {}",
            backend.body
        );
    });
}

/// Publishes through the capture GitHub backend; every provider step panics.
struct CapturePublishRecoveryPerformer {
    gate_proof: AgentTaskPromotionReport,
    live_base: Option<String>,
    created: std::cell::Cell<bool>,
    pushed: std::cell::Cell<bool>,
    draft: std::cell::Cell<bool>,
    create_count: std::cell::Cell<usize>,
    title: std::cell::RefCell<String>,
    body: std::cell::RefCell<String>,
    review_executor: Option<SharedAgentTaskExecutor>,
}

impl CapturePublishRecoveryPerformer {
    fn new(gate_proof: AgentTaskPromotionReport) -> Self {
        Self {
            gate_proof,
            live_base: None,
            created: Default::default(),
            pushed: Default::default(),
            draft: Default::default(),
            create_count: Default::default(),
            title: Default::default(),
            body: Default::default(),
            review_executor: None,
        }
    }
}

impl crate::agent_task_service::CookRecoveryPerformer for CapturePublishRecoveryPerformer {
    fn review_executor(&self) -> Option<SharedAgentTaskExecutor> {
        self.review_executor.clone()
    }

    fn preflight_continue_cook(
        &self,
        run_id: &str,
        _rearm: bool,
    ) -> Result<(serde_json::Value, i32)> {
        panic!("a verified candidate must not preflight continuation of {run_id}")
    }

    fn retry(&self, run_id: &str) -> Result<(serde_json::Value, i32)> {
        panic!("a verified candidate must not retry {run_id}")
    }

    fn reconcile(&self, run_id: &str) -> Result<(serde_json::Value, i32)> {
        panic!("a verified candidate must not reconcile {run_id}")
    }

    fn adopt(&self, run_id: &str, candidate_ref: &str) -> Result<(serde_json::Value, i32)> {
        panic!("a verified candidate must not adopt {candidate_ref} into {run_id}")
    }

    fn publish(
        &self,
        run_id: &str,
        request: &crate::agent_task_service::CookPublishRequest,
        preflight: bool,
    ) -> Result<(serde_json::Value, i32)> {
        let mut backend = CaptureBackend {
            synthetic_gate_proof: Some(self.gate_proof.clone()),
            live_base: self.live_base.clone(),
            committed_sha: self.live_base.as_ref().and_then(|_| {
                self.gate_proof
                    .candidate
                    .as_ref()
                    .map(|candidate| candidate.candidate_sha.clone())
            }),
            ..Default::default()
        };
        let value = test_publish_recovery(run_id, request, preflight, &mut backend, &mut |args| {
            assert!(request.partial, "unexpected tracker call {args:?}");
            match args[1] {
                "list" => Ok("[]".into()),
                "create" => Ok("https://github.com/o/tracker/issues/2".into()),
                "view" => Ok(r#"{"comments":[]}"#.into()),
                "comment" => Ok(String::new()),
                other => panic!("unexpected tracker operation {other}"),
            }
        })?;
        self.created.set(self.created.get() || backend.created);
        self.pushed.set(self.pushed.get() || backend.pushed);
        self.draft.set(self.draft.get() || backend.draft);
        self.create_count
            .set(self.create_count.get() + backend.create_count);
        if backend.created {
            *self.title.borrow_mut() = backend.title;
            *self.body.borrow_mut() = backend.body;
        }
        Ok((value, 0))
    }
}

#[test]
fn operator_verified_incomplete_cook_publishes_complete() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-operator-acceptance";
        let run_id = "cook-operator-acceptance-attempt-1";
        let target = tempfile::tempdir().unwrap();
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.into();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".into());
        persist_initial_recipe(&options).unwrap();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .unwrap();
        let mut aggregate = review_form_aggregate(&options.identity.initial_plan);
        aggregate.outcomes[0].outputs["review_form"]["completion"] =
            serde_json::json!("incomplete");
        aggregate.outcomes[0].outputs["review_form"]["incomplete_reason"] =
            serde_json::json!("Live acceptance unavailable in sandbox.");
        test_lifecycle_store()
            .record_run_aggregate(run_id, &options.identity.initial_plan, &aggregate)
            .unwrap();
        let request = crate::agent_task_service::CookPublishRequest {
            // Operator evidence is usually a multi-line list.
            evidence: Some(
                "- Live Lab acceptance passed with the candidate build.\n\n- History lists the detached Cook.\n".into(),
            ),
            ..Default::default()
        };
        let promotion = promotion_with_existing_path(run_id, target.path());
        let mut backend = CaptureBackend {
            synthetic_gate_proof: Some(promotion.clone()),
            ..Default::default()
        };
        // No persisted green proof means no attestation and no publication.
        assert!(test_publish_with_review_inputs(run_id, &request, false, &mut backend).is_err());
        assert!(!backend.created);
        let mut failed = promotion.clone();
        failed.deterministic_gates[0].status = crate::agent_task_gate::AgentTaskGateStatus::Failed;
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&failed).unwrap())
            .unwrap();
        assert!(test_publish_with_review_inputs(run_id, &request, false, &mut backend).is_err());
        assert!(test_lifecycle_store()
            .read_record(run_id)
            .unwrap()
            .candidate_acceptance()
            .operator_acceptance
            .is_none());
        // #19572: a gate that only timed out never judged the candidate. The
        // refusal names the regate that replaces it with operator gates.
        let mut timed_out = promotion.clone();
        timed_out.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable);
        timed_out.deterministic_gates[0].status =
            crate::agent_task_gate::AgentTaskGateStatus::Unavailable;
        timed_out.normalize_gate_outcome();
        assert!(timed_out.status.gate_deferred());
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&timed_out).unwrap())
            .unwrap();
        let error =
            test_publish_with_review_inputs(run_id, &request, false, &mut backend).unwrap_err();
        assert!(
            error.message.contains("--regate --placement local")
                && error.message.contains("--regate --promotion @FILE"),
            "{error:?}"
        );
        let partial = test_publish_recovery(
            run_id,
            &crate::agent_task_service::CookPublishRequest {
                partial: true,
                ..Default::default()
            },
            false,
            &mut backend,
            &mut |args: &[&str]| panic!("unexpected tracker call {args:?}"),
        )
        .unwrap_err();
        assert!(
            partial.message.contains("--regate --placement local")
                && partial.message.contains("--regate --promotion @FILE"),
            "{partial:?}"
        );
        assert!(!backend.created);
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&promotion).unwrap())
            .unwrap();
        let publish = |preflight, backend: &mut CaptureBackend| {
            test_publish_with_review_inputs(run_id, &request, preflight, backend)
        };
        // Even valid operator evidence must not reserve the route if the
        // finalization engine refuses the durable candidate.
        let mut mismatched = promotion.clone();
        mismatched.changed_files.push("unexpected.rs".into());
        backend.synthetic_gate_proof = Some(mismatched);
        assert!(publish(false, &mut backend).is_err());
        assert!(!backend.pushed);
        assert!(test_lifecycle_store()
            .read_record(run_id)
            .unwrap()
            .candidate_acceptance()
            .operator_acceptance
            .is_none());
        backend.synthetic_gate_proof = Some(promotion);
        // Preflight accepts operator markup without recording acceptance or opening a PR.
        let markup = crate::agent_task_service::CookPublishRequest {
            evidence: Some("passed </details>".into()),
            ..Default::default()
        };
        let preflight =
            test_publish_with_review_inputs(run_id, &markup, true, &mut backend).unwrap();
        assert_eq!(preflight["status"], "validated");
        assert_eq!(backend.create_count, 0);
        assert!(test_lifecycle_store()
            .read_record(run_id)
            .unwrap()
            .candidate_acceptance()
            .operator_acceptance
            .is_none());
        assert_eq!(publish(true, &mut backend).unwrap()["status"], "validated");
        assert!(test_lifecycle_store()
            .read_record(run_id)
            .unwrap()
            .candidate_acceptance()
            .operator_acceptance
            .is_none());
        let result = publish(false, &mut backend).unwrap();
        assert_eq!(result["status"], "review_ready");
        assert_eq!(backend.create_count, 1);
        assert!(backend.body.contains("## Evidence"), "{}", backend.body);
        assert!(
            backend
                .body
                .contains("Operator-verified acceptance: Live Lab acceptance passed"),
            "{}",
            backend.body
        );
        assert!(
            backend
                .body
                .contains("Operator-verified acceptance: History lists the detached Cook."),
            "{}",
            backend.body
        );
        let record = agent_task_lifecycle::reconcile_status(run_id).unwrap();
        assert_eq!(super::super::cook_summary(&record).status, "review_ready");
        assert_eq!(
            record.state(),
            homeboy_lifecycle_contract::RunExecutionState::Succeeded
        );
        assert!(record.cook_delivery().partial_delivery.is_none());
        assert_eq!(
            test_lifecycle_store()
                .read_aggregate(run_id)
                .unwrap()
                .outcomes[0]
                .outputs["review_form"],
            aggregate.outcomes[0].outputs["review_form"]
        );
        publish(false, &mut backend).unwrap();
        assert_eq!(backend.create_count, 1, "replay must not create another PR");

        // Operator preflight echoes raw evidence, not a dossier. Render it using
        // the same evidence builder as publication and the published dossier.
        let mut dossier: crate::agent_task_review_dossier::AgentTaskReviewDossier =
            serde_json::from_value(result["review_dossier"].clone()).unwrap();
        dossier.evidence = super::super::cook_promotion::operator_acceptance_evidence(
            preflight["evidence"].as_str().unwrap(),
        );
        let body =
            crate::agent_task_review_dossier::render_review_dossier(&dossier, &Default::default());
        assert!(body.contains("passed &lt;/details>"), "{body}");
        assert!(!body.contains("passed </details>"), "{body}");
    });
}

#[test]
fn green_incomplete_cook_publishes_partial_and_keeps_remaining_scope_on_its_issue() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-partial-19171";
        let run_id = "cook-partial-19171-attempt-1";
        let source = "https://github.com/o/tracker/issues/1";
        let target = tempfile::tempdir().unwrap();
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.into();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".into());
        options.workspace.source_refs = vec![source.into()];
        persist_initial_recipe(&options).unwrap();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .unwrap();
        let mut aggregate = review_form_aggregate(&options.identity.initial_plan);
        aggregate.outcomes[0].outputs["review_form"]["completion"] =
            serde_json::json!("incomplete");
        aggregate.outcomes[0].outputs["review_form"]["incomplete_reason"] =
            serde_json::json!("Six remaining files need migration.");
        test_lifecycle_store()
            .record_run_aggregate(run_id, &options.identity.initial_plan, &aggregate)
            .unwrap();
        let promotion = promotion_with_existing_path(run_id, target.path());
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&promotion).unwrap())
            .unwrap();
        let mut backend = CaptureBackend {
            synthetic_gate_proof: Some(promotion),
            ..Default::default()
        };
        let partial = crate::agent_task_service::CookPublishRequest {
            partial: true,
            ..Default::default()
        };
        // Preflight validates without publishing or touching the tracker.
        let preflight = test_publish_recovery(
            run_id,
            &partial,
            true,
            &mut backend,
            &mut |args: &[&str]| panic!("unexpected tracker call {args:?}"),
        )
        .unwrap();
        assert_eq!(preflight["status"], "validated");
        assert!(!backend.pushed);
        assert!(test_lifecycle_store()
            .read_record(run_id)
            .unwrap()
            .cook_delivery()
            .partial_delivery
            .is_none());
        let mut calls = Vec::new();
        let mut tracker = |args: &[&str]| -> Result<String> {
            calls.push(args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>());
            match args[1] {
                "view" => Ok(serde_json::json!({"comments": []}).to_string()),
                "comment" => Ok(String::new()),
                other => panic!("unexpected tracker operation {other}"),
            }
        };
        let result = test_publish_recovery(
            run_id,
            &crate::agent_task_service::CookPublishRequest {
                partial: true,
                ..Default::default()
            },
            false,
            &mut backend,
            &mut tracker,
        )
        .unwrap();
        assert_eq!(result["status"], "succeeded_partial");
        let record = agent_task_lifecycle::reconcile_status(run_id).unwrap();
        assert_eq!(
            super::super::cook_summary(&record).status,
            "succeeded_partial"
        );
        assert!(
            backend.body.contains("Six remaining files need migration."),
            "{}",
            backend.body
        );
        assert!(backend.body.contains(source), "{}", backend.body);
        // The remaining scope lands on the source issue; no second issue is filed.
        let comments: Vec<_> = calls.iter().filter(|args| args[1] == "comment").collect();
        assert_eq!(comments.len(), 1, "{calls:?}");
        assert_eq!(comments[0][2], source);
        let body = comments[0].last().unwrap();
        assert!(body.contains(result["pr_url"].as_str().unwrap()));
        assert!(body.contains("Six remaining files need migration."));
        assert!(body.len() < 2_000);
        let published_comments: Vec<_> = calls
            .iter()
            .filter(|args| args[1] == "comment")
            .map(|args| args.last().unwrap().clone())
            .collect();
        let create_count = backend.create_count;
        let mut retry_tracker = |args: &[&str]| -> Result<String> {
            assert_eq!(
                args[1], "view",
                "retry must not create issues or duplicate comments"
            );
            Ok(serde_json::json!({"comments": published_comments.iter()
                .map(|body| serde_json::json!({"body": body})).collect::<Vec<_>>()})
            .to_string())
        };
        test_publish_recovery(
            run_id,
            &crate::agent_task_service::CookPublishRequest {
                partial: true,
                ..Default::default()
            },
            false,
            &mut backend,
            &mut retry_tracker,
        )
        .unwrap();
        assert_eq!(
            backend.create_count, create_count,
            "retry must reuse the PR"
        );
        let persisted = test_lifecycle_store().read_aggregate(run_id).unwrap();
        assert_eq!(
            persisted.outcomes[0].outputs["review_form"],
            aggregate.outcomes[0].outputs["review_form"]
        );
        assert_eq!(
            serde_json::json!(
                test_lifecycle_store()
                    .read_record(run_id)
                    .unwrap()
                    .cook_delivery()
                    .partial_delivery
            ),
            serde_json::json!({
                "remaining_scope": "Six remaining files need migration.",
                "source": source,
            })
        );
    });
}

/// #19807: every publish entry asks the one derived candidate proof, so a
/// failed or baseline-red candidate (#19943) is refused by all four with the
/// same regate refusal.
#[test]
fn every_publish_entry_makes_the_same_candidate_proof_decision() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-candidate-proof-19807";
        let run_id = "cook-candidate-proof-19807-attempt-1";
        let target = tempfile::tempdir().unwrap();
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.into();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".into());
        options.workspace.source_refs = vec!["https://github.com/o/tracker/issues/1".into()];
        persist_initial_recipe(&options).unwrap();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .unwrap();
        let mut aggregate = review_form_aggregate(&options.identity.initial_plan);
        aggregate.outcomes[0].outputs["review_form"]["completion"] =
            serde_json::json!("incomplete");
        aggregate.outcomes[0].outputs["review_form"]["incomplete_reason"] =
            serde_json::json!("Live acceptance unavailable in sandbox.");
        test_lifecycle_store()
            .record_run_aggregate(run_id, &options.identity.initial_plan, &aggregate)
            .unwrap();

        let green = promotion_with_existing_path(run_id, target.path());
        let mut failed = green.clone();
        failed.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
        failed.deterministic_gates[0].status = crate::agent_task_gate::AgentTaskGateStatus::Failed;
        failed.deterministic_gates[0].exit_code = 1;

        const REFUSAL: &str = "candidate gates are not finalization-eligible";
        // A decision is either publication or the candidate-proof refusal.
        let refusal = |result: Result<()>| match result {
            Ok(()) => None,
            Err(error) if error.message.contains(REFUSAL) => Some(error.message),
            Err(error) => panic!("unexpected non-proof refusal: {error:?}"),
        };
        for (name, candidate) in [("failed", &failed)] {
            agent_task_lifecycle::record_promotion(
                run_id,
                serde_json::to_value(candidate).unwrap(),
            )
            .unwrap();
            let backend = || CaptureBackend {
                synthetic_gate_proof: Some(candidate.clone()),
                ..Default::default()
            };
            let decisions = [
                (
                    "cook finalize",
                    refusal(
                        publish_cook_candidate(
                            run_id,
                            CookPublication::Automatic(&options, candidate),
                            &mut backend(),
                            test_publication_stores(
                                &CookRecipeStore::from_current_data_root().unwrap(),
                                &test_lifecycle_store(),
                            ),
                        )
                        .map(drop),
                    ),
                ),
                (
                    "recover publish",
                    refusal(
                        test_publish_with_review_inputs(
                            run_id,
                            &Default::default(),
                            true,
                            &mut backend(),
                        )
                        .map(drop),
                    ),
                ),
                (
                    "publish evidence",
                    refusal(
                        test_publish_with_review_inputs(
                            run_id,
                            &crate::agent_task_service::CookPublishRequest {
                                evidence: Some("Live acceptance passed.".into()),
                                ..Default::default()
                            },
                            true,
                            &mut backend(),
                        )
                        .map(drop),
                    ),
                ),
                (
                    "publish partial",
                    refusal(
                        test_publish_recovery(
                            run_id,
                            &crate::agent_task_service::CookPublishRequest {
                                partial: true,
                                ..Default::default()
                            },
                            true,
                            &mut backend(),
                            &mut |args: &[&str]| panic!("unexpected tracker call {args:?}"),
                        )
                        .map(drop),
                    ),
                ),
            ];
            for (entry, decision) in &decisions {
                assert_eq!(
                    decision, &decisions[0].1,
                    "{name}: {entry} disagrees with cook finalize"
                );
            }
            assert!(
                decisions[0].1.as_deref().is_some_and(|message| {
                    message.contains("--regate --placement local")
                        && message.contains("--regate --promotion @FILE")
                }),
                "{name}: {decisions:?}"
            );
        }
    });
}

#[test]
fn malformed_agent_review_form_recovers_by_publishing_a_supplied_form() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-16441";
        let run_id = "cook-16441-attempt-1";
        let target = tempfile::tempdir().expect("fixture target");
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit run");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("link recipe attempt");
        seed_substantive_candidate_aggregate(
            run_id,
            &options.identity.initial_plan,
            &target.path().join("candidate.patch"),
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        // The agent's form cannot be parsed at all, so publishing proves it
        // is never read alongside the supplied form.
        let mut aggregate = agent_task_lifecycle::read_aggregate(run_id).unwrap();
        aggregate.outcomes[0].outputs = serde_json::json!({
            "review_form": { "summary": 42, "completion": "All gates passed." }
        });
        test_lifecycle_store()
            .record_run_aggregate(run_id, &options.identity.initial_plan, &aggregate)
            .unwrap();
        let applied = promotion_with_existing_path(run_id, target.path());
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&applied).unwrap())
            .expect("record verified promotion");
        let performer = CapturePublishRecoveryPerformer::new(applied);

        // An unusable agent form never dispatches a review-only follow-up:
        // recovery publishes, as a draft without an operator form (#17671).
        assert_eq!(
            crate::agent_task_service::plan_cook_recovery(cook_id)
                .expect("plan the verified candidate")
                .step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );
        // Preflight validates the draft `recover` would publish, rather than
        // refusing the agent's unusable form.
        let (preview, _) = crate::agent_task_service::recover_cook(
            cook_id,
            crate::agent_task_service::CookRecoveryRequest {
                preflight: true,
                ..Default::default()
            },
            &performer,
        )
        .expect("preflight validates the draft publication");
        assert!(preview.failure.is_none(), "{:?}", preview.failure);
        assert_eq!(
            preview.admission.expect("publication preview")["status"],
            "validated"
        );
        assert!(!performer.created.get());

        let (published, exit_code) = crate::agent_task_service::recover_cook(
            cook_id,
            crate::agent_task_service::CookRecoveryRequest {
                publish: crate::agent_task_service::CookPublishRequest {
                    review_form: Some(supplied_test_review_form()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &performer,
        )
        .expect("recover publishes the supplied form");
        assert_eq!(exit_code, 0, "{:?}", published.failure);
        assert_eq!(
            published.step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );
        let result = published.result.expect("publication report");
        assert_eq!(result["status"], "draft_published");
        assert_eq!(
            result["review_dossier"]["summary"],
            "Close the issue by guarding the reload path."
        );
        assert!(performer.created.get());
    });
}

/// #19749: a gated candidate whose provider left no review-form title, under
/// the conventional-commit policy, publishes through `recover --title`. No
/// type is synthesized from the tracker or goal (#19674), so without the
/// operator's title recovery refuses and names the `--title` command it runs.
#[test]
fn title_less_gated_candidate_publishes_through_recover_title() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-19749";
        let run_id = "cook-19749-attempt-1";
        let target = tempfile::tempdir().expect("fixture target");
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
        // The Cook recorded no operator title and its goal is not conventional.
        options.finalization.title = String::new();
        options.identity.initial_plan.metadata =
            serde_json::json!({ "cook_goal": "Move the harness out of the plugin" });
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit run");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("link recipe attempt");
        // The provider timed out after the gated candidate: no review form.
        seed_substantive_candidate_aggregate(
            run_id,
            &options.identity.initial_plan,
            &target.path().join("candidate.patch"),
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        let applied = promotion_with_existing_path(run_id, target.path());
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&applied).unwrap())
            .expect("record verified promotion");
        let performer = CapturePublishRecoveryPerformer::new(applied);

        // (operator --title, published PR title; None = refused naming `--title`)
        let cases = [
            (None, None),
            (Some("Move the harness"), None),
            (
                Some("refactor(lab): Move the harness"),
                Some("refactor(lab): Move the harness"),
            ),
        ];
        for (title, published_title) in cases {
            let outcome = crate::agent_task_service::recover_cook(
                cook_id,
                crate::agent_task_service::CookRecoveryRequest {
                    publish: crate::agent_task_service::CookPublishRequest {
                        title: title.map(str::to_string),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &performer,
            );
            match published_title {
                Some(expected) => {
                    let (report, exit_code) = outcome.expect("recover publishes");
                    assert_eq!(exit_code, 0, "{:?}", report.failure);
                    assert_eq!(
                        report.step,
                        crate::agent_task_service::CookRecoveryStep::Publish
                    );
                    assert_eq!(
                        report.result.expect("publication")["status"],
                        "draft_published"
                    );
                    assert_eq!(*performer.title.borrow(), expected);
                }
                None => {
                    let refusal = match outcome {
                        Err(error) => error.to_string(),
                        Ok((report, _)) => format!("{:?}", report.failure),
                    };
                    assert!(refusal.contains("title"), "{title:?}: {refusal}");
                    if title.is_none() {
                        assert!(
                            refusal.contains("homeboy agent-task recover <ID> --title"),
                            "{refusal}"
                        );
                    }
                    assert!(!performer.created.get(), "{title:?} must not publish");
                }
            }
        }
    });
}

/// #20438: a gated candidate whose review form is unavailable (the provider
/// timed out with a tool call in flight) never publishes under the task's own
/// title. Publication stops in the recoverable missing-title state, and
/// `recover --title` publishes a body that starts with the closing reference
/// for the task's `Fixes` line.
#[test]
fn review_form_unavailable_stops_for_recover_title_and_leads_with_fixes_line() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-20438";
        let run_id = "cook-20438-attempt-1";
        let target = tempfile::tempdir().expect("fixture target");
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
        options.finalization.title = String::new();
        // The task's headline is a valid subject, so only the missing form
        // keeps it from becoming the PR title.
        options.identity.initial_plan.metadata = serde_json::json!({
            "cook_goal": "fix(selector): Selector compilation regresses visual parity"
        });
        options.identity.initial_plan.tasks[0].instructions =
            "Fixes https://github.com/Extra-Chill/homeboy/issues/20438\n\nKeep parity.".to_string();
        options.workspace.source_refs =
            vec!["https://github.com/Extra-Chill/homeboy/issues/20438".to_string()];
        let worktree = target.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        homeboy_test_support::git::output(&worktree, &["init", "-q"]);
        homeboy_test_support::git::output(
            &worktree,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/Extra-Chill/homeboy.git",
            ],
        );
        homeboy_test_support::git::output(
            &worktree,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit run");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("link recipe attempt");
        seed_substantive_candidate_aggregate(
            run_id,
            &options.identity.initial_plan,
            &target.path().join("candidate.patch"),
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        let store = test_lifecycle_store();
        let plan = store.read_controller_plan(run_id).unwrap();
        let mut aggregate = store.read_aggregate(run_id).unwrap();
        aggregate.outcomes[0]
            .diagnostics
            .push(crate::agent_task::AgentTaskDiagnostic {
                class: crate::agent_task_provider::TOOL_CALL_IN_FLIGHT.to_string(),
                message: "tool call in flight (900000 ms): cargo test".to_string(),
                data: serde_json::json!({}),
            });
        agent_task_lifecycle::record_run_aggregate(run_id, &plan, &aggregate).unwrap();
        let applied = promotion_with_existing_path(run_id, &worktree);
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&applied).unwrap())
            .expect("record verified promotion");
        let performer = CapturePublishRecoveryPerformer::new(applied);
        let recover = |title: Option<&str>| {
            crate::agent_task_service::recover_cook(
                cook_id,
                crate::agent_task_service::CookRecoveryRequest {
                    publish: crate::agent_task_service::CookPublishRequest {
                        title: title.map(str::to_string),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &performer,
            )
        };

        let refusal = match recover(None) {
            Err(error) => error.to_string(),
            Ok((report, _)) => format!("{:?}", report.failure),
        };
        assert!(
            refusal.contains("homeboy agent-task recover <ID> --title"),
            "{refusal}"
        );
        assert!(!performer.created.get(), "no PR under the task's title");

        let (report, exit_code) = recover(Some("fix(selector): keep rule_matches parity"))
            .expect("recover --title publishes");
        assert_eq!(exit_code, 0, "{:?}", report.failure);
        assert!(performer.created.get());
        assert_eq!(
            *performer.title.borrow(),
            "fix(selector): keep rule_matches parity"
        );
        let body = performer.body.borrow();
        // Cook wraps its publication in managed markers (#20431).
        let published = body
            .strip_prefix("<!-- homeboy:publication:start -->\n")
            .unwrap_or(&body);
        assert!(
            published.starts_with("Closes #20438\n\n## Summary"),
            "{body}"
        );
    });
}

/// A review continuation whose provider writes `outputs` and records the
/// review-only request it was given (#20482).
#[derive(Clone)]
struct RecordingReviewContinuationExecutor {
    outputs: Value,
    requests: Arc<std::sync::Mutex<Vec<crate::agent_task::AgentTaskRequest>>>,
}

impl AgentTaskExecutorAdapter for RecordingReviewContinuationExecutor {
    fn execute(
        &self,
        request: crate::agent_task::AgentTaskRequest,
        _context: crate::agent_task_scheduler::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        self.requests.lock().unwrap().push(request.clone());
        crate::agent_task::AgentTaskOutcome {
            task_id: request.task_id,
            status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
            outputs: self.outputs.clone(),
            metadata: serde_json::json!({ "model": "fixture-review-model" }),
            ..Default::default()
        }
    }
}

/// #20482: a Cook whose gates are green but whose session ended before its
/// review gets one review-only continuation. When the continuation writes
/// the form, the PR carries its conventional title and summary. When it
/// writes nothing, the Cook stops with the typed `review_missing` reason
/// rather than a title validation error, and a flagless `recover` runs the
/// continuation again.
#[test]
fn green_cook_with_missing_review_runs_review_continuation_or_stops_review_missing() {
    for (case, outputs) in [
        ("reviewed", test_review_form_outputs()),
        ("empty", serde_json::json!({})),
        // #20972: the continuation is a provider session on this host.
        ("denied", test_review_form_outputs()),
        // #21118: a read-only turn cannot vouch for a stopped agent's diff.
        ("unconfirmed", test_review_form_outputs()),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = format!("cook-20482-{case}");
            let run_id = format!("{cook_id}-attempt-1");
            let target = tempfile::tempdir().expect("fixture target");
            let mut options =
                batch_cook_options(&cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
            options.identity.initial_run_id = run_id.clone();
            options.identity.initial_plan.tasks[0].executor.model =
                Some("fixture-model".to_string());
            // A title chosen before the run does not confirm its candidate.
            options.finalization.title = if case == "unconfirmed" {
                "fix(selector): chosen at submission".to_string()
            } else {
                String::new()
            };
            persist_initial_recipe(&options).expect("persist recipe");
            agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
                .expect("submit run");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                &cook_id,
                1,
                &run_id,
            )
            .expect("link recipe attempt");
            // The session ended after the gated candidate: no review form.
            seed_substantive_candidate_aggregate(
                &run_id,
                &options.identity.initial_plan,
                &target.path().join("candidate.patch"),
                "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
            );
            if case == "unconfirmed" {
                let store = test_lifecycle_store();
                let plan = store.read_controller_plan(&run_id).unwrap();
                let mut aggregate = store.read_aggregate(&run_id).unwrap();
                let outcome = &mut aggregate.outcomes[0];
                outcome.metadata["timeout_recovery"] = serde_json::json!({ "incomplete": true });
                outcome
                    .diagnostics
                    .push(crate::agent_task::AgentTaskDiagnostic {
                        class: crate::agent_task_provider::TOOL_CALL_IN_FLIGHT.to_string(),
                        message: "tool call in flight (900 ms): cargo test".to_string(),
                        data: serde_json::json!({}),
                    });
                agent_task_lifecycle::record_run_aggregate(&run_id, &plan, &aggregate).unwrap();
            }
            let applied = promotion_with_existing_path(&run_id, target.path());
            agent_task_lifecycle::record_promotion(
                &run_id,
                serde_json::to_value(&applied).unwrap(),
            )
            .expect("record verified promotion");
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut performer = CapturePublishRecoveryPerformer::new(applied);
            performer.review_executor = Some(Arc::new(RecordingReviewContinuationExecutor {
                outputs: outputs.clone(),
                requests: requests.clone(),
            }));

            let policy = target.path().join("policy.json");
            std::fs::write(&policy, r#"{"placement":{"local":"denied"}}"#).unwrap();
            let _policy = (case == "denied").then(|| {
                homeboy_core::test_support::EnvVarGuard::set(
                    homeboy_core::placement_policy::HOST_POLICY_PATH_ENV,
                    &policy,
                )
            });

            let outcome = crate::agent_task_service::recover_cook(
                &cook_id,
                crate::agent_task_service::CookRecoveryRequest::default(),
                &performer,
            );

            let requests = requests.lock().unwrap();
            if matches!(case, "denied" | "unconfirmed") {
                assert!(requests.is_empty(), "{case}: no provider runs");
            } else {
                assert_eq!(requests.len(), 1, "{case}: one review-only continuation");
                let review = &requests[0];
                assert_eq!(review.policy.write, "none", "{case}");
                assert!(review.policy.permits_workspace_read_tool(), "{case}");
                assert!(review.expected_artifacts.is_empty(), "{case}");
                assert_eq!(review.inputs["cook_loop"]["review_continuation"], true);
            }
            match case {
                "reviewed" => {
                    let (report, exit_code) = outcome.expect("recover publishes the review");
                    assert_eq!(exit_code, 0, "{:?}", report.failure);
                    assert_eq!(
                        report.step,
                        crate::agent_task_service::CookRecoveryStep::Publish
                    );
                    assert!(performer.created.get());
                    assert_eq!(
                        *performer.title.borrow(),
                        "fix(agent-task): guard the reload render path"
                    );
                    let body = performer.body.borrow();
                    assert!(
                        body.contains("Close the issue by guarding the reload path."),
                        "{body}"
                    );
                }
                _ => {
                    let refusal = match outcome {
                        Err(error) => {
                            serde_json::json!({ "message": error.message, "details": error.details })
                        }
                        Ok((report, _)) => serde_json::to_value(report.failure).unwrap(),
                    };
                    assert_eq!(
                        refusal["details"]["delivery_blocker"], "review_missing",
                        "{refusal}"
                    );
                    let message = refusal["message"].as_str().unwrap_or_default();
                    assert!(
                        message.contains("review_missing")
                            && message.contains("homeboy agent-task recover ")
                            && !message.contains("needs a conventional commit subject"),
                        "{refusal}"
                    );
                    assert!(!performer.created.get(), "no PR without a review");
                    if case == "unconfirmed" {
                        assert!(
                            message.contains("cargo test") && message.contains("--title"),
                            "{refusal}"
                        );
                        let (report, exit_code) = crate::agent_task_service::recover_cook(
                            &cook_id,
                            crate::agent_task_service::CookRecoveryRequest {
                                publish: crate::agent_task_service::CookPublishRequest {
                                    title: Some("fix(selector): read by an operator".into()),
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                            &performer,
                        )
                        .expect("recover --title publishes");
                        assert_eq!(exit_code, 0, "{:?}", report.failure);
                        assert!(performer.created.get());
                    }
                }
            }
        });
    }
}

/// #17775: a gated candidate stopped at `candidate_recoverable` without a pull
/// request finalizes in one `recover` call: the destination branch is pushed
/// and a draft PR opened, with no provider dispatch and no manual git.
#[test]
fn gated_candidate_recovers_to_a_draft_pull_request_in_one_call() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-17775";
        let run_id = "cook-17775-attempt-1";
        let target = tempfile::tempdir().expect("fixture target");
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit run");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("link recipe attempt");
        // The provider left no review form; the candidate passed its gates.
        seed_substantive_candidate_aggregate(
            run_id,
            &options.identity.initial_plan,
            &target.path().join("candidate.patch"),
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        let applied = promotion_with_existing_path(run_id, target.path());
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&applied).unwrap())
            .expect("record verified promotion");
        let performer = CapturePublishRecoveryPerformer::new(applied);

        assert_eq!(
            crate::agent_task_service::plan_cook_recovery(cook_id)
                .expect("plan the gated candidate")
                .step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );

        let (published, exit_code) = crate::agent_task_service::recover_cook(
            cook_id,
            crate::agent_task_service::CookRecoveryRequest::default(),
            &performer,
        )
        .expect("one recover call finalizes the candidate");
        assert_eq!(exit_code, 0, "{:?}", published.failure);
        assert_eq!(
            published.step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );
        let result = published.result.expect("publication report");
        assert_eq!(result["status"], "draft_published", "{result}");
        assert!(
            performer.pushed.get(),
            "recover pushes the destination branch"
        );
        assert!(performer.created.get(), "recover opens the pull request");
        assert!(
            performer.draft.get(),
            "a candidate without a form opens a draft"
        );
        assert_eq!(performer.create_count.get(), 1);

        // Recovering the published Cook again opens no second pull request.
        let replan = crate::agent_task_service::plan_cook_recovery(cook_id)
            .expect("plan the published Cook");
        assert_ne!(
            replan.step,
            crate::agent_task_service::CookRecoveryStep::Publish,
            "a published candidate is not published again"
        );
        let _ = crate::agent_task_service::recover_cook(
            cook_id,
            crate::agent_task_service::CookRecoveryRequest::default(),
            &performer,
        );
        assert_eq!(performer.create_count.get(), 1);
    });
}

/// Controller failures address this invocation, even when the Cook index
/// still points at an older run.
#[test]
fn durable_controller_failure_reports_this_invocation_run_not_the_stale_cook_index() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-11114-controller-failure";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        persist_initial_recipe(&options).expect("persist durable recipe");
        agent_task_lifecycle::submit_plan(
            &options.identity.initial_plan,
            Some(&options.identity.initial_run_id),
        )
        .expect("materialize this invocation's run");

        // Leave the index on a prior invocation to distinguish it from this run.
        let stale_run_id = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&stale_run_id))
            .expect("materialize the prior session's run");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            &stale_run_id,
        )
        .expect("index the prior session's run");
        assert_eq!(
            agent_task_lifecycle::cook_index(cook_id)
                .expect("cook index")
                .latest_run_id,
            stale_run_id,
            "fixture must leave the cross-invocation index on the prior session's run"
        );

        let report = durable_cook_error_report(
            &options,
            Error::internal_unexpected("controller failed after durable creation"),
        )
        .expect("controller failure converts into the Cook result contract");

        assert_eq!(
            report.value.latest_run_id.as_deref(),
            Some(options.identity.initial_run_id.as_str()),
            "a controller failure must report THIS invocation's run"
        );
        assert!(
            report
                .value
                .invocation_run_ids
                .contains(&options.identity.initial_run_id),
            "invocation scope must not be empty just because no attempt report exists"
        );
        assert!(
            !report.value.invocation_run_ids.contains(&stale_run_id),
            "the prior session's run is history, not this invocation"
        );

        let context = report
            .value
            .failure_context
            .expect("durable failure context");
        assert_eq!(context.phase, "controller");
        assert_eq!(context.latest_run_id, options.identity.initial_run_id);
        for action in context.legal_actions.iter().chain(&context.next_actions) {
            // Candidate-selection actions intentionally address the selected
            // cross-invocation candidate; the run-addressed diagnostics must not.
            if !matches!(action.action.as_str(), "status" | "diagnose" | "reconcile") {
                continue;
            }
            assert!(
                action.command.contains(&options.identity.initial_run_id),
                "recovery command must address this invocation's run: {}",
                action.command
            );
            assert!(
                !action.command.contains(&stale_run_id),
                "recovery command must not address the prior session's run: {}",
                action.command
            );
        }
    });
}

/// #20241: a controller that fails while another live process still gates
/// the run reports the Cook in flight under that owner, not as a durable
/// failure. Nothing terminal is recorded or announced, so a waiting workflow
/// step keeps waiting. Once that owner is gone, the same failure is terminal.
#[test]
fn controller_failure_while_another_live_owner_gates_the_run_stays_in_flight() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-20241-live-owner";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        persist_initial_recipe(&options).expect("persist durable recipe");
        let run_id = options.identity.initial_run_id.clone();
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
            .expect("materialize this invocation's run");
        let lifecycle = test_lifecycle_store();
        agent_task_lifecycle::record_promotion_gate_start_in_store(
            &lifecycle,
            &run_id,
            "acceptance",
            agent_task_lifecycle::PromotionGatePosition::default(),
        )
        .expect("gate start");
        let mut gate_owner = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("start the continuation's gate owner");
        agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
            record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
                agent_task_lifecycle::RunOwnerRole::Promotion,
                gate_owner.id(),
                None,
            ));
        })
        .expect("another process owns the gates");
        let failure = || {
            durable_cook_error_report(
                &options,
                Error::internal_unexpected("controller lost its gate observation"),
            )
            .expect("controller failure converts into the Cook result contract")
        };

        let report = failure();
        assert_eq!(report.value.status, CookStatus::InFlight);
        assert!(!report.value.disposition.is_terminal());
        assert_eq!(report.exit_code, 0);
        let stop_reason = report.value.stop_reason.as_deref().unwrap_or_default();
        assert!(
            stop_reason.contains(&format!("owner pid {}", gate_owner.id())),
            "{stop_reason}"
        );
        let record = lifecycle.read_record(&run_id).expect("record");
        assert!(
            record.controller_failure().is_none(),
            "a live run carries no controller failure"
        );

        gate_owner.kill().expect("stop the gate owner");
        gate_owner.wait().expect("reap the gate owner");
        let report = failure();
        assert_eq!(report.value.status, CookStatus::DurableFailure);
        assert!(report.value.disposition.is_terminal());
        assert_eq!(report.exit_code, 1);
    });
}

/// #19411: a daemon kill interrupts the first execution step after the recipe
/// is durable but before the attempt materializes. The replay then fails to
/// materialize the lifecycle record. The Cook report must name the concrete
/// cause in `primary_failure` and `failure_context`, and the zero-execution
/// Cook must stay recoverable through `recover`, not "start a fresh Cook".
#[test]
fn replay_failing_before_materialization_surfaces_its_cause_and_stays_recoverable() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-19411-replay-before-materialization";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook_id}-attempt-1-run");
        // The killed first step persisted the recipe; no lifecycle record.
        persist_initial_recipe(&options).expect("persist durable recipe");
        let lifecycle = test_lifecycle_store();
        assert!(!lifecycle
            .record_exists(&options.identity.initial_run_id)
            .unwrap());

        // The replay's materialization fails with a concrete cause.
        let mut report = durable_cook_error_report(
            &options,
            Error::internal_io(
                "No space left on device (os error 28)",
                Some("write lifecycle record".to_string()),
            ),
        )
        .expect("materialization failure converts into the Cook result contract");
        // The driver re-projects the report from durable records afterwards;
        // the cause must survive that re-projection.
        let recipes = CookRecipeStore::for_lifecycle_store(&lifecycle);
        super::super::cook_promotion::bind_report_to_stores(
            &mut report.value,
            &recipes,
            &lifecycle,
            true,
        );

        assert_eq!(report.exit_code, 1);
        let primary = report
            .value
            .primary_failure
            .as_ref()
            .expect("materialization cause is the Cook's primary failure");
        assert_eq!(primary.phase, "controller");
        assert!(
            primary.stderr_excerpt.contains("No space left on device"),
            "{}",
            primary.stderr_excerpt
        );

        let context = report
            .value
            .failure_context
            .as_ref()
            .expect("durable failure context");
        assert_eq!(
            context.lifecycle_state,
            "recipe_persisted_without_lifecycle_record"
        );
        assert_eq!(context.phase, "controller");
        assert_ne!(
            context.reason_code, "recipe_persisted_without_lifecycle_record",
            "the reason names the materialization error, not the symptom"
        );
        let diagnostic = context.diagnostic.as_ref().expect("bounded cause");
        assert!(
            diagnostic.to_string().contains("No space left on device"),
            "{diagnostic}"
        );
        assert_eq!(context.provider_executions_consumed, 0);
        assert!(context.recovery_legal, "{context:#?}");
        assert_eq!(
            context.recovery_step,
            Some(crate::agent_task_service::CookRecoveryStep::Continue { rearm: false })
        );
        assert!(
            !context.recovery_reason.contains("Start a fresh Cook"),
            "{}",
            context.recovery_reason
        );
        let recover = context
            .legal_actions
            .iter()
            .find(|action| action.action == "resume")
            .expect("recover is legal for the zero-execution Cook");
        assert!(
            recover.command.contains("recover")
                && recover.command.contains(&options.identity.initial_run_id),
            "{}",
            recover.command
        );

        // `recover` plans the same step: continue the exact attempt, which
        // materializes it from the recipe.
        let plan = crate::agent_task_service::plan_cook_recovery(cook_id).expect("plan recovery");
        assert_eq!(plan.status, "recipe_only_recovery_required");
        assert_eq!(plan.run_id, options.identity.initial_run_id);
        assert_eq!(
            plan.step,
            crate::agent_task_service::CookRecoveryStep::Continue { rearm: false }
        );

        // The exact attempt materializes from the recipe alone.
        recover_recipe_attempt_with_stores(&recipes, &lifecycle, &options.identity.initial_run_id)
            .expect("re-materialize from recipe")
            .expect("attempt materialized");
        assert!(lifecycle
            .record_exists(&options.identity.initial_run_id)
            .unwrap());
    });
}

#[test]
fn exact_checkpoint_destination_mismatch_projects_a_replace_checkpoint_response() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-checkpoint-destination-mismatch";
        let options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(
            &options.identity.initial_plan,
            Some(&options.identity.initial_run_id),
        )
        .expect("persist lifecycle record");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            &options.identity.initial_run_id,
        )
        .expect("index Cook attempt");
        agent_task_lifecycle::record_pre_execution_failure(
            &options.identity.initial_run_id,
            &options.identity.initial_plan,
            "promotion",
            &Error::validation_invalid_argument(
                "promotion",
                "promotion resume target differs from the exact checkpointed applied candidate",
                None,
                None,
            )
            .with_retryable(true),
        )
        .expect("terminalize retryable checkpoint mismatch");
        let operation_key = format!("promote:{}", options.identity.initial_run_id);
        let agent_task_lifecycle::ClaimOutcome::Acquired(lease) =
            agent_task_lifecycle::claim_cook_operation_in_store(
                &test_lifecycle_store(),
                &options.identity.initial_run_id,
                &operation_key,
                std::time::Duration::from_secs(60),
            )
            .expect("claim promotion")
        else {
            panic!("the first promotion claim must be acquired");
        };
        lease.fail(serde_json::json!({
            "code": "ValidationInvalidArgument",
            "details": {
                "field": "promotion",
                "recovery": { "action": "replace_checkpoint" },
            },
            "deepest_cause": {
                "code": "validation.invalid_argument",
                "field": "promotion",
                "message": "promotion resume target differs from the exact checkpointed applied candidate",
            },
        }))
        .expect("persist exact checkpoint rejection");

        let context = ambient_cook_report(CookReportInput {
            cook_id: cook_id.to_string(),
            status: CookStatus::DurableFailure,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: None,
            exit_code: 1,
            invocation_latest_run_id: Some(&options.identity.initial_run_id),
        })
        .value
        .failure_context
        .expect("durable failure context");

        assert_eq!(context.phase, "promotion");
        assert!(context.legal_actions.iter().any(|action| {
            action.action == "retry"
                && action.command
                    == format!(
                        "homeboy agent-task recover {}",
                        options.identity.initial_run_id
                    )
        }));
        assert!(context
            .legal_actions
            .iter()
            .chain(&context.next_actions)
            .all(|action| action.action != "resume"));
    });
}

/// Candidate selection spans invocations, so a report
/// can name this invocation's `latest_run_id` while `selected_candidate` names a
/// prior attempt. `invocation_scoped` makes that difference legible instead of
/// leaving the orchestrator to guess.
#[test]
fn selected_candidate_provenance_flags_cross_invocation_selection() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("candidate artifacts");
        let cook_id = "cook-11114-selection-scope";
        let selected_run_id = "cook-11114-selection-scope-1";
        let latest_run_id = "cook-11114-selection-scope-2";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = latest_run_id.to_string();
        persist_initial_recipe(&options).expect("persist current invocation recipe");
        for (attempt, run_id) in [(1, selected_run_id), (2, latest_run_id)] {
            agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
                .expect("persist lifecycle record");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                attempt,
                run_id,
            )
            .expect("persist attempt index entry");
        }
        seed_substantive_candidate_aggregate(
            selected_run_id,
            &options.identity.initial_plan,
            &temp.path().join("selected.patch"),
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        let historical_recovery =
            agent_task_lifecycle::AgentTaskLabRuntimeRecovery::refresh_homeboy(
                "homeboy-lab",
                "homeboy 1.2.2+historical",
                "historical",
            );
        agent_task_lifecycle::rewrite_record_for_test(selected_run_id, |record| {
            record.runner_phase_for_test().pre_execution_failure = Some(serde_json::json!({
                "phase": "lab_staging_controller",
                "details": { "lab_handoff_runtime_recovery": historical_recovery },
            }));
        })
        .expect("persist historical recovery");
        let current_recovery = agent_task_lifecycle::AgentTaskLabRuntimeRecovery::refresh_homeboy(
            "homeboy-lab",
            "homeboy 1.2.3+current",
            "current",
        );
        agent_task_lifecycle::record_pre_execution_failure(
            latest_run_id,
            &options.identity.initial_plan,
            "lab_staging_controller",
            &{
                let mut error = Error::validation_invalid_argument(
                    "runner",
                    "current Lab runtime is stale",
                    None,
                    None,
                );
                error.details["lab_handoff_runtime_recovery"] =
                    serde_json::to_value(current_recovery).expect("current recovery serializes");
                error
            },
        )
        .expect("persist current admission failure");

        let cross_invocation = ambient_cook_report(CookReportInput {
            cook_id: cook_id.to_string(),
            status: CookStatus::PreExecutionFailure,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: None,
            exit_code: 1,
            invocation_latest_run_id: Some(latest_run_id),
        })
        .value
        .selected_candidate
        .expect("selected candidate provenance");
        assert_eq!(cross_invocation["run_id"], selected_run_id);
        assert_eq!(
            cross_invocation["invocation_scoped"],
            serde_json::json!(false),
            "a candidate selected from a prior attempt must be flagged as out of invocation scope"
        );
        let context = ambient_cook_report(CookReportInput {
            cook_id: cook_id.to_string(),
            status: CookStatus::PreExecutionFailure,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: None,
            exit_code: 1,
            invocation_latest_run_id: Some(latest_run_id),
        })
        .value
        .failure_context
        .expect("failure context");
        let runtime_actions: Vec<_> = context
            .legal_actions
            .iter()
            .filter(|action| action.action == "refresh_lab_runtime")
            .collect();
        assert_eq!(runtime_actions.len(), 1);
        assert_eq!(
            runtime_actions[0].command,
            "homeboy runner refresh-homeboy homeboy-lab --ref current"
        );
        assert!(context
            .next_actions
            .iter()
            .all(|action| action.action != "refresh_lab_runtime"));

        let in_invocation = ambient_cook_report(CookReportInput {
            cook_id: cook_id.to_string(),
            status: CookStatus::ReviewReady,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: None,
            exit_code: 0,
            invocation_latest_run_id: Some(selected_run_id),
        })
        .value
        .selected_candidate
        .expect("selected candidate provenance");
        assert_eq!(
            in_invocation["invocation_scoped"],
            serde_json::json!(true),
            "a candidate this invocation produced must be flagged as invocation scoped"
        );
    });
}

/// #15364: the dependency tool preflight is a no-op when there is nothing to
/// hydrate, so admission never regresses for repositories without lockfiles.
#[test]
fn dependency_tool_preflight_is_a_noop_without_dependencies() {
    homeboy_core::test_support::with_isolated_home(|_home| {
        let mut options = compile_options("dependency-tool-preflight");
        assert!(super::dependency_tool_preflight_error(&options)
            .expect("no workspace")
            .is_none());

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("README.md"), "no dependencies\n")
            .expect("plain file");
        options.workspace.source_worktree_path = Some(workspace.path().to_path_buf());
        assert!(super::dependency_tool_preflight_error(&options)
            .expect("plain workspace")
            .is_none());

        options.workspace.source_worktree_path = Some(workspace.path().join("missing"));
        assert!(super::dependency_tool_preflight_error(&options)
            .expect("absent workspace")
            .is_none());
    });
}

#[test]
fn lab_hydration_package_manager_does_not_probe_the_controller() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("homeboy.json"), r#"{"id":"fixture-deps","deps":{"provider":"pnpm","commands":{"install":{"argv":["pnpm","install"]}}}}"#).unwrap();
        std::fs::write(
            workspace.path().join("package.json"),
            r#"{"name":"fixture","packageManager":"pnpm@12.22.0"}"#,
        )
        .unwrap();
        let bin = tempfile::tempdir().unwrap();
        let marker = bin.path().join("probed");
        homeboy_test_support::write_executable(
            &bin.path().join("pnpm"),
            "#!/bin/sh\n: > \"${0%/*}/probed\"\necho 1.2.3\n",
            0o755,
        )
        .unwrap();
        let path = std::env::join_paths(std::iter::once(bin.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let _path = homeboy_core::test_support::EnvVarGuard::set("PATH", path);

        let mut options = compile_options("dependency-tool-placement");
        options.workspace.source_worktree_path = Some(workspace.path().to_path_buf());
        options.gates.gate_environment.lab_runner = Some("fixture-lab".into());
        assert!(super::dependency_tool_preflight_error(&options)
            .unwrap()
            .is_none());
        assert!(!marker.exists());

        options.gates.gate_environment.lab_runner = None;
        let error = super::dependency_tool_preflight_error(&options)
            .unwrap()
            .expect("local version mismatch");
        assert_eq!(error.code, homeboy_core::ErrorCode::DependencyStepFailed);
        assert!(error.message.contains("pnpm 1.2.3"), "{error}");
        assert!(marker.exists());
    });
}

/// Gate setup failures retry a bounded number of times; a candidate rejection
/// and a deterministic configuration failure (#16121: a Lab gate rejected in
/// preflight for a missing runner `secret_env` ref) cannot change between
/// attempts, so promotion is not retried.
#[test]
fn promotion_setup_retry_policy() {
    fn gate_setup_failure() -> Error {
        Error::dependency_step_failed(
            "promotion.gate_setup",
            "fixture",
            Some(1),
            Vec::new(),
            Vec::new(),
            None,
            None,
        )
    }
    fn configuration_failure() -> Error {
        let mut error = Error::dependency_step_failed(
            "promotion.gate_setup",
            "destination_gate_workspace".to_string(),
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some(serde_json::json!({
                "classification": "destination_gate_toolchain",
                "code": "validation.invalid_argument",
                "message": "Lab gate transport did not produce verified passing evidence: missing runner secret env ref for WP_CODEBOX_DB_HOST",
                "retry_action": "fix_configuration",
            })),
        );
        error.retryable = Some(false);
        error
    }
    fn candidate_rejection() -> Error {
        Error::validation_invalid_argument("patch", "candidate patch does not apply", None, None)
    }
    for (case, failure, recovers, expected_ok, expected_calls) in [
        (
            "transient setup",
            gate_setup_failure as fn() -> Error,
            true,
            true,
            2,
        ),
        (
            "exhausted setup",
            gate_setup_failure,
            false,
            false,
            1 + super::GATE_SETUP_PROMOTION_RETRIES,
        ),
        ("candidate rejection", candidate_rejection, false, false, 1),
        (
            "configuration failure",
            configuration_failure,
            false,
            false,
            1,
        ),
    ] {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let options = compile_options("promotion-setup-retry");
        let calls = std::cell::Cell::new(0);
        let mut effects = CookSideEffects::for_test(
            |_, _, run_id| {
                calls.set(calls.get() + 1);
                if calls.get() > 1 && recovers {
                    return Ok(promotion(run_id));
                }
                Err(failure())
            },
            |_, _, _, _| Ok(Value::Null),
        );
        let result = super::promote_with_gate_setup_retries(
            &mut effects,
            &store,
            &options,
            "retry-run",
            |_, _, _, _| {},
        );
        assert_eq!(result.is_ok(), expected_ok, "{case}: {result:?}");
        assert_eq!(calls.get(), expected_calls, "{case}");
        if case == "configuration failure" {
            assert_eq!(
                result.unwrap_err().details["cause"]["retry_action"],
                "fix_configuration"
            );
        }
    }
}

#[test]
fn deterministic_lab_dependency_failure_does_not_regate() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let options = compile_options("deterministic-lab-setup");
    let calls = std::cell::Cell::new(0);
    let mut effects = CookSideEffects::for_test(
        |_, _, run_id| {
            calls.set(calls.get() + 1);
            let mut report = promotion(run_id);
            report.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable);
            let gate = &mut report.deterministic_gates[0];
            gate.status = crate::agent_task_gate::AgentTaskGateStatus::Unavailable;
            gate.lab_receipt = Some(serde_json::json!({
                "error_code": "dependency_step_failed",
                "stage": "dependency_setup",
                "retryable": false,
            }));
            Ok(report)
        },
        |_, _, _, _| Ok(Value::Null),
    );
    let report = super::promote_with_gate_setup_retries(
        &mut effects,
        &store,
        &options,
        "deterministic-lab-setup-run",
        |_, _, _, _| panic!("deterministic install must not back off"),
    )
    .unwrap();
    assert_eq!(calls.get(), 1);
    assert!(report.status.gate_deferred());
}

/// A cancel that lands while a promotion's gates run ends the promotion: the
/// gate it stopped does not re-gate the cancelled mission. A regate started on
/// an already-cancelled mission still runs its declared re-gates.
#[test]
fn cancel_during_promotion_stops_regating_but_a_fenced_regate_retries() {
    fn unavailable(run_id: &str) -> AgentTaskPromotionReport {
        let mut report = promotion(run_id);
        report.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable);
        report.deterministic_gates[0].status =
            crate::agent_task_gate::AgentTaskGateStatus::Unavailable;
        report
    }
    for (case, fenced_before, expected_calls) in [
        ("cancel during gating", false, 1),
        (
            "regate of a cancelled mission",
            true,
            1 + super::GATE_UNAVAILABLE_REGATES,
        ),
    ] {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let options = compile_options("cancel-during-promotion");
        let cook_id = options.identity.cook_id.clone();
        agent_task_lifecycle::submit_plan_in_store(
            &store,
            &options.identity.initial_plan,
            Some("cancel-run"),
        )
        .unwrap();
        store
            .record_cook_attempt(&cook_id, 1, "cancel-run")
            .unwrap();
        let fence = |store: &AgentTaskLifecycleStore| {
            store
                .update_cook_index(&cook_id, |index| {
                    index.cancellation_fence = Some(serde_json::json!({"state": "cancelled"}));
                    true
                })
                .unwrap()
                .unwrap();
        };
        if fenced_before {
            fence(&store);
        }
        let calls = std::cell::Cell::new(0);
        let mut effects = CookSideEffects::for_test(
            |_, _, run_id| {
                calls.set(calls.get() + 1);
                fence(&store);
                Ok(unavailable(run_id))
            },
            |_, _, _, _| Ok(Value::Null),
        );
        let report = super::promote_with_gate_setup_retries(
            &mut effects,
            &store,
            &options,
            "cancel-run",
            |_, _, _, _| {},
        )
        .unwrap();
        assert!(report.status.gate_deferred(), "{case}");
        assert_eq!(calls.get(), expected_calls, "{case}");
    }
}

/// #19792: a wall-clock timeout on a contended host is infrastructure
/// contention, so its re-gate runs with a scaled budget instead of identical
/// conditions; the same timeout repeating on a quiet host under the same
/// budget stops re-gating with a diagnosis instead of looping.
#[test]
fn timed_out_gate_regate_changes_conditions_and_stops_on_identical_repeat() {
    fn timed_out(run_id: &str, contended: bool) -> AgentTaskPromotionReport {
        let mut report = promotion(run_id);
        report.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable);
        let gate = &mut report.deterministic_gates[0];
        gate.status = crate::agent_task_gate::AgentTaskGateStatus::Unavailable;
        gate.termination = crate::agent_task_gate::AgentTaskGateTermination::TimedOut;
        gate.environment.host_pressure_end = Some(serde_json::json!({
            "load": {"one": if contended { 40.0 } else { 0.5 }, "five": 1.0, "fifteen": 1.0},
            "cpus": 8,
        }));
        gate.failure_evidence = Some(crate::agent_task_gate::AgentTaskGateFailureEvidence {
            classification:
                crate::agent_task_gate::AgentTaskGateFailureClassification::ExecutionBudget,
            summary: "deterministic gate supervision: wall-clock limit exceeded".to_string(),
            command: "composer test".to_string(),
            exit_code: 124,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            failed_tests: Vec::new(),
            agent_feedback: "Inspect the gate runtime.".to_string(),
            diagnostics: Vec::new(),
        });
        report
    }
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut options = compile_options("timeout-regate");
    options.gates.gate_timeout_seconds = 1800;
    for (case, contended, budgets) in [
        // Contended: every re-gate doubles the budget.
        ("contended", true, vec![1800, 3600, 7200]),
        // Quiet host: one re-gate, then the identical repeat stops.
        ("identical repeat", false, vec![1800, 1800]),
    ] {
        let seen = std::cell::RefCell::new(Vec::new());
        let mut effects = CookSideEffects::for_test(
            |_, options, run_id| {
                seen.borrow_mut().push(options.gates.gate_timeout_seconds);
                Ok(timed_out(run_id, contended))
            },
            |_, _, _, _| Ok(Value::Null),
        );
        let causes = std::cell::RefCell::new(Vec::new());
        let report = super::promote_with_gate_setup_retries(
            &mut effects,
            &store,
            &options,
            "timeout-regate-run",
            |cause, _, _, _| causes.borrow_mut().push(cause.to_string()),
        )
        .unwrap();
        assert_eq!(*seen.borrow(), budgets, "{case}");
        let summary = &report.deterministic_gates[0]
            .failure_evidence
            .as_ref()
            .unwrap()
            .summary;
        if contended {
            assert!(
                causes.borrow()[0].contains("scaled from 1800s to 3600s"),
                "{:?}",
                causes.borrow()
            );
            assert!(!summary.contains("repeated identical timeout"), "{summary}");
        } else {
            assert!(
                summary.contains("repeated identical timeout")
                    && summary.contains("same 1800s wall-clock budget"),
                "{summary}"
            );
        }
    }
}

/// #15364: detached Lab dispatch returns before the runner daemon accepts the
/// handoff; the acceptance receipt is written minutes later by staging. The
/// controller waits for it instead of failing on the first read, and a
/// terminal attempt without a receipt stops the wait early.
#[test]
fn dispatch_acceptance_receipt_is_awaited_and_terminal_attempts_stop_the_wait() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let options = compile_options("receipt-wait");
        let run_id = "receipt-wait-retry";
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id)).unwrap();
        let operation_key = format!("dispatch:{run_id}");
        let intent = serde_json::json!({
            "schema": "homeboy/cook-dispatch-intent/v1",
            "run_id": run_id,
            "operation_key": operation_key,
        });
        agent_task_lifecycle::claim_operation_with_intent_in_store(
            &store,
            run_id,
            &operation_key,
            std::time::Duration::from_secs(60),
            &intent,
        )
        .unwrap();
        assert!(agent_task_lifecycle::dispatch_acceptance_receipt_in_store(
            &store,
            run_id,
            &operation_key
        )
        .unwrap()
        .is_none());

        let accept = std::thread::spawn({
            let run_id = run_id.to_string();
            move || {
                std::thread::sleep(std::time::Duration::from_millis(100));
                agent_task_lifecycle::record_detached_lab_run(
                    agent_task_lifecycle::DetachedLabRunRecord {
                        run_id: &run_id,
                        runner_id: "fixture-lab",
                        runner_job_id: "late-accepted-job",
                        remote_workspace: "/runner/workspace",
                        remote_command: &["homeboy".to_string()],
                    },
                )
                .unwrap();
            }
        });
        let receipt = super::await_dispatch_acceptance_receipt(
            &store,
            run_id,
            &operation_key,
            std::time::Duration::from_secs(30),
        )
        .unwrap()
        .expect("late receipt is observed");
        accept.join().unwrap();
        assert_eq!(receipt.receipt.runner_job_id, "late-accepted-job");

        // A terminal attempt with no receipt returns promptly.
        let rejected = "receipt-wait-rejected";
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(rejected)).unwrap();
        store
            .mutate_record(rejected, |record| {
                record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
                true
            })
            .unwrap();
        let started = std::time::Instant::now();
        assert!(super::await_dispatch_acceptance_receipt(
            &store,
            rejected,
            &format!("dispatch:{rejected}"),
            std::time::Duration::from_secs(30),
        )
        .unwrap()
        .is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    });
}

/// A Cook continuation that already holds a promoted candidate must not
/// fast-forward its destination to the original base pin: the candidate was
/// verified on the destination's recorded HEAD, and moving it made
/// finalization refuse "candidate changed after promotion". Without a tracked
/// candidate, the behind-destination path still reports the ancestry error for
/// non-native targets.
#[test]
fn tracked_candidate_destination_is_not_converged_to_a_newer_pinned_base() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let remote = tempfile::tempdir().expect("bare origin");
        let workspace = tempfile::tempdir().expect("workspace");
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(cwd).execute(
                &["-c", "user.email=t@example.com", "-c", "user.name=T"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .collect::<Vec<_>>(),
            );
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        git(workspace.path(), &["init", "-b", "main"]);
        git(
            workspace.path(),
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        std::fs::write(workspace.path().join("base.txt"), "base\n").unwrap();
        git(workspace.path(), &["add", "."]);
        git(workspace.path(), &["commit", "-q", "-m", "base"]);
        git(workspace.path(), &["push", "-q", "-u", "origin", "main"]);
        let promoted_head = git(workspace.path(), &["rev-parse", "HEAD"]);
        let destination = tempfile::tempdir().expect("destination");
        git(
            destination.path(),
            &["clone", "-q", remote.path().to_str().unwrap(), "."],
        );
        // The base moves on after the candidate was promoted.
        std::fs::write(workspace.path().join("newer.txt"), "newer\n").unwrap();
        git(workspace.path(), &["add", "."]);
        git(workspace.path(), &["commit", "-q", "-m", "newer base"]);
        git(workspace.path(), &["push", "-q"]);
        let pinned_base = git(workspace.path(), &["rev-parse", "HEAD"]);
        git(destination.path(), &["fetch", "-q", "origin"]);

        let mut options = compile_options("tracked-candidate-base");
        options.workspace.to_worktree = destination.path().display().to_string();
        options.workspace.task_base_sha = Some(pinned_base.clone());

        let tracked = super::preflight_cook_workspace_base_ancestry_with_provider(
            destination.path(),
            &options,
            false,
            true,
        )
        .expect("a tracked candidate's verified destination is accepted");
        assert!(tracked.is_none());
        assert_eq!(
            git(destination.path(), &["rev-parse", "HEAD"]),
            promoted_head,
            "the destination stays on the HEAD its candidate was verified on"
        );

        let untracked = super::preflight_cook_workspace_base_ancestry_with_provider(
            destination.path(),
            &options,
            false,
            false,
        );
        assert!(
            matches!(untracked, Ok(Some(_))),
            "an unregistered provider checkout uses a snapshot, never a managed reset"
        );
    });
}

/// A linked task worktree registered as the native destination `handle`,
/// owned by `owner_run_id`, with one committed tracked file.
fn prior_candidate_destination(
    home: &std::path::Path,
    handle: &str,
    owner_run_id: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let primary = tempfile::tempdir_in(home).expect("primary repository");
    let target = home.join("recook-destination");
    let git = |cwd: &std::path::Path, args: &[&str]| {
        let output = homeboy_test_support::git::GitFixture::new(cwd).execute(&args);
        assert!(output.status.success(), "git {:?} failed", args);
    };
    git(primary.path(), &["init", "--initial-branch=main"]);
    git(
        primary.path(),
        &["config", "user.email", "agent@example.test"],
    );
    git(primary.path(), &["config", "user.name", "Agent"]);
    std::fs::write(primary.path().join("tracked.txt"), "base\n").expect("write base");
    git(primary.path(), &["add", "tracked.txt"]);
    git(primary.path(), &["commit", "-m", "base"]);
    git(
        primary.path(),
        &[
            "worktree",
            "add",
            "-b",
            "fix/issue-15775",
            target.to_str().expect("target path"),
        ],
    );
    git(
        primary.path(),
        &[
            "remote",
            "add",
            "origin",
            primary.path().to_str().expect("UTF-8 primary path"),
        ],
    );
    homeboy_core::worktree::record_active_for_run_at_for_test(handle, &target, owner_run_id);
    let target = std::fs::canonicalize(&target).expect("canonical target");
    (primary, target)
}

/// Materialize a prior Cook attempt and terminalize it as `state`.
fn materialize_prior_cook_attempt(cook_id: &str, state: RunExecutionState) -> String {
    let prior = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    persist_initial_recipe(&prior).expect("persist prior Cook recipe");
    super::super::materialize_initial_cook_attempt(&prior).expect("materialize prior Cook");
    let run_id = prior.identity.initial_run_id.clone();
    AgentTaskLifecycleStore::from_environment()
        .expect("lifecycle store")
        .mutate_record(&run_id, |record| {
            record.set_state_for_test(state);
            true
        })
        .expect("terminalize prior Cook attempt");
    run_id
}

fn recook_options(cook_id: &str, handle: &str, target: &std::path::Path) -> CookRequest {
    let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    options.workspace.to_worktree = handle.to_string();
    options.workspace.source_worktree_path = Some(target.to_path_buf());
    options.identity.initial_plan.tasks[0].workspace.root = Some(target.display().to_string());
    options
}

fn leave_prior_candidate(target: &std::path::Path) {
    std::fs::write(target.join("tracked.txt"), "prior attempt edit\n").expect("edit tracked");
    std::fs::create_dir_all(target.join("tests")).expect("create untracked dir");
    std::fs::write(target.join("tests/runtime-smoke.php"), "<?php // prior\n")
        .expect("write untracked");
}

fn porcelain(target: &std::path::Path) -> String {
    let output = homeboy_test_support::git::GitFixture::new(target).execute(&[
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
    ]);
    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn recook_preservation_leaves_unattributed_dirt_for_existing_admission() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let handle = "fixture@fix-issue-15775-fixture";
        let lifecycle_store = AgentTaskLifecycleStore::from_environment().expect("lifecycle store");

        // Owner without a durable lifecycle record: dirt is not attributable.
        let (_primary, target) =
            prior_candidate_destination(home.path(), handle, "unknown-owner-run");
        leave_prior_candidate(&target);
        let dirty = porcelain(&target);
        let options = recook_options("cook-15775-unknown", handle, &target);
        assert_eq!(
            super::super::cook_prior_candidate::preserve_prior_attempt_candidate(
                &lifecycle_store,
                &options,
            )
            .expect("classify unknown owner"),
            None
        );
        assert_eq!(porcelain(&target), dirty);

        // A succeeded owner's leftovers are not a failed candidate.
        let succeeded =
            materialize_prior_cook_attempt("cook-15775-succeeded", RunExecutionState::Succeeded);
        homeboy_core::worktree::record_active_for_run_at_for_test(handle, &target, &succeeded);
        assert_eq!(
            super::super::cook_prior_candidate::preserve_prior_attempt_candidate(
                &lifecycle_store,
                &options,
            )
            .expect("classify succeeded owner"),
            None
        );

        // This Cook's own candidate stays with its continuation paths.
        let failed = materialize_prior_cook_attempt("cook-15775-own", RunExecutionState::Failed);
        homeboy_core::worktree::record_active_for_run_at_for_test(handle, &target, &failed);
        let mut own = recook_options("cook-15775-own", handle, &target);
        own.identity.initial_run_id = failed.clone();
        assert_eq!(
            super::super::cook_prior_candidate::preserve_prior_attempt_candidate(
                &lifecycle_store,
                &own,
            )
            .expect("classify own attempt"),
            None
        );

        // Explicit CWDs are caller-owned and never mutated.
        let mut explicit = recook_options("cook-15775-explicit", handle, &target);
        explicit.identity.initial_plan.tasks[0].metadata["worktree_provision"] =
            serde_json::json!({ "kind": "explicit_cwd" });
        assert_eq!(
            super::super::cook_prior_candidate::preserve_prior_attempt_candidate(
                &lifecycle_store,
                &explicit,
            )
            .expect("classify explicit CWD"),
            None
        );
        assert_eq!(porcelain(&target), dirty);
    });
}

/// An existing workspace's marker, not its old provisioner, names the live
/// owner. Admission and takeover must leave its marker and candidate untouched.
#[test]
fn a_destination_whose_cook_is_still_driving_supersedes_another_cook_before_dispatch() {
    use fs4::fs_std::FileExt;
    homeboy_core::test_support::with_isolated_home(|home| {
        let handle = "fixture@fix-issue-15884-fixture";
        let prior_cook = "cook-15884-driving";
        let lifecycle_store = AgentTaskLifecycleStore::from_environment().unwrap();
        crate::agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &lifecycle_store,
            prior_cook,
        )
        .unwrap();
        let prior_run = materialize_prior_cook_attempt(prior_cook, RunExecutionState::Running);
        // The registry provisioner is unrelated and terminal. Only the marker
        // identifies the live owner of this existing workspace (#18247).
        let provisioner =
            materialize_prior_cook_attempt("old-provisioner", RunExecutionState::Succeeded);
        let (_primary, target) = prior_candidate_destination(home.path(), handle, &provisioner);
        crate::agent_task_promotion::destination::record(&target, prior_cook).unwrap();
        let git_dir =
            homeboy_test_support::git::output(&target, &["rev-parse", "--absolute-git-dir"]);
        let marker = std::path::Path::new(&git_dir).join("homeboy-cook-owner.json");
        let marker_before = std::fs::read(&marker).unwrap();
        leave_prior_candidate(&target);
        let dirty = porcelain(&target);
        let mut options = recook_options("cook-15884-second", handle, &target);
        let dispatches = Arc::new(AtomicUsize::new(0));
        options.provider_transport.attempt_dispatcher =
            Some(Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: dispatches.clone(),
            }));
        options.workspace.to_worktree = target.display().to_string();
        options.identity.initial_plan.tasks[0].metadata["worktree_provision"] =
            serde_json::json!({"action": "existing", "kind": "explicit_cwd"});
        let lifecycle_store = AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
        lifecycle_store
            .mutate_record(prior_cook, |record| {
                record.set_state_for_test(RunExecutionState::Running);
                true
            })
            .unwrap();
        lifecycle_store
            .rewrite_record_for_test(&prior_run, |record| {
                record.set_runner_pid_for_test(std::process::id());
            })
            .unwrap();

        let lock_path = homeboy_core::paths::homeboy_data()
            .expect("data root")
            .join("agent-task-cooks")
            .join(prior_cook)
            .join("driver.lock");
        let driver = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("driver lock");
        assert!(driver.try_lock_exclusive().expect("hold driver lock"));

        let result = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("a live owner supersedes admission without provider work");
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.value.status.as_str(), "superseded_by_active_cook");
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);
        assert!(result.value.status.is_success_exit());
        assert!(result.value.disposition.is_terminal());
        assert!(result
            .value
            .stop_reason
            .as_deref()
            .unwrap()
            .contains(prior_cook));
        let record = lifecycle_store
            .read_record(&options.identity.initial_run_id)
            .unwrap();
        assert!(
            record.state().is_terminal(),
            "a superseded attempt must not stay queued: {:?}",
            record.state()
        );
        assert_eq!(
            record.active_cook_workspace_owner().unwrap().cook_id,
            prior_cook
        );
        assert_eq!(std::fs::read(&marker).unwrap(), marker_before);
        assert!(crate::agent_task_promotion::destination::check(
            &target,
            Some(&options.identity.cook_id)
        )
        .is_err());
        assert_eq!(std::fs::read(&marker).unwrap(), marker_before);
        assert_eq!(
            super::super::cook_prior_candidate::preserve_prior_attempt_candidate(
                &lifecycle_store,
                &options,
            )
            .expect("classify live owner"),
            None
        );
        assert_eq!(porcelain(&target), dirty);

        // A terminal run must never supersede a new Cook, even while its old
        // driver lock remains held. Use a clean checkout for the fresh Cook.
        for id in [prior_run.as_str(), prior_cook] {
            lifecycle_store
                .mutate_record(id, |record| {
                    record.set_state_for_test(RunExecutionState::Failed);
                    true
                })
                .unwrap();
        }
        let fresh = recook_options("cook-15884-fresh", handle, &target);
        let result = run_cook(CookContext::new(fresh, Arc::new(UnusedExecutor))).unwrap();
        assert_ne!(result.value.status.as_str(), "superseded_by_active_cook");
        drop(driver);
        homeboy_core::worktree::record_active_for_run_at_for_test(handle, &target, &prior_run);
        options.workspace.to_worktree = handle.to_string();
        options.identity.initial_plan.tasks[0].metadata["worktree_provision"] =
            serde_json::Value::Null;
        super::super::cook_prior_candidate::require_destination_free_of_live_cook(
            &lifecycle_store,
            &options,
        )
        .expect("a stopped owner Cook no longer holds the destination");
        assert!(
            super::super::cook_prior_candidate::preserve_prior_attempt_candidate(
                &lifecycle_store,
                &options,
            )
            .expect("preserve stopped owner's candidate")
            .is_some()
        );
        assert_eq!(porcelain(&target), "");
    });
}

#[test]
fn cook_takes_over_a_nonterminal_destination_after_driver_death() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let handle = "fixture@fix-issue-16323-fixture";
        let prior_cook = "cook-16323-dead";
        let prior_run = materialize_prior_cook_attempt(prior_cook, RunExecutionState::Running);
        let (_primary, target) = prior_candidate_destination(home.path(), handle, &prior_run);
        leave_prior_candidate(&target);
        let options = recook_options("cook-16323-takeover", handle, &target);
        let lifecycle_store = AgentTaskLifecycleStore::from_environment().unwrap();
        // A stale PID is diagnostic only: the unlocked OS lock is the proof.
        let lock_path = homeboy_core::paths::homeboy_data()
            .unwrap()
            .join("agent-task-cooks")
            .join(prior_cook)
            .join("driver.lock");
        std::fs::write(lock_path, "99999999").unwrap();
        super::super::cook_prior_candidate::require_destination_free_of_live_cook(
            &lifecycle_store,
            &options,
        )
        .unwrap();
        let evidence = super::super::cook_prior_candidate::preserve_prior_attempt_candidate(
            &lifecycle_store,
            &options,
        )
        .unwrap()
        .unwrap();
        assert_eq!(evidence.prior_run_id, prior_run);
        assert_eq!(porcelain(&target), "");
        assert!(evidence
            .recovery_command
            .contains("cherry-pick --no-commit"));
    });
}

#[test]
fn recook_preservation_is_a_noop_for_a_clean_prior_destination() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let handle = "fixture@fix-issue-15775-fixture";
        let prior_run =
            materialize_prior_cook_attempt("cook-15775-clean-prior", RunExecutionState::Failed);
        let (_primary, target) = prior_candidate_destination(home.path(), handle, &prior_run);
        let options = recook_options("cook-15775-clean", handle, &target);
        let lifecycle_store = AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
        assert_eq!(
            super::super::cook_prior_candidate::preserve_prior_attempt_candidate(
                &lifecycle_store,
                &options,
            )
            .expect("classify clean destination"),
            None
        );
        let refs = homeboy_test_support::git::output(
            &target,
            &["for-each-ref", "refs/homeboy/preserved-candidates"],
        );
        assert_eq!(refs, "");
    });
}

#[test]
fn run_cook_preserves_prior_failed_candidate_before_detached_dispatch() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let handle = "fixture@fix-issue-15775-fixture";
        let prior_run =
            materialize_prior_cook_attempt("cook-15775-spine-prior", RunExecutionState::Failed);
        let (_primary, target) = prior_candidate_destination(home.path(), handle, &prior_run);
        leave_prior_candidate(&target);
        let head_before = homeboy_test_support::git::output(&target, &["rev-parse", "HEAD"]);

        let dispatches = Arc::new(AtomicUsize::new(0));
        let mut options = batch_cook_options(
            "cook-15775-spine",
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: dispatches.clone(),
            }),
        );
        options.workspace.to_worktree = handle.to_string();
        options.workspace.source_worktree_path = Some(target.clone());
        options.identity.initial_plan.tasks[0].workspace.root = Some(target.display().to_string());
        let run_id = options.identity.initial_run_id.clone();

        let result = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)));
        assert_eq!(dispatches.load(Ordering::SeqCst), 1, "result: {result:?}");
        let prior = test_lifecycle_store()
            .read_record(&prior_run)
            .expect("prior record");
        let evidence = prior
            .cook_baseline()
            .and_then(|baseline| baseline.prior_attempt_candidate.as_ref())
            .expect("preservation evidence");
        assert_eq!(evidence.preserved_by_run_id, run_id);
        // The destination is clean at its unchanged base.
        assert_eq!(porcelain(&target), "");
        assert_eq!(
            homeboy_test_support::git::output(&target, &["rev-parse", "HEAD"]),
            head_before
        );
        assert_eq!(evidence.prior_run_id, prior_run);
        assert_eq!(evidence.prior_run_state, RunExecutionState::Failed);
        assert_eq!(evidence.changed_path_count, 2);
        assert_eq!(
            evidence.changed_paths,
            ["tracked.txt", "tests/runtime-smoke.php"]
        );

        // The candidate is reachable from a durable ref and contains both the
        // tracked edit and the untracked file.
        let reference = &evidence.reference;
        assert!(reference.starts_with(&format!("refs/homeboy/preserved-candidates/{prior_run}/")));
        assert_eq!(
            homeboy_test_support::git::output(&target, &["rev-parse", reference]),
            evidence.commit
        );
        assert_eq!(
            homeboy_test_support::git::output(
                &target,
                &["show", &format!("{reference}:tracked.txt")]
            ),
            "prior attempt edit"
        );
        assert_eq!(
            homeboy_test_support::git::output(
                &target,
                &["show", &format!("{reference}:tests/runtime-smoke.php")]
            ),
            "<?php // prior"
        );

        // The recorded recovery command restores the prior candidate.
        let recovery = &evidence.recovery_command;
        let restored = Command::new("sh")
            .args(["-c", recovery])
            .output()
            .expect("run recovery command");
        assert!(
            restored.status.success(),
            "{}",
            String::from_utf8_lossy(&restored.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(target.join("tracked.txt")).expect("restored tracked"),
            "prior attempt edit\n"
        );
        assert!(target.join("tests/runtime-smoke.php").is_file());
    });
}

fn commit_message_finalization_options(
    commit_message: &str,
) -> crate::agent_task_finalization::AgentTaskPrFinalizationOptions {
    finalization_options_for_task(commit_message, None, Vec::new(), None, None)
}

fn finalization_options_for_task(
    commit_message: &str,
    origin: Option<&str>,
    source_refs: Vec<String>,
    prompt: Option<&str>,
    task_body: Option<&str>,
) -> crate::agent_task_finalization::AgentTaskPrFinalizationOptions {
    let recipe_context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_context = homeboy_core::test_support::HermeticTestContext::new();
    let recipe_store = CookRecipeStore::new(recipe_context.path_roots());
    let lifecycle_store = AgentTaskLifecycleStore::new(lifecycle_context.path_roots());
    let cook_id = "commit-subject-cook";
    let run_id = "commit-subject-run";
    let target = tempfile::tempdir().expect("fixture target");
    let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    options.identity.initial_run_id = run_id.to_string();
    options.identity.initial_plan.tasks[0].executor.model =
        Some("commit-subject-model".to_string());
    // Prompt-only Cook: the title comes from the agent form.
    options.finalization.title.clear();
    options.finalization.commit_message = commit_message.to_string();
    options.workspace.source_refs = source_refs;
    let task = &mut options.identity.initial_plan.tasks[0];
    if let Some(prompt) = prompt {
        task.instructions = prompt.to_string();
    }
    if let Some(body) = task_body {
        crate::agent_task_prompt_template::merge_homeboy_facts(
            task,
            serde_json::json!({ "task_source": { "body": body } }),
        );
    }
    if let Some(origin) = origin {
        homeboy_test_support::git::output(target.path(), &["init", "-q"]);
        homeboy_test_support::git::output(target.path(), &["remote", "add", "origin", origin]);
        std::fs::write(
            target.path().join("homeboy.json"),
            serde_json::json!({"id": "homeboy", "remote_url": origin}).to_string(),
        )
        .unwrap();
    }
    recipe_store
        .persist_initial_recipe(&options)
        .expect("persist the recipe");
    lifecycle_store
        .submit_plan_with_runtime_admission(&options.identity.initial_plan, run_id, |_| {
            Ok(serde_json::json!({}))
        })
        .expect("seed the run record");
    lifecycle_store
        .record_cook_attempt(cook_id, 1, run_id)
        .expect("record the cook attempt");
    lifecycle_store
        .record_run_aggregate(
            run_id,
            &options.identity.initial_plan,
            &review_form_aggregate(&options.identity.initial_plan),
        )
        .expect("record the review-form aggregate");
    let promotion = promotion_with_existing_path(run_id, target.path());
    cook_finalization_options_with_stores(
        &recipe_store,
        &lifecycle_store,
        &options,
        run_id,
        &promotion,
        Vec::new(),
        None,
    )
    .expect("build finalization options")
}

#[test]
fn agent_task_review_dossier_keeps_explicit_closures_without_completion() {
    use crate::agent_task_review_dossier::{
        render_review_dossier_for_worktree, AgentTaskReviewRepro,
    };

    let issue = "https://github.com/Extra-Chill/homeboy/issues/7";
    for (prompt, task_body, expected) in [
        (
            Some("Implement the change.\n\nCloses #7"),
            None,
            "Closes #7",
        ),
        (None, Some("Cook-Closes: #7"), "Closes #7"),
        (
            Some("Resolves https://github.com/Extra-Chill/homeboy/issues/7."),
            None,
            "Closes #7",
        ),
        (Some(issue), None, "Refs #7"),
    ] {
        let mut options = finalization_options_for_task(
            "",
            Some("https://github.com/Extra-Chill/homeboy.git"),
            vec![issue.into()],
            prompt,
            task_body,
        );
        assert_eq!(
            options.review_dossier.repro,
            Some(AgentTaskReviewRepro::None)
        );
        // Without a completed form, only an explicit directive closes the issue.
        options.review_dossier.completion = None;
        assert!(crate::agent_task_finalization::settle_task_proof(
            &mut options.review_dossier
        ));
        let worktree = tempfile::tempdir().unwrap();
        std::fs::write(
            worktree.path().join("PULL_REQUEST_TEMPLATE.md"),
            "## Summary\n",
        )
        .unwrap();
        let body = render_review_dossier_for_worktree(
            &options.review_dossier,
            &options.review_profile,
            worktree.path(),
        );
        let issue_lines = body
            .lines()
            .filter(|line| line.ends_with(" #7"))
            .collect::<Vec<_>>();
        assert_eq!(issue_lines, [expected], "{body}");
    }
}

#[test]
fn agent_task_cook_closes_only_task_and_instructed_issues_not_issue_body_prose() {
    use crate::agent_task_review_dossier::AgentTaskReviewIssueRelationshipKind::Closes;

    let relationships = |prompt: Option<&str>, task_body: &str| {
        finalization_options_for_task(
            "",
            Some("https://github.com/Extra-Chill/homeboy.git"),
            vec!["https://github.com/Extra-Chill/homeboy/issues/5".into()],
            prompt,
            Some(task_body),
        )
        .review_dossier
        .source_relationships
        .into_iter()
        .map(|relationship| (relationship.kind, relationship.reference))
        .collect::<Vec<_>>()
    };

    // Prose in the task issue body describes history; it closes nothing.
    assert_eq!(
        relationships(None, "Evidence: PR #10 fixes #7."),
        [(Closes, "#5".to_string())]
    );
    // The requester's instructions still direct closure.
    assert_eq!(
        relationships(Some("Fixes #9"), "Evidence: PR #10 fixes #7."),
        [(Closes, "#9".to_string()), (Closes, "#5".to_string())]
    );
    // An umbrella issue lists what it closes on the explicit marker line.
    assert_eq!(
        relationships(None, "PR #10 fixes #7.\n\nCook-Closes: #8, #11"),
        [
            (Closes, "#8".to_string()),
            (Closes, "#11".to_string()),
            (Closes, "#5".to_string())
        ]
    );
}

/// The source issue of a partial delivery holds its remaining scope, so a
/// closing directive in the task no longer pins `Closes` for that issue.
#[test]
fn partial_delivery_unpins_the_closing_directive_of_its_source_issue_only() {
    let target = tempfile::tempdir().unwrap();
    homeboy_test_support::git::output(target.path(), &["init", "-q"]);
    homeboy_test_support::git::output(
        target.path(),
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    );
    let mut plan = batch_cook_options(
        "partial-closure",
        Arc::new(AcceptedDetachedAttemptDispatcher),
    )
    .identity
    .initial_plan;
    plan.tasks[0].instructions = "Closes #5 and fixes #7.".into();
    let source = "https://github.com/o/r/issues/5";
    let pinned = |partial_source| {
        crate::agent_task_service::cook_promotion::cook_task_issue_relationships(
            &[source.to_string()],
            &plan,
            target.path(),
            partial_source,
        )
        .into_iter()
        .map(|relationship| (relationship.reference, relationship.explicit_close))
        .collect::<Vec<_>>()
    };
    assert_eq!(pinned(None), [("#5".into(), true), ("#7".into(), true)]);
    assert_eq!(
        pinned(Some(source)),
        [("#5".into(), false), ("#7".into(), true)]
    );
}

#[test]
fn agent_task_cook_closing_directive_survives_quote_and_bracket_delimiters() {
    use crate::agent_task_review_dossier::AgentTaskReviewIssueRelationshipKind::Closes;

    let url = "https://github.com/Extra-Chill/homeboy/issues/7";
    for prompt in [
        format!("The PR body starts with \"Fixes {url}\" and ends with a note."),
        format!("Start with 'Closes {url}' unquoted."),
        format!("(Resolves {url})"),
        format!("[Fixes {url}]"),
        format!("Fixes `{url}`."),
        format!("Closes \"{url}\"."),
        format!("Closes ({url})."),
        format!("Closes [{url}]."),
        format!("Closes '{url}'."),
    ] {
        let relationships = finalization_options_for_task(
            "",
            Some("https://github.com/Extra-Chill/homeboy.git"),
            vec!["https://github.com/Extra-Chill/homeboy/issues/5".into()],
            Some(&prompt),
            None,
        )
        .review_dossier
        .source_relationships
        .into_iter()
        .map(|relationship| {
            (
                relationship.kind,
                relationship.reference,
                relationship.explicit_close,
            )
        })
        .collect::<Vec<_>>();
        assert!(
            relationships.contains(&(Closes, "#7".to_string(), true)),
            "{prompt}: {relationships:?}"
        );
    }
}

#[test]
fn cook_commit_subject_respects_explicit_message_or_form_title() {
    for (case, input, expected) in [
        ("form title", "", test_review_form().pr_title),
        (
            "explicit message",
            "chore: operator-chosen subject",
            "chore: operator-chosen subject".to_string(),
        ),
    ] {
        let options = commit_message_finalization_options(input);
        assert_eq!(options.commit_message, expected, "{case}");
        assert_eq!(options.title, test_review_form().pr_title, "{case}");
    }
}

#[test]
fn cook_preserves_harvest_failure_and_recovery_respects_the_attempt_budget() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-harvest-mode";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook_id}-attempt-1");
        options.retry_policy.max_attempts = 1;
        let run_id = options.identity.initial_run_id.clone();
        super::super::persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        let lifecycle = test_lifecycle_store();
        let mut aggregate = review_form_aggregate(&options.identity.initial_plan);
        let outcome = &mut aggregate.outcomes[0];
        outcome.status = crate::agent_task::AgentTaskOutcomeStatus::Failed;
        outcome.outputs = serde_json::Value::Null;
        outcome.metadata = serde_json::Value::Null;
        let command = "verify Lab snapshot harvest provenance";
        let stderr = "has untrusted workspace materialization mode `controller_bundle`";
        let message = format!("committed-change harvest failed while running {command}: {stderr}");
        outcome
            .diagnostics
            .push(crate::agent_task::AgentTaskDiagnostic {
                class: "agent_task.committed_harvest_git_failed".into(),
                message: message.clone(),
                data: serde_json::json!({"command": command, "stderr": stderr}),
            });
        outcome.summary = Some(message);
        aggregate.totals.succeeded = 0;
        aggregate.totals.failed = 1;
        lifecycle
            .record_run_aggregate(&run_id, &options.identity.initial_plan, &aggregate)
            .unwrap();

        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let result = CookService::run(
            options,
            CookRuntime::production(Arc::new(UnusedExecutor), &recipes, &lifecycle),
        )
        .unwrap();
        let reason = result.value.stop_reason.as_deref().unwrap();
        assert!(
            reason.contains("agent_task.committed_harvest_git_failed"),
            "{reason}"
        );
        assert!(!reason.contains("Promotion failed"), "{reason}");
        let (recovery, _) = crate::agent_task_service::recover_cook(
            cook_id,
            crate::agent_task_service::CookRecoveryRequest {
                preflight: true,
                ..Default::default()
            },
            &ReplacementOnlyRecoveryPerformer,
        )
        .unwrap();
        let crate::agent_task_service::CookRecoveryStep::None { reason } = recovery.step else {
            panic!(
                "an exhausted attempt budget has no retry: {:?}",
                recovery.step
            );
        };
        assert!(
            reason.contains("Retry admission refused this `pre_execution_failure` attempt")
                && reason.contains("exceed the durable Cook attempt budget"),
            "{reason}"
        );
    });
}

#[test]
fn recover_retries_a_runner_cancelled_cook_but_not_an_operator_cancelled_one() {
    for (cook_id, provenance, expected) in [
        (
            "cook-runner-cancelled",
            Some(serde_json::json!({
                "actor": "runner",
                "cause": "runner_job_cancelled",
                "reason": "runner job was cancelled",
            })),
            Some(crate::agent_task_service::CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            }),
        ),
        ("cook-operator-cancelled", None, None),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut options =
                batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
            options.identity.initial_run_id = format!("{cook_id}-attempt-1");
            options.retry_policy.max_attempts = 2;
            super::super::persist_initial_recipe(&options).expect("persist Cook recipe");
            super::super::materialize_initial_cook_attempt(&options)
                .expect("materialize first attempt");
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store");
            agent_task_lifecycle::cancel_exact_run_in_store(
                &store,
                &options.identity.initial_run_id,
                Some("cancelled"),
                provenance,
            )
            .expect("cancel first attempt");

            let (report, _) = crate::agent_task_service::recover_cook(
                cook_id,
                crate::agent_task_service::CookRecoveryRequest {
                    preflight: true,
                    ..Default::default()
                },
                &ReplacementOnlyRecoveryPerformer,
            )
            .expect("recover --preflight");
            assert_eq!(report.status, "cancelled", "{cook_id}");
            match expected {
                Some(step) => assert_eq!(report.step, step, "{cook_id}"),
                None => assert!(report.step.is_none(), "{cook_id}: {:?}", report.step),
            }
        });
    }
}

/// #16932: the `gate_environment_unavailable` stop reason names the typed cause of a Lab
/// gate that never executed and the concrete recover command.
#[test]
fn gate_environment_unavailable_stop_reason_names_the_non_execution_cause_and_next_step() {
    let mut deferred = promotion("run-lab-transport");
    deferred.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable);
    let mut error = homeboy_core::Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        "runner gate did not return terminal artifact evidence",
        serde_json::json!({"stage": "terminal_projection", "job_id": "job-3"}),
    );
    error.retryable = Some(true);
    deferred.deterministic_gates = vec![
        crate::agent_task_gate::placement::gate_non_execution_report(
            1,
            crate::agent_task_gate::legacy_gate_argv("npm test"),
            crate::agent_task_gate::AgentTaskGateVisibility::Private,
            crate::agent_task_gate::AgentTaskGateRevealPolicy::SummaryOnly,
            &error,
        ),
    ];

    let reason = super::gate_environment_unavailable_stop_reason(&deferred, "cook-16932");

    assert!(
        reason.starts_with(
            "gate `gate-1`: Lab gate did not execute: [runner.lab_transport_failure] stage terminal_projection, job job-3; retryable"
        ),
        "{reason}"
    );
    assert!(
        reason.contains("`homeboy agent-task recover cook-16932`"),
        "{reason}"
    );
    assert!(
        !reason.contains("npm test"),
        "private gate commands stay withheld"
    );
    assert!(!reason.contains("stayed red"));
}

/// #18554: a gate stopped by supervision even after its automatic re-gate is
/// an infrastructure timeout: the stop reason names the gate and the limit,
/// withholds the private command, and gives the re-gate step.
#[test]
fn gate_budget_exceeded_stop_reason_names_the_limit_and_the_regate_step() {
    let mut stopped = promotion("run-gate-budget");
    let mut gate = crate::agent_task_gate::AgentTaskGateReport::skipped(
        "gate-1".to_string(),
        crate::agent_task_gate::legacy_gate_argv("npm test"),
        crate::agent_task_gate::AgentTaskGateVisibility::Private,
        crate::agent_task_gate::AgentTaskGateRevealPolicy::SummaryOnly,
        "unused",
    );
    gate.status = crate::agent_task_gate::AgentTaskGateStatus::Unavailable;
    gate.termination = crate::agent_task_gate::AgentTaskGateTermination::NoProgress;
    gate.supervision_regate = Some(crate::agent_task_gate::AgentTaskGateFailureEvidence {
        classification: crate::agent_task_gate::AgentTaskGateFailureClassification::ExecutionBudget,
        summary: "no output for 1 s".to_string(),
        command: "npm test".to_string(),
        exit_code: 125,
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        failed_tests: Vec::new(),
        agent_feedback: String::new(),
        diagnostics: Vec::new(),
    });
    stopped.deterministic_gates = vec![gate];

    let reason = super::gate_budget_exceeded_stop_reason(&stopped, "cook-18554");

    assert!(reason.contains("gate infrastructure timeout"), "{reason}");
    assert!(
        reason.contains(
            "gate `gate-1` stopped at its no-progress limit, again after one automatic re-gate"
        ),
        "{reason}"
    );
    assert!(
        reason.contains("`homeboy agent-task recover cook-18554`"),
        "{reason}"
    );
    assert!(!reason.contains("npm test"), "{reason}");
    assert!(!reason.contains("gate_failed"), "{reason}");
}

#[test]
fn exhausted_gate_failure_publishes_incomplete_draft_but_still_fails() {
    for (timeout_after_failure, existing_pr) in [(false, false), (true, false), (false, true)] {
        homeboy_core::test_support::with_isolated_home(|home| {
            use homeboy_core::test_support::EnvVarGuard;
            let remote = tempfile::tempdir().unwrap();
            let repository = tempfile::tempdir().unwrap();
            let path = repository.path();
            let git = |cwd: &Path, args: &[&str]| {
                let output = homeboy_test_support::git::GitFixture::new(cwd).execute(&args);
                assert!(output.status.success(), "{output:?}");
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            };
            git(remote.path(), &["init", "--bare", "-b", "main"]);
            git(path, &["init", "-b", "candidate"]);
            git(path, &["config", "user.name", "Test"]);
            git(path, &["config", "user.email", "test@example.com"]);
            git(
                path,
                &["remote", "add", "origin", remote.path().to_str().unwrap()],
            );
            git(path, &["commit", "--allow-empty", "-m", "base"]);
            let base_sha = git(path, &["rev-parse", "HEAD"]);
            git(path, &["push", "origin", "HEAD:main"]);
            std::fs::write(path.join("candidate.txt"), "partial progress\n").unwrap();
            git(path, &["add", "."]);
            git(path, &["commit", "-m", "candidate"]);
            git(
                path,
                &[
                    "remote",
                    "set-url",
                    "--push",
                    "origin",
                    remote.path().to_str().unwrap(),
                ],
            );
            git(
                path,
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "https://github.com/example/fixture.git",
                ],
            );
            git(
                path,
                &[
                    "config",
                    &format!("url.{}.insteadOf", remote.path().display()),
                    "https://github.com/example/fixture.git",
                ],
            );
            std::fs::write(
                path.join("homeboy.json"),
                r#"{"id":"fixture","remote_url":"https://github.com/example/fixture.git"}"#,
            )
            .unwrap();
            // Publication advances only a clean destination, and the fake PR
            // reports the destination's HEAD as its head.
            std::fs::write(path.join(".git/info/exclude"), "homeboy.json\n").unwrap();
            let registrations = home.path().join(".config/homeboy/components");
            std::fs::create_dir_all(&registrations).unwrap();
            std::fs::write(
                registrations.join("fixture.json"),
                serde_json::json!({
                    "local_path": path, "remote_url": "https://github.com/example/fixture.git"
                })
                .to_string(),
            )
            .unwrap();
            let bin = home.path().join("fake-gh-bin");
            std::fs::create_dir_all(&bin).unwrap();
            let log = home.path().join("gh.log");
            homeboy_test_support::write_executable(
                &bin.join("gh"),
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOMEBOY_FAKE_GH_LOG"
if [ "$1 $2" = "repo view" ]; then
  echo '{"nameWithOwner":"example/fixture"}'; exit 0
fi
if [ "$1 $2" = "pr view" ]; then
  sha=$(git rev-parse HEAD)
  printf '{"baseRefName":"main","headRefName":"candidate","headRefOid":"%s","headRepository":{"name":"fixture"},"headRepositoryOwner":{"login":"example"}}\n' "$sha"
  exit 0
fi
if [ "$1 $2" = "pr list" ]; then
  if [ "$HOMEBOY_FAKE_EXISTING_PR" = "true" ]; then
    echo '[{"number":1,"title":"Existing draft","url":"https://github.com/example/fixture/pull/1","state":"OPEN","isDraft":true,"baseRefName":"main","headRefName":"candidate"}]'
  else
    echo '[]'
  fi
  exit 0
fi
while [ "$#" -gt 0 ]; do
  case "$1" in
    --body-file) shift; cat "$1" >> "$HOMEBOY_FAKE_GH_LOG" ;;
    body=@*) cat "${1#body=@}" >> "$HOMEBOY_FAKE_GH_LOG" ;;
  esac
  shift
done
echo https://github.com/example/fixture/pull/1
"#,
                0o755,
            )
            .unwrap();
            let _path = EnvVarGuard::set(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            );
            let _log = EnvVarGuard::set("HOMEBOY_FAKE_GH_LOG", &log);
            let _existing = EnvVarGuard::set("HOMEBOY_FAKE_EXISTING_PR", existing_pr.to_string());
            let cook_id = "incomplete-draft";
            let run_id = "incomplete-draft-attempt-1";
            let (mut options, mut failed) = seed_moving_base_attempt(cook_id, run_id);
            options.finalization.publish_incomplete_draft = true;
            options.gates.verify =
                vec!["echo 'last gate output: two cells failed'; exit 1".to_string()];
            options.gates.private_verify.clear();
            options.finalization.head = Some("candidate".to_string());
            options.workspace.to_worktree = path.display().to_string();
            options.workspace.source_worktree_path = Some(path.to_path_buf());
            options.workspace.source_refs =
                vec!["https://github.com/example/fixture/issues/42".to_string()];
            let recipes = super::super::cook_recipe::CookRecipeStore::from_environment().unwrap();
            let mut recipe = recipes.load_recipe(cook_id).unwrap();
            recipe.finalization["publish_incomplete_draft"] = serde_json::json!(true);
            recipe.finalization["head"] = serde_json::json!("candidate");
            recipe.source_refs = options.workspace.source_refs.clone();
            recipe.finalization["to_worktree"] = serde_json::json!(options.workspace.to_worktree);
            recipe.finalization["source_worktree_path"] = serde_json::json!(path);
            recipes.persist_recipe(&recipe).unwrap();
            let lifecycle = test_lifecycle_store();
            let mut aggregate = lifecycle.read_aggregate(run_id).unwrap();
            aggregate.outcomes[0].outputs["review_form"]["completion"] =
                serde_json::json!("incomplete");
            aggregate.outcomes[0].outputs["review_form"]["incomplete_reason"] =
                serde_json::json!("Two cells still need work");
            agent_task_lifecycle::record_run_aggregate(
                run_id,
                &options.identity.initial_plan,
                &aggregate,
            )
            .unwrap();
            failed.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
            failed.target.path = Some(path.display().to_string());
            failed.candidate = Some(crate::agent_task::AgentTaskCandidate {
                excluded_dependency_paths: 0,
                base_sha: base_sha.clone(),
                candidate_sha: git(path, &["rev-parse", "HEAD"]),
                tree_sha: git(path, &["rev-parse", "HEAD^{tree}"]),
            });
            failed.verified_base.as_mut().unwrap().sha = base_sha;
            failed.deterministic_gates[0].command = vec![
                "sh".into(),
                "-c".into(),
                "test ! -f candidate.txt || { echo 'last gate output: two cells failed'; exit 1; }"
                    .into(),
            ];
            failed.provenance["worktree_path"] = serde_json::json!(path);
            failed.deterministic_gates[0].status =
                crate::agent_task_gate::AgentTaskGateStatus::Failed;
            failed.deterministic_gates[0].exit_code = 1;
            failed.deterministic_gates[0].stdout = "last gate output: two cells failed".to_string();
            let gate_id = failed.deterministic_gates[0].id.clone();
            agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&failed).unwrap())
                .unwrap();
            let mut ready_options = options.clone();
            ready_options.finalization.publish_incomplete_draft = false;
            assert!(
                publish_cook_candidate(
                    run_id,
                    CookPublication::Automatic(&ready_options, &failed),
                    &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
                    CookStores {
                        recipe: &recipes,
                        lifecycle: &lifecycle
                    }
                )
                .is_err(),
                "gate-failed candidates must not publish without explicit opt-in"
            );
            if timeout_after_failure {
                let next_run = "incomplete-draft-attempt-2";
                let mut recipe = recipes.load_recipe(cook_id).unwrap();
                let mut next = recipe.attempts[0].clone();
                next.attempt = 2;
                next.run_id = next_run.to_string();
                recipe.attempts.push(next);
                recipes.persist_recipe(&recipe).unwrap();
                agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(next_run))
                    .unwrap();
                let mut timed_out = aggregate.clone();
                timed_out.outcomes[0].status = crate::agent_task::AgentTaskOutcomeStatus::Failed;
                timed_out.events[0].state = ControlPlaneState::TimedOut;
                agent_task_lifecycle::record_run_aggregate(
                    next_run,
                    &options.identity.initial_plan,
                    &timed_out,
                )
                .unwrap();
                agent_task_lifecycle::record_cook_attempt_in_store(
                    &lifecycle, cook_id, 2, next_run,
                )
                .unwrap();
                options.identity.initial_run_id = next_run.to_string();
                options.retry_policy.max_attempts = 2;
            }
            let report = CookService::run(
                options,
                CookRuntime::production(Arc::new(UnusedExecutor), &recipes, &lifecycle),
            )
            .unwrap();
            assert_ne!(report.exit_code, 0, "{report:#?}");
            if !timeout_after_failure {
                assert_eq!(
                    report.value.status.as_str(),
                    "retries_exhausted",
                    "{report:#?}"
                );
            }
            assert_eq!(
                git(remote.path(), &["rev-parse", "refs/heads/candidate"]),
                git(path, &["rev-parse", "HEAD"])
            );
            let requested = std::fs::read_to_string(log).unwrap();
            assert!(requested.contains("pr list"), "{requested}");
            assert!(requested.contains("--head candidate"), "{requested}");
            if existing_pr {
                assert!(!requested.contains("pr create"), "{requested}");
                assert!(
                    requested.contains("repos/example/fixture/pulls/1"),
                    "{requested}"
                );
            } else {
                assert!(requested.contains("pr create"), "{requested}");
                assert!(requested.contains("--draft"), "{requested}");
                assert!(
                    !requested.contains("issues/1/comments --method POST"),
                    "{requested}"
                );
            }
            for expected in [
                &gate_id,
                "last gate output: two cells failed",
                "Incomplete candidate; deterministic verification failed:",
                "Refs #42",
            ] {
                assert!(
                    requested.contains(expected),
                    "missing {expected}: {requested}"
                );
            }
            assert!(!requested.contains("Later attempts"), "{requested}");
            assert!(delivery_of(run_id).publication.is_some());
        });
    }
}

/// #21271: one persisted choice keeps gate output out of everything Homeboy
/// publishes, whichever gate printed it and whichever body renderer the
/// repository selects, while the agent's follow-up request keeps it.
#[test]
fn withheld_gate_output_reaches_the_agent_but_nothing_published() {
    use crate::agent_task_gate::{
        AgentTaskGateFailureClassification, AgentTaskGateFailureEvidence, AgentTaskGateStatus,
    };
    const MARKER: &str = "row-4711-of-the-customer-export";

    for (gate_name, repro, failed) in [
        ("check-rows", false, true),
        ("reproduce-rows", true, true),
        ("count-rows", false, false),
    ] {
        for withhold in [false, true] {
            for template in [false, true] {
                homeboy_core::test_support::with_isolated_home(|_| {
                    let case = format!("{gate_name} withhold={withhold} template={template}");
                    let cook_id = "withheld-output";
                    let run_id = "withheld-output-attempt-1";
                    let worktree = tempfile::tempdir().unwrap();
                    if template {
                        std::fs::create_dir_all(worktree.path().join(".github")).unwrap();
                        std::fs::write(
                            worktree.path().join(".github/PULL_REQUEST_TEMPLATE.md"),
                            "## Summary\n\n## Testing\n",
                        )
                        .unwrap();
                    }
                    let (options, _) = seed_moving_base_attempt_with(cook_id, run_id, |options| {
                        options.finalization.publish_incomplete_draft = true;
                        options.gates.private_verify.clear();
                        options.gates.verify = vec![format!("./{gate_name}")];
                        if repro {
                            options.gates.repro = std::mem::take(&mut options.gates.verify);
                        }
                        options.gates.withhold_gate_output = withhold;
                        options.workspace.to_worktree = worktree.path().display().to_string();
                    });
                    let mut promotion = promotion_with_existing_path(run_id, worktree.path());
                    promotion.to_worktree = worktree.path().display().to_string();
                    let gate = &mut promotion.deterministic_gates[0];
                    gate.command = vec!["sh".into(), "-c".into(), format!("./{gate_name}")];
                    gate.stdout = MARKER.to_string();
                    gate.verdict = Some(crate::agent_task_gate::verdict::GateVerdictEvidence {
                        key: "key".into(),
                        original_run: run_id.into(),
                        reused: false,
                        elapsed_ms: 42_000,
                        saved_ms: 0,
                    });
                    if failed {
                        promotion.status = AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
                        gate.status = AgentTaskGateStatus::Failed;
                        gate.exit_code = 1;
                        gate.failure_evidence = Some(AgentTaskGateFailureEvidence {
                            classification: AgentTaskGateFailureClassification::CandidateCode,
                            summary: format!("gate failed: {MARKER}"),
                            command: format!("./{gate_name}"),
                            exit_code: 1,
                            stdout_tail: MARKER.to_string(),
                            stderr_tail: String::new(),
                            failed_tests: Vec::new(),
                            agent_feedback: format!("Fix {MARKER}"),
                            diagnostics: Vec::new(),
                        });
                    } else {
                        gate.cook_test_delta =
                            Some(crate::agent_task_gate::test_delta::CookTestDelta {
                                pre_existing: vec![MARKER.to_string()],
                                flaky: vec![MARKER.to_string()],
                                base_sha: "base".into(),
                                runner_exit_code: 1,
                                base_no_tests_matched: false,
                            });
                    }
                    promotion.normalize_gate_outcome();
                    agent_task_lifecycle::record_promotion(
                        run_id,
                        serde_json::to_value(&promotion).unwrap(),
                    )
                    .unwrap();

                    let recipes = CookRecipeStore::from_current_data_root().unwrap();
                    let lifecycle = test_lifecycle_store();
                    let mut backend = CaptureBackend {
                        hydrate_run_id: Some(run_id.to_string()),
                        ..Default::default()
                    };
                    publish_cook_candidate(
                        run_id,
                        CookPublication::Automatic(&options, &promotion),
                        &mut backend,
                        CookStores {
                            recipe: &recipes,
                            lifecycle: &lifecycle,
                        },
                    )
                    .unwrap_or_else(|error| panic!("{case}: {error:?}"));
                    let published = format!(
                        "{}\n{}\n{}",
                        backend.title, backend.commit_message, backend.body
                    );
                    assert_eq!(published.contains(MARKER), !withhold, "{case}: {published}");
                    assert_eq!(
                        published.contains(&format!(
                            "Gate output is withheld from this pull request. Cook `{cook_id}` retains it."
                        )),
                        withhold,
                        "{case}: {published}"
                    );
                    let result = if failed { "failed" } else { "passed" };
                    for expected in [gate_name, result, "42000 ms", run_id] {
                        assert!(
                            published.contains(expected),
                            "{case}: missing {expected}: {published}"
                        );
                    }

                    if failed {
                        let request = crate::agent_task_cook_loop::evaluate_cook_loop(
                            crate::agent_task_cook_loop::AgentTaskCookLoopOptions {
                                source_request: options.identity.initial_plan.tasks[0].clone(),
                                promotion_report: promotion,
                                attempt: 1,
                                max_attempts: 3,
                                source_run_id: Some(run_id.to_string()),
                                current_diff: String::new(),
                                review_form: None,
                                metadata: Value::Null,
                                previous_failure_set: None,
                            },
                        )
                        .follow_up_request
                        .expect("follow-up request");
                        assert!(
                            format!("{}\n{}", request.instructions, request.inputs)
                                .contains(MARKER),
                            "{case}"
                        );
                    }
                });
            }
        }
    }
}

/// #21271, #21285: the recipe is the only place these choices are stored, so
/// replacing a Cook's gates, before or after its provider ran, drops neither.
#[test]
fn publication_choices_survive_the_recipe_and_replacement_gates() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let pr_checks = crate::agent_task_gate::MovedTargetPolicy::PrChecks;
        let cook_id = "withheld-recipe";
        let run_id = "withheld-recipe-attempt-1";
        let (mut options, promotion) = seed_moving_base_attempt_with(cook_id, run_id, |options| {
            options.gates.withhold_gate_output = true;
            options.gates.moved_target = pr_checks;
        });
        let recipes = CookRecipeStore::from_current_data_root().unwrap();
        let recorded = |cook_id: &str| -> VerifyGateOptions {
            serde_json::from_value(recipes.load_recipe(cook_id).unwrap().gate_policy).unwrap()
        };
        assert!(recorded(cook_id).withhold_gate_output);
        assert_eq!(recorded(cook_id).moved_target, pr_checks);

        let replacement = VerifyGateOptions {
            verify: vec!["./replacement".to_string()],
            ..Default::default()
        };
        let inputs = crate::agent_task_service::CookRegateInputs {
            gates: Some(replacement.clone()),
            ..Default::default()
        };
        let regated = inputs
            .recipe_gates(&recipes.load_recipe(cook_id).unwrap())
            .unwrap();
        assert_eq!(regated.verify, replacement.verify);
        assert!(regated.withhold_gate_output);
        assert_eq!(regated.moved_target, pr_checks);

        recipes
            .amend_gate_policy(cook_id, &inputs, "replace the gate")
            .unwrap();
        assert_eq!(recorded(cook_id).verify, replacement.verify);
        assert!(recorded(cook_id).withhold_gate_output);
        assert_eq!(recorded(cook_id).moved_target, pr_checks);

        // A recovered Cook publishes under the policy its recipe records.
        let recovered = super::super::cook_recipe::reconstruct_options_without_dispatcher(
            &recipes.load_recipe(cook_id).unwrap(),
        )
        .unwrap();
        let finalization =
            cook_finalization_options(&recovered, run_id, &promotion, Vec::new()).unwrap();
        assert!(matches!(
            finalization.reverification_skip,
            Some(crate::agent_task_finalization::PublicationReverificationSkip::CookPolicy)
        ));

        // This Cook has not reached its provider.
        let stopped = "withheld-pre-provider";
        options.identity.cook_id = stopped.to_string();
        options.identity.initial_run_id = format!("{stopped}-attempt-1");
        persist_initial_recipe(&options).unwrap();
        let corrected = VerifyGateOptions {
            verify: vec!["./corrected".to_string()],
            ..Default::default()
        };
        recipes
            .correct_pre_provider_gates(stopped, corrected.clone(), false)
            .unwrap();
        assert_eq!(recorded(stopped).verify, corrected.verify);
        assert!(recorded(stopped).withhold_gate_output);
        assert_eq!(recorded(stopped).moved_target, pr_checks);
    });
}

/// A linked worktree of a local repository whose `origin` is itself, so Cook
/// can pin its base.
fn repro_cook_fixture(
    cook_id: &str,
    repro: &str,
) -> (tempfile::TempDir, CookRequest, Arc<AtomicUsize>) {
    let repository = tempfile::tempdir().expect("repository");
    let path = repository.path();
    let git = |args: &[&str]| {
        let output = homeboy_test_support::git::GitFixture::new(path).execute(&args);
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    std::fs::write(path.join("tracked.txt"), "base\n").expect("write base");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);
    let origin = path.join(".git").display().to_string();
    git(&["remote", "add", "origin", &origin]);
    git(&["fetch", "-q", "origin"]);
    // Cook mutates only a dedicated linked worktree.
    let source = path.join("source");
    git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        source.to_str().expect("source"),
        "HEAD",
    ]);
    let path = source.as_path();

    let dispatches = Arc::new(AtomicUsize::new(0));
    let mut options = batch_cook_options(
        cook_id,
        Arc::new(RecordingDetachedAttemptDispatcher {
            dispatches: Arc::clone(&dispatches),
        }),
    );
    options.identity.initial_run_id = format!("{cook_id}-attempt-1");
    options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
    options.workspace.to_worktree = path.display().to_string();
    options.workspace.source_worktree_path = Some(path.to_path_buf());
    options.identity.initial_plan.tasks[0].workspace.root = Some(path.display().to_string());
    options.gates.repro = vec![repro.to_string()];
    (repository, options, dispatches)
}

/// #21207: an agent ends a task that needs no change from its review form.
/// Homeboy binds the declaration to the checkout it verifies, and an attempt
/// that starts from an earlier candidate cannot drop it. Which checkouts verify
/// is `review_form_no_change_is_bound_only_to_a_verified_unchanged_checkout`'s
/// table; these cases are the ways a Cook then ends.
#[cfg(unix)]
#[test]
fn review_form_no_change_ends_the_cook_only_for_a_verified_unchanged_checkout() {
    use crate::agent_task_provider::{test_pi::FakePi, ExtensionProviderAgentTaskExecutor};

    const SUMMARY: &str = "The base already guards the reload path.";
    for (case, edit, max_attempts, status, attempts, refused) in [
        ("unchanged", "", 2, "intentional_no_change", 1, false),
        (
            "dirty",
            "echo edited > tracked.txt",
            1,
            "retries_exhausted",
            1,
            true,
        ),
        (
            "moved",
            "git -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m moved",
            2,
            "durable_failure",
            1,
            true,
        ),
        (
            "earlier candidate",
            "[ \"$attempt\" != 1 ] || echo broken > tracked.txt",
            2,
            "retries_exhausted",
            2,
            false,
        ),
    ] {
        homeboy_core::test_support::with_isolated_home(|home| {
            let cook_id = "cook-21207";
            let (repository, mut options, _) =
                repro_cook_fixture(cook_id, "grep -q '^fixed$' tracked.txt");
            let base =
                homeboy_core::git::run_git(repository.path(), &["rev-parse", "HEAD"], "test base")
                    .unwrap();
            let base = base.trim();
            let run_id = options.identity.initial_run_id.clone();
            let mut form = serde_json::to_value(test_review_form()).unwrap();
            form["summary"] = SUMMARY.into();
            form["no_change"] = serde_json::json!({
                "verdict": "already_satisfied",
                "next_action": "Close the issue."
            });
            let mut first_form = form.clone();
            if case == "earlier candidate" {
                first_form.as_object_mut().unwrap().remove("no_change");
            }
            let answer = |form: &Value| {
                FakePi::answer(&serde_json::json!({"outputs": {"review_form": form}}).to_string())
            };
            let runs = home.path().join("runs");
            let fake = FakePi::new(&format!(
                "echo run >> '{}'\nattempt=$(wc -l < '{0}' | tr -d ' ')\n{edit}\nif [ \"$attempt\" = 1 ]; then\n{}\nelse\n{}\nfi",
                runs.display(),
                answer(&first_form),
                answer(&form),
            ));
            options.provider_transport.attempt_dispatcher = None;
            options.gates.hydrate_dependencies = false;
            options.retry_policy.max_attempts = max_attempts;
            let task = &mut options.identity.initial_plan.tasks[0];
            task.executor = fake.request("provider").executor;
            task.policy.write = "patch".to_string();
            task.expected_artifacts = vec!["patch".to_string()];
            task.output_declarations = vec![
                crate::agent_task_review_dossier::review_form_output_declaration(
                    crate::agent_task_review_dossier::PrTitlePolicy::ConventionalCommit,
                ),
            ];

            let result = run_cook(CookContext::new(
                options,
                Arc::new(ExtensionProviderAgentTaskExecutor::from_catalog(
                    crate::agent_task_provider::AgentTaskProviderCatalog {
                        providers: vec![fake.provider()],
                        version: None,
                    },
                )),
            ))
            .expect(case);

            let ran = std::fs::read_to_string(&runs).expect(case).lines().count();
            assert_eq!(
                (result.value.status.as_str(), ran),
                (status, attempts),
                "{case}: {:?}",
                result.value.stop_reason
            );
            let aggregate = agent_task_lifecycle::read_attempt_aggregate(&run_id).expect(case);
            let outcome = serde_json::to_string(&aggregate.outcomes[0]).unwrap();
            assert_eq!(
                outcome.contains("could not verify that the workspace checkout is clean"),
                refused,
                "{case}: {outcome}"
            );
            if status == "intentional_no_change" {
                assert_eq!(result.exit_code, 0, "{case}");
                let recorded = result.value.intentional_no_change.expect(case).declaration;
                assert_eq!(recorded.next_action, "Close the issue.", "{case}");
                assert_eq!(recorded.inspected_revision, base, "{case}");
                let review = crate::orchestration::review_from_current_environment(
                    &run_id,
                    &Default::default(),
                )
                .expect(case);
                let review = serde_json::to_value(review).unwrap();
                assert_eq!(review["evidence"]["review_form"]["summary"], SUMMARY);
            }
        });
    }
}

#[test]
fn cook_dispatches_provider_without_running_non_test_gates_on_base() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (_repository, mut options, dispatches) =
            repro_cook_fixture("cook-no-base-verification", "exit 1");
        options.gates.repro.clear();
        options.gates.verify = vec!["test -f FIXED".into()];

        let report = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("Cook admits a provider without executing the verification gate");

        assert_eq!(dispatches.load(Ordering::SeqCst), 1, "{report:#?}");
    });
}

struct TestDeltaCandidate(&'static str);

impl AgentTaskExecutorAdapter for TestDeltaCandidate {
    fn execute(
        &self,
        request: AgentTaskRequest,
        context: crate::agent_task_schedule::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        let root = std::path::Path::new(request.workspace.root.as_deref().unwrap());
        std::fs::write(root.join("tracked.txt"), self.0).unwrap();
        ImmediateSuccessExecutor.execute(request, context)
    }
}

#[test]
fn cook_test_delta_compares_a_mixed_base_and_only_blocks_new_failures() {
    for regression in [false, true] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (repository, mut options, _) = repro_cook_fixture("cook-test-delta", "exit 1");
            let base_runs = repository.path().join("base-runs");
            let candidate_runs = repository.path().join("candidate-runs");
            options.gates.repro.clear();
            options.provider_transport.attempt_dispatcher = None;
            options.gates.hydrate_dependencies = false;
            // Replay deterministic libtest output without downloading or building
            // a second Cargo workspace inside the fixture.
            options
                .gates
                .gate_environment
                .variables
                .insert("BASE_RUNS".into(), base_runs.display().to_string());
            options.gates.gate_environment.variables.insert(
                "CANDIDATE_RUNS".into(),
                candidate_runs.display().to_string(),
            );
            options.gates.verify = vec![r#"
cargo() {
    if grep -q '^base$' tracked.txt; then echo run >> "$BASE_RUNS"; else echo run >> "$CANDIDATE_RUNS"; fi
    echo 'test fixture::inherited ... FAILED'
    if grep -q '^regression$' tracked.txt; then
        echo 'test fixture::regression ... FAILED'
        echo 'test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s'
    else
        echo 'test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s'
    fi
    return 101
}
cargo test"#.into()];
            let report = run_cook(CookContext::new(
                options.clone(),
                Arc::new(TestDeltaCandidate(if regression {
                    "regression\n"
                } else {
                    "candidate\n"
                })),
            ))
            .unwrap();
            let promotion = report
                .value
                .attempts
                .last()
                .and_then(|a| a.promotion.as_ref())
                .expect("candidate was promoted");
            let gate = &promotion.deterministic_gates[0];
            assert_eq!(
                gate.cook_test_delta.as_ref().unwrap().pre_existing,
                ["fixture::inherited"]
            );
            assert_eq!(
                std::fs::read_to_string(base_runs).unwrap().lines().count(),
                1
            );
            assert_eq!(
                std::fs::read_to_string(candidate_runs)
                    .unwrap()
                    .lines()
                    .count(),
                if regression { 2 } else { 1 }
            );
            if regression {
                assert_ne!(report.exit_code, 0);
                let failure = gate.failure_evidence.as_ref().unwrap();
                assert_eq!(
                    failure
                        .failed_tests
                        .iter()
                        .map(|test| test.id.as_str())
                        .collect::<Vec<_>>(),
                    ["fixture::regression"]
                );
                assert!(!failure.summary.contains("inherited"));
            } else {
                assert_eq!(report.exit_code, 0, "{report:#?}");
                seed_review_form_aggregate(
                    &options.identity.initial_run_id,
                    &options.identity.initial_plan,
                );
                let body = repro_pr_body(&options, promotion);
                assert!(
                    body.contains("`pre_existing`: fixture::inherited"),
                    "{body}"
                );
            }
        });
    }
}

#[test]
fn base_check_is_red_only_when_the_base_is_shown_broken() {
    for (output, reason, evidence, status, retryable) in [
        (
            "echo 'error: could not compile fixture' >&2",
            "the test suite did not build or set up",
            "output tail:\nerror: could not compile fixture",
            CookStatus::BaselineRed,
            false,
        ),
        (
            "echo 'test fixture::only_test ... FAILED'; echo 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s'",
            "whole test suite is red",
            "failing tests: fixture::only_test",
            CookStatus::BaselineRed,
            false,
        ),
        (
            "echo 'test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s'",
            "counted 2 failures but named 0",
            "output tail:",
            CookStatus::BaselineRed,
            false,
        ),
        (
            "echo 'error: unexpected fixture diagnostic' >&2",
            "the test output did not establish a comparable result",
            "output tail:\nerror: unexpected fixture diagnostic",
            CookStatus::BlockedEnvironment,
            true,
        ),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (_repo, mut options, _) = repro_cook_fixture("cook-test-delta-red", "exit 1");
            options.gates.repro.clear();
            options.provider_transport.attempt_dispatcher = None;
            options.gates.hydrate_dependencies = false;
            options.gates.verify = vec![format!("cargo() {{ {output}; return 101; }}\ncargo test")];
            let run_id = options.identity.initial_run_id.clone();
            let report = run_cook(CookContext::new(options, Arc::new(TestDeltaCandidate("candidate\n")))).unwrap();
            assert_eq!(report.value.status, status, "{report:#?}");
            let stop = report.value.stop_reason.unwrap();
            let record = test_lifecycle_store().read_record(&run_id).unwrap();
            let failure = &record.controller_failure().unwrap().diagnostic;
            let diagnostic = failure["message"].as_str().unwrap();
            for text in [reason, evidence, "exit code: 101", "gate output: /"] {
                assert!(stop.contains(text), "missing {text:?}: {stop}");
                assert!(diagnostic.contains(text), "missing {text:?}: {diagnostic}");
            }
            assert_eq!(failure["retryable"] == true, retryable, "{failure}");
            assert_eq!(failure["details"]["classification"], if retryable { "environment" } else { "baseline_red" });
        });
    }
}

/// An unmeasured base stops promotion and leaves no verdict to reuse.
#[test]
fn base_check_that_could_not_be_measured_is_not_red() {
    use serde_json::json;
    const RESOLVER_ERROR: &str =
        "Error: Could not resolve WordPress validation dependency 'data-machine'";
    for (case, cause) in [
        ("dependency", "fixture dependency setup refused"),
        ("structured", RESOLVER_ERROR),
        ("storage", "ran out of storage"),
    ] {
        homeboy_core::test_support::with_isolated_home(|home| {
            let (repo, mut options, _) =
                repro_cook_fixture("cook-test-baseline-unmeasured", "exit 1");
            options.gates.repro.clear();
            options.provider_transport.attempt_dispatcher = None;
            options.gates.hydrate_dependencies = case == "dependency";
            if case == "dependency" {
                let manifest = json!({"id":"fixture-deps", "deps":{"provider":"fixture", "commands":{"install":{"argv":["sh", "-c", "! grep -q '^base$' tracked.txt || { echo 'fixture dependency setup refused' >&2; exit 1; }"]}}}});
                let root = repo.path();
                std::fs::write(root.join("homeboy.json"), manifest.to_string()).unwrap();
                homeboy_test_support::git::run(root, &["add", "homeboy.json"]);
                homeboy_test_support::git::run(root, &["commit", "-qm", "fixture dependencies"]);
                homeboy_test_support::git::run(
                    &root.join("source"),
                    &["checkout", "--detach", "main"],
                );
            }
            let runs = home.path().join("gate-runs");
            options
                .gates
                .gate_environment
                .variables
                .insert("GATE_RUNS".into(), runs.display().to_string());
            let failure = match case {
                "structured" => {
                    let output = json!({"data": {
                        "failure": {"category": "infrastructure", "summary": "test harness infrastructure failure (exit 2)"},
                        "raw_output": {"stderr_tail": format!("{RESOLVER_ERROR}\nError: Refusing to continue with a partial dependency graph")},
                        "test_counts": {"total": 613, "passed": 613, "failed": 0}
                    }});
                    format!("printf '%s\\n' '{}' ; return 2", output.to_string().replace('\'', "'\\''"))
                }
                "storage" => "echo 'test fixture::writes ... FAILED'; echo 'test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'; echo 'write failed: No space left on device (os error 28)' >&2; return 101".into(),
                _ => "return 99".into(),
            };
            options.gates.verify = vec![format!("cargo() {{ tr -d '\\n' < tracked.txt >> \"$GATE_RUNS\"; echo >> \"$GATE_RUNS\"; if grep -q '^base$' tracked.txt; then {failure}; fi; echo 'test candidate ... FAILED'; echo 'test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'; return 101; }}\ncargo test")];
            let run_id = options.identity.initial_run_id.clone();
            let report = run_cook(CookContext::new(
                options,
                Arc::new(TestDeltaCandidate("candidate\n")),
            ))
            .unwrap();
            assert_eq!(
                report.value.status,
                CookStatus::BlockedEnvironment,
                "{case}: {report:#?}"
            );
            assert_eq!(
                report.value.terminal_failure_classification.as_deref(),
                Some("environment")
            );
            let reason = report.value.stop_reason.unwrap();
            assert!(reason.contains(cause), "{case}: {reason}");
            if case == "storage" {
                assert!(reason.contains("homeboy cleanup --apply"), "{reason}");
            }
            let store = test_lifecycle_store();
            let record = store.read_record(&run_id).unwrap();
            let failure = &record.controller_failure().unwrap().diagnostic;
            assert_eq!(failure["retryable"], true, "{case}: {failure}");
            assert_eq!(failure["details"]["classification"], "environment");
            let projected = crate::orchestration::run_from_current_environment(&run_id).unwrap();
            assert!(
                serde_json::to_string(&projected.blocker)
                    .unwrap()
                    .contains(cause),
                "{case}: {projected:#?}"
            );
            assert!(store
                .open_observation_initialized()
                .unwrap()
                .coordination_records("cook-test-base-v1")
                .unwrap()
                .is_empty());
            assert_eq!(
                std::fs::read_to_string(runs).unwrap(),
                if case == "dependency" {
                    "candidate\n"
                } else {
                    "candidate\nbase\n"
                },
                "{case}"
            );
        });
    }
}

#[path = "cook_tests/cook_test_delta_new_tests.rs"]
mod cook_test_delta_new_tests;

/// #17653: a repro that already passes on the base does not reproduce the
/// issue, so Cook stops before dispatch with `repro_passes_on_base`.
#[test]
fn cook_repro_that_passes_on_base_stops_before_dispatch() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (_repository, options, dispatches) =
            repro_cook_fixture("cook-repro-passes-on-base", "test -f tracked.txt");

        let report = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("a passing repro is a typed Cook outcome");

        assert_eq!(
            report.value.status.as_str(),
            "repro_passes_on_base",
            "{report:#?}"
        );
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);
        let record = agent_task_lifecycle::reconcile_status(&options.identity.initial_run_id)
            .expect("the stopped Cook has a durable run");
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(record.provider_executions_consumed(), 0);
    });
}

fn repro_candidate_promotion(
    run_id: &str,
    path: &std::path::Path,
    command: &str,
) -> AgentTaskPromotionReport {
    let mut promotion = promotion_with_existing_path(run_id, path);
    promotion.deterministic_gates[0].command =
        vec!["sh".to_string(), "-c".to_string(), command.to_string()];
    promotion.gate_results[0].name = command.to_string();
    promotion
}

fn repro_pr_body(options: &CookRequest, promotion: &AgentTaskPromotionReport) -> String {
    let run_id = options.identity.initial_run_id.as_str();
    let mut finalization = cook_finalization_options(options, run_id, promotion, Vec::new())
        .expect("Cook finalization options");
    crate::agent_task_review_dossier::enrich_dossier(
        &mut finalization.review_dossier,
        &finalization.evidence.artifact_refs,
        &[],
    );
    crate::agent_task_review_dossier::render_review_dossier(
        &finalization.review_dossier,
        &finalization.review_profile,
    )
}

/// #17653: a repro that fails on base runs before dispatch, the Cook
/// proceeds, and a candidate that passes it is recorded as `repro: verified`.
#[test]
fn cook_repro_that_fails_on_base_and_passes_on_candidate_is_verified() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (repository, options, dispatches) =
            repro_cook_fixture("cook-repro-verified", "test -f FIXED");

        let report = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("a reproducing repro admits the Cook");

        assert_ne!(
            report.value.status.as_str(),
            "repro_passes_on_base",
            "{report:#?}"
        );
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
        let record = agent_task_lifecycle::reconcile_status(&options.identity.initial_run_id)
            .expect("the dispatched Cook has a durable run");
        assert_ne!(record.state(), RunExecutionState::Failed);
        assert!(record
            .cook_baseline()
            .and_then(|baseline| baseline.repro_base.as_ref())
            .is_some_and(|evidence| evidence.reproduces()));
        let evidence = super::super::cook_repro::recorded_repro_base_evidence(
            &test_lifecycle_store(),
            &options.identity.cook_id,
        )
        .expect("the base repro result is recorded on the Cook");
        assert_eq!(evidence.results[0].command, "test -f FIXED");
        assert!(evidence.results[0].failed_on_base);
        let recipe = load_recipe(&options.identity.cook_id).expect("Cook recipe");
        assert!(
            recipe.gate_policy["verify"]
                .as_array()
                .is_some_and(|verify| verify.iter().any(|gate| gate == "test -f FIXED")),
            "the repro also gates the candidate: {}",
            recipe.gate_policy
        );

        seed_review_form_aggregate(
            &options.identity.initial_run_id,
            &options.identity.initial_plan,
        );
        let promotion = repro_candidate_promotion(
            &options.identity.initial_run_id,
            repository.path(),
            "test -f FIXED",
        );
        let body = repro_pr_body(&options, &promotion);
        assert!(body.contains("- repro: verified"), "{body}");
        let finalization = cook_finalization_options(
            &options,
            &options.identity.initial_run_id,
            &promotion,
            Vec::new(),
        )
        .expect("verified finalization");
        assert!(!finalization.draft_pr, "verified repro permits a ready PR");

        let mut forced_draft = options.clone();
        forced_draft.finalization.draft_pr = true;
        assert!(
            cook_finalization_options(
                &forced_draft,
                &options.identity.initial_run_id,
                &promotion,
                Vec::new(),
            )
            .expect("forced draft finalization")
            .draft_pr
        );
    });
}

#[test]
fn cook_without_repro_records_repro_none_in_review_evidence() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let target = tempfile::tempdir().expect("target");
        let cook_id = "cook-repro-none";
        let run_id = "cook-repro-none-run";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit Cook attempt");
        seed_review_form_aggregate(run_id, &options.identity.initial_plan);
        let promotion = promotion_with_existing_path(run_id, target.path());

        let body = repro_pr_body(&options, &promotion);

        assert!(body.contains("- repro: none"), "{body}");
        assert!(body.contains("do not prove the issue"), "{body}");
        assert!(
            cook_finalization_options(&options, run_id, &promotion, Vec::new())
                .expect("unproven finalization")
                .draft_pr
        );
    });
}

#[test]
fn materialized_cook_queues_same_attempt_then_dispatches_once_after_upgrade_release() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "materialized-runtime-admission-resume";
        let dispatcher_calls = Arc::new(AtomicUsize::new(0));
        let preparations = Arc::new(AtomicUsize::new(0));
        #[derive(Debug)]
        struct Dispatcher {
            inner: RecordingDetachedAttemptDispatcher,
            preparations: Arc<AtomicUsize>,
        }
        impl AgentTaskCookAttemptDispatcher for Dispatcher {
            fn durable_recipe(&self) -> Result<Value> {
                self.inner.durable_recipe()
            }
            fn prepare_for_cook(&self) -> Result<()> {
                self.preparations.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn dispatch_attempt(
                &self,
                plan: AgentTaskPlan,
                run_id: &str,
                baseline: Option<&DerivedCookBaselineCapability>,
            ) -> Result<()> {
                self.inner.dispatch_attempt(plan, run_id, baseline)
            }
        }
        let options = batch_cook_options(
            cook_id,
            Arc::new(Dispatcher {
                inner: RecordingDetachedAttemptDispatcher {
                    dispatches: Arc::clone(&dispatcher_calls),
                },
                preparations: preparations.clone(),
            }),
        );
        let run_id = options.identity.initial_run_id.clone();
        let mut promotion = runtime_admission_owner_process();

        let deferred = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("Cook defers without spending its provider attempt");
        assert_eq!(
            deferred.value.status.as_str(),
            "queued",
            "deferred Cook result: {deferred:?}"
        );
        assert_eq!(deferred.value.disposition, CookDisposition::InFlight);
        assert_eq!(dispatcher_calls.load(Ordering::SeqCst), 0);
        assert_eq!(preparations.load(Ordering::SeqCst), 0);
        let record = agent_task_lifecycle::exact_record(&run_id).expect("durable queued attempt");
        assert_eq!(record.state(), RunExecutionState::Queued);
        assert_eq!(
            serde_json::to_value(record.execution_scheduling()).unwrap()["runtime_deferred"],
            true
        );
        assert_eq!(
            serde_json::to_value(record.execution_scheduling()).unwrap()["epoch"],
            1
        );
        assert_eq!(record.provider_executions_consumed(), 0);

        assert_eq!(deferred.exit_code, 75);
        let lifecycle = test_lifecycle_store();
        for _ in 0..3 {
            let intent = current_intent(&lifecycle, &run_id);
            let id = intent.intent_id.as_str();
            assert_eq!(
                crate::agent_task_service::execute_execution_step_reported(
                    id,
                    Arc::new(UnusedExecutor),
                    |_| panic!("no transport construction under promotion contention"),
                    &QueuedRunTransport
                )
                .unwrap()
                .1,
                75
            );
            let queued = lifecycle.read_record(&run_id).unwrap();
            assert_eq!(queued.state(), RunExecutionState::Queued);
            assert_eq!(queued.provider_executions_consumed(), 0);
            assert_eq!(
                serde_json::to_value(queued.execution_scheduling()).unwrap()["recovery_failures"],
                0
            );
            let next = current_intent(&lifecycle, &run_id);
            assert_ne!(next.intent_id, id);
            let remaining = chrono::DateTime::parse_from_rfc3339(next.not_before.as_ref().unwrap())
                .unwrap()
                .signed_duration_since(chrono::Utc::now())
                .num_milliseconds();
            assert!((0..=2000).contains(&remaining));
            let mut delivery = terminal_delivery(&intent);
            delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Exited;
            delivery.error = None;
            delivery.exit_code = Some(75);
            super::super::execution_step::consume_execution_terminal_in_store(
                &lifecycle, &delivery,
            )
            .unwrap();
            assert_eq!(
                lifecycle.read_record(&run_id).unwrap().revision,
                queued.revision
            );
        }

        let release = homeboy_core::paths::runtime_promotion_dir()
            .expect("runtime promotion directory")
            .join("runtime-admission-test-release");
        std::fs::write(release, b"release").expect("release short simulated upgrade");
        promotion.wait().expect("upgrade owner exits");
        let ready_id = current_intent(&lifecycle, &run_id).intent_id;
        crate::agent_task_service::execute_execution_step_reported(
            &ready_id,
            Arc::new(ImmediateSuccessExecutor),
            |_| {
                Ok(Some(Arc::new(Dispatcher {
                    inner: RecordingDetachedAttemptDispatcher {
                        dispatches: Arc::clone(&dispatcher_calls),
                    },
                    preparations: preparations.clone(),
                })))
            },
            &QueuedRunTransport,
        )
        .expect("daemon resumes exact materialized attempt after lock release");
        assert_eq!(dispatcher_calls.load(Ordering::SeqCst), 1);
        assert_eq!(preparations.load(Ordering::SeqCst), 1);
        let resumed = agent_task_lifecycle::exact_record(&run_id).expect("resumed attempt");
        assert_eq!(resumed.run_id, run_id);
        assert_eq!(resumed.provider_executions_consumed(), 0);
        assert_eq!(resumed.state(), RunExecutionState::Running);
        let recipe = load_recipe(cook_id).expect("reconstructed durable Cook recipe");
        assert_eq!(recipe.attempts.len(), 1);
        assert_eq!(recipe.attempts[0].run_id, run_id);
        assert_eq!(recipe.attempts[0].plan.plan_id, cook_id);

        // The queue claim is fenced by the normal queued-to-running lifecycle
        // transition, so another controller tick cannot dispatch it again.
        crate::agent_task_service::execute_execution_step_reported(
            &ready_id,
            Arc::new(UnusedExecutor),
            |_| panic!("claimed same attempt cannot dispatch twice"),
            &QueuedRunTransport,
        )
        .expect("second delivery is inert");
        assert_eq!(dispatcher_calls.load(Ordering::SeqCst), 1);
    });
}

/// The launcher of a Cook deferred behind a runtime promotion exits 75 once
/// the deferral is durable. Its step terminal must leave the queued attempt
/// to the execution intent that owns it; the attempt resumes after release.
#[test]
fn launch_exit_after_runtime_admission_deferral_keeps_attempt_queued_until_release() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let cook_id = "launch-exit-runtime-admission-deferral";
        let dispatcher_calls = Arc::new(AtomicUsize::new(0));
        let lifecycle = test_lifecycle_store();
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&lifecycle, cook_id)
            .expect("detached handoff parent");
        let options = batch_cook_options(
            cook_id,
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::clone(&dispatcher_calls),
            }),
        );
        let run_id = options.identity.initial_run_id.clone();
        let mut promotion = runtime_admission_owner_process();

        let deferred = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("Cook defers behind the runtime promotion");
        assert_eq!(deferred.value.status.as_str(), "queued", "{deferred:?}");
        assert_eq!(deferred.exit_code, 75);

        // The detached launcher exits with the deferral: deliver its step
        // terminal exactly as the daemon would.
        let request = super::super::cook_step::cook_launch_step_request(
            cook_id,
            "launcher",
            std::path::Path::new("/bin/sh"),
            Vec::new(),
            home.path(),
            Default::default(),
        );
        super::super::cook_step::observe_cook_step_exit(
            &homeboy_core::daemon::step_job::StepTerminalDelivery {
                job_id: "deferred-launcher".to_string(),
                key: request.key.clone(),
                request,
                checkpoint: None,
                linked_durable_run_id: Some(cook_id.to_string()),
                child: None,
                outcome: homeboy_core::daemon::step_job::StepTerminalOutcome::Exited,
                error: None,
                exit_code: Some(75),
                cancelled: false,
                log_path: home.path().join("launcher.log"),
                daemon_scope: None,
            },
        )
        .expect("launcher exit is observed");

        let queued = lifecycle.read_record(&run_id).expect("queued attempt");
        assert_eq!(queued.state(), RunExecutionState::Queued, "{queued:?}");
        assert_eq!(
            serde_json::to_value(queued.execution_scheduling()).unwrap()["runtime_deferred"],
            true
        );
        assert!(queued.terminal_evidence().interrupted_owner.is_none());
        assert_eq!(queued.provider_executions_consumed(), 0);
        let parent = lifecycle.read_record(cook_id).expect("handoff parent");
        assert_ne!(parent.state(), RunExecutionState::Failed, "{parent:?}");
        assert!(parent.controller_failure().is_none());

        // The owner itself refuses to interrupt a queued, intent-held attempt.
        let untouched = agent_task_lifecycle::record_interrupted_local_owner_in_store(
            &lifecycle, &run_id, None,
        )
        .expect("interrupt is a no-op");
        assert_eq!(untouched.state(), RunExecutionState::Queued);
        assert_eq!(untouched.revision, queued.revision);

        let release = homeboy_core::paths::runtime_promotion_dir()
            .expect("runtime promotion directory")
            .join("runtime-admission-test-release");
        std::fs::write(release, b"release").expect("release simulated upgrade");
        promotion.wait().expect("upgrade owner exits");
        let ready_id = current_intent(&lifecycle, &run_id).intent_id;
        crate::agent_task_service::execute_execution_step_reported(
            &ready_id,
            Arc::new(ImmediateSuccessExecutor),
            |_| {
                Ok(Some(Arc::new(RecordingDetachedAttemptDispatcher {
                    dispatches: Arc::clone(&dispatcher_calls),
                })))
            },
            &QueuedRunTransport,
        )
        .expect("scheduler resumes the deferred attempt");
        assert_eq!(dispatcher_calls.load(Ordering::SeqCst), 1);
        let resumed = lifecycle.read_record(&run_id).expect("resumed attempt");
        assert_eq!(resumed.state(), RunExecutionState::Running);
        assert!(resumed.terminal_evidence().interrupted_owner.is_none());
    });
}

/// Resuming a Lab-pinned attempt must not probe its runner-only provider
/// command on the controller.
#[test]
fn deferred_lab_cook_attempt_resumes_with_runner_placement_without_local_probe() {
    use homeboy_lab_contract::{
        EffectiveExecutionPlacement, ExecutionPlacementDecision, ExecutionPlacementFallback,
        ExecutionPlacementIdentity, ExecutionPlacementOverrideAuthorization,
        ExecutionPlacementRequirement, ExecutionPlacementRunnerSelection, Placement,
        RunnerSelectionSource,
    };
    #[derive(Debug)]
    struct LabPinnedDispatcher {
        inner: RecordingDetachedAttemptDispatcher,
        decision: ExecutionPlacementDecision,
    }
    impl AgentTaskCookAttemptDispatcher for LabPinnedDispatcher {
        fn durable_recipe(&self) -> Result<Value> {
            Ok(serde_json::json!({
                "kind": "lab",
                "runner_id": "homeboy-lab",
                "execution_placement_decision": self.decision,
            }))
        }
        fn dispatch_attempt(
            &self,
            plan: AgentTaskPlan,
            run_id: &str,
            baseline: Option<&DerivedCookBaselineCapability>,
        ) -> Result<()> {
            self.inner.dispatch_attempt(plan, run_id, baseline)
        }
    }
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "deferred-lab-cook-runner-placement";
        let dispatches = Arc::new(AtomicUsize::new(0));
        let runner = ExecutionPlacementRunnerSelection {
            runner_id: "homeboy-lab".to_string(),
            source: RunnerSelectionSource::Explicit,
        };
        let decision = homeboy_core::parsed_command_preflight::PlacementDirective {
            requested: Placement::Auto,
            required: ExecutionPlacementRequirement::Lab,
            selected: EffectiveExecutionPlacement::Lab,
            runner: Some(runner.clone()),
            fallback: ExecutionPlacementFallback {
                local_allowed: false,
                reason: None,
            },
            override_authorization: ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        }
        .finalize(ExecutionPlacementIdentity {
            repository: "repo".to_string(),
            workspace: "/ws/repo".to_string(),
            task: "provider".to_string(),
            candidate: None,
            base: None,
        });
        let dispatcher = || LabPinnedDispatcher {
            inner: RecordingDetachedAttemptDispatcher {
                dispatches: Arc::clone(&dispatches),
            },
            decision: decision.clone(),
        };
        let missing_command = "/nonexistent/homeboy-17528/runner-owned/pi";
        assert!(!Path::new(missing_command).exists());
        let mut options = batch_cook_options(cook_id, Arc::new(dispatcher()));
        let executor = &mut options.identity.initial_plan.tasks[0].executor;
        executor.backend = "pi".to_string();
        executor.model = Some("test/model".to_string());
        executor.config = serde_json::json!({ "command": missing_command });
        let run_id = options.identity.initial_run_id.clone();
        let mut promotion = runtime_admission_owner_process();

        let deferred = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("Lab Cook defers behind the runtime owner");
        assert_eq!(deferred.exit_code, 75, "deferred Cook result: {deferred:?}");
        let record = agent_task_lifecycle::exact_record(&run_id).expect("deferred attempt");
        assert_eq!(
            serde_json::to_value(record.execution_scheduling()).unwrap()["runtime_deferred"],
            true
        );

        let release = homeboy_core::paths::runtime_promotion_dir()
            .expect("runtime promotion directory")
            .join("runtime-admission-test-release");
        std::fs::write(release, b"release").expect("release runtime owner");
        promotion.wait().expect("runtime owner exits");
        let lifecycle = test_lifecycle_store();
        let ready_id = current_intent(&lifecycle, &run_id).intent_id;
        crate::agent_task_service::execute_execution_step_reported(
            &ready_id,
            Arc::new(UnusedExecutor),
            |_| Ok(Some(Arc::new(dispatcher()))),
            &QueuedRunTransport,
        )
        .expect("queued Lab attempt is admitted without controller-local readiness");

        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
        let resumed = agent_task_lifecycle::exact_record(&run_id).expect("resumed attempt");
        assert_eq!(resumed.state(), RunExecutionState::Running);
        let placement = super::super::execution::queued_cook_placement(&resumed)
            .expect("resumed attempt matches its recipe")
            .expect("a Lab-pinned attempt resumes with its recorded placement");
        assert_eq!(placement.selected, EffectiveExecutionPlacement::Lab);
        assert_eq!(placement.runner, Some(runner));
    });
}

#[test]
fn workspace_base_capture_lock_times_out_while_another_controller_holds_it() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = CookRecipeStore::from_current_data_root().expect("recipe store");
        let cook_id = "cook-base-capture-lock-contention";
        let (holder_ready, wait_for_holder) = std::sync::mpsc::sync_channel(0);
        let (release_holder, holder_release) = std::sync::mpsc::sync_channel(0);

        std::thread::scope(|scope| {
            let holder_store = &store;
            let holder = scope.spawn(move || {
                holder_store.with_workspace_base_capture_lock_for_test(
                    cook_id,
                    std::time::Duration::from_secs(1),
                    || {
                        holder_ready.send(()).expect("report lock holder");
                        holder_release.recv().expect("release lock holder");
                        Ok(())
                    },
                )
            });
            wait_for_holder.recv().expect("holder acquired lock");

            let started = Instant::now();
            let error = store
                .with_workspace_base_capture_lock_for_test(
                    cook_id,
                    std::time::Duration::from_millis(50),
                    || Ok(()),
                )
                .expect_err("contending base capture must time out");
            release_holder.send(()).expect("release lock holder");
            holder
                .join()
                .expect("holder joins")
                .expect("holder releases cleanly");

            assert_eq!(error.details["kind"], "workspace_base_capture_lock_timeout");
            assert_eq!(error.details["timeout_ms"], 50);
            assert!(error.details["waited_ms"]
                .as_u64()
                .is_some_and(|waited| waited >= 50));
            assert!(started.elapsed() < std::time::Duration::from_secs(1));
        });
    });
}

/// A diverged destination is an operator workspace condition, not a transport
/// failure: retrying can never converge it, so the pre-provider validation
/// failure must be classified deterministic (`invalid_input`) and consume no
/// transport retries (#14699).
#[test]
fn diverged_workspace_base_ancestry_preflight_is_deterministic_not_transport_retryable() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let remote = tempfile::tempdir().expect("bare origin");
        let workspace = tempfile::tempdir().expect("workspace");
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(cwd).execute(&args);
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        git(remote.path(), &["init", "--bare"]);
        let status = homeboy_test_support::git::GitFixture::new(&std::env::current_dir().unwrap())
            .execute(&[
                "clone",
                remote.path().to_str().unwrap(),
                workspace.path().to_str().unwrap(),
            ]);
        assert!(status.status.success());
        git(
            workspace.path(),
            &["config", "user.email", "test@example.com"],
        );
        git(workspace.path(), &["config", "user.name", "Test"]);
        git(workspace.path(), &["checkout", "-b", "main"]);
        std::fs::write(workspace.path().join("base.txt"), "base\n").unwrap();
        git(workspace.path(), &["add", "base.txt"]);
        git(workspace.path(), &["commit", "-m", "base"]);
        git(workspace.path(), &["push", "-u", "origin", "main"]);

        let destination_root = tempfile::tempdir().expect("candidate worktree root");
        let destination = destination_root.path().join("candidate");
        let status = homeboy_test_support::git::GitFixture::new(&std::env::current_dir().unwrap())
            .execute(&[
                "clone",
                "--branch",
                "main",
                remote.path().to_str().unwrap(),
                destination.to_str().expect("candidate path"),
            ]);
        assert!(status.status.success());
        git(&destination, &["config", "user.email", "test@example.com"]);
        git(&destination, &["config", "user.name", "Test"]);
        git(&destination, &["checkout", "-b", "candidate"]);

        // Diverge: the base advances on origin while the destination commits
        // candidate-only work without rebasing onto it.
        std::fs::write(workspace.path().join("base-only.txt"), "base only\n").unwrap();
        git(workspace.path(), &["add", "base-only.txt"]);
        git(workspace.path(), &["commit", "-m", "advance base"]);
        git(workspace.path(), &["push"]);
        std::fs::write(destination.join("candidate-only.txt"), "candidate only\n").unwrap();
        git(&destination, &["add", "candidate-only.txt"]);
        git(&destination, &["commit", "-m", "candidate"]);

        let diverged =
            preflight_cook_workspace_base_ancestry(&destination, "main", "main", false, None)
                .expect_err("diverged destination is rejected before provider execution");
        assert_eq!(diverged.code.as_str(), "validation.invalid_argument");
        assert_eq!(
            diverged.details["workspace_base_ancestry"]["direction"],
            "diverged"
        );
        assert_ne!(
            diverged.retryable,
            Some(true),
            "a diverged workspace must not be classified as transport-retryable: {diverged}"
        );

        let outcome = crate::agent_task_lifecycle::build_pre_execution_failure_outcome(
            "cook-diverged-run",
            &AgentTaskRequest {
                schema: crate::agent_task::AGENT_TASK_REQUEST_SCHEMA.to_string(),
                task_id: "task-a".to_string(),
                group_key: None,
                parent_plan_id: None,
                executor: AgentTaskExecutor {
                    backend: "test".to_string(),
                    selector: None,
                    runtime_selection: None,
                    required_capabilities: Vec::new(),
                    secret_env: Vec::new(),
                    model: None,
                    config: Value::Null,
                },
                instructions: "run".to_string(),
                inputs: Value::Null,
                source_refs: Vec::new(),
                workspace: AgentTaskWorkspace::default(),
                component_contracts: Vec::new(),
                policy: crate::agent_task::AgentTaskPolicy::default(),
                limits: crate::agent_task::AgentTaskLimits::default(),
                expected_artifacts: Vec::new(),
                artifact_declarations: Vec::new(),
                output_declarations: Vec::new(),
                runtime_tools: Vec::new(),
                metadata: Value::Null,
                provider_readiness_routing: None,
                cook_baseline: None,
            },
            "workspace_base_ancestry_preflight",
            &diverged,
        );
        assert_eq!(
            outcome.failure_classification,
            Some(crate::agent_task::AgentTaskFailureClassification::InvalidInput)
        );
        assert_eq!(outcome.diagnostics[0].data["retryable"], false);
    });
}

#[test]
fn workspace_snapshot_fence_invalidation_is_retryable_without_provider_execution() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let remote = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let git = |path: &std::path::Path, args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(path).execute(&args);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(remote.path(), &["init", "--bare"]);
        let output = homeboy_test_support::git::GitFixture::new(&std::env::current_dir().unwrap())
            .execute(&[
                "clone",
                remote.path().to_str().unwrap(),
                source.path().to_str().unwrap(),
            ]);
        assert!(output.status.success());
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test"]);
        git(source.path(), &["checkout", "-b", "main"]);
        std::fs::write(source.path().join("base"), "base\n").unwrap();
        git(source.path(), &["add", "base"]);
        git(source.path(), &["commit", "-m", "base"]);
        git(source.path(), &["push", "-u", "origin", "main"]);
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("candidate");
        // Admission semantics under test, not the host volume's free space.
        let _capacity =
            homeboy_core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                root.path(),
            );
        git(
            source.path(),
            &[
                "worktree",
                "add",
                "-b",
                "candidate",
                destination.to_str().unwrap(),
                "main",
            ],
        );
        std::fs::write(source.path().join("newer"), "newer\n").unwrap();
        git(source.path(), &["add", "newer"]);
        git(source.path(), &["commit", "-m", "advance"]);
        git(source.path(), &["push"]);
        let prepared_base =
            homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);

        let mut options = batch_cook_options(
            "cook-snapshot-fence",
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::new(AtomicUsize::new(0)),
            }),
        );
        options.workspace.to_worktree = destination.display().to_string();
        options.workspace.source_worktree_path = Some(destination.clone());
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(destination.display().to_string());
        options.identity.initial_plan.tasks[0].metadata =
            serde_json::json!({ "worktree_provision": { "kind": "explicit_cwd" } });
        // A preview-prepared base ahead of the caller's checkout is what
        // projects an isolated attempt snapshot for an explicit workspace.
        options.identity.initial_plan.cook_prepared_base_sha = Some(prepared_base);
        options.provider_transport.attempt_dispatcher = None;
        let drift = destination.clone();
        crate::agent_task_scheduler::set_snapshot_fence_test_hook(move || {
            std::fs::write(drift.join("fence-drift"), "drift\n").unwrap();
        });
        let report = run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor))).unwrap();
        assert_eq!(report.value.status.as_str(), "pre_execution_failure");
        let record =
            agent_task_lifecycle::reconcile_status(&options.identity.initial_run_id).unwrap();
        assert_eq!(
            record.runner_phase().failure()["phase"],
            "workspace_snapshot_fence"
        );
        assert_eq!(record.runner_phase().failure()["retryable"], true);
        assert_eq!(record.provider_executions_consumed(), 0);
        assert!(record.provider_executions().is_empty());
        let retry = crate::agent_task_service::retry(
            &options.identity.initial_run_id,
            crate::agent_task_service::AgentTaskRetryOptions::default(),
        )
        .unwrap();
        assert_eq!(
            retry.record.cook_id(),
            Some(options.identity.cook_id.as_str())
        );
        assert_eq!(retry.record.cook_attempt(), Some(1));
    });
}

#[test]
fn retry_revalidates_a_generic_lab_workspace_inside_the_reservation_boundary() {
    for (case, cook_owned, expected_calls) in
        [("Cook retry", true, 2), ("standalone retry", false, 2)]
    {
        homeboy_core::test_support::with_isolated_home(|_| {
            let options = retryable_pre_provider_cook("cook-generic-lab-replay-race", 2);
            let workspace = tempfile::tempdir().expect("workspace");
            let marker = workspace.path().join("workspace.txt");
            std::fs::write(&marker, "recorded").expect("write recorded workspace");
            let mut replay_plan = options.identity.initial_plan.clone();
            replay_plan.metadata["generic_lab_command_replay"] = serde_json::json!({
                "schema": "homeboy/generic-lab-command-replay/v1",
                "normalized_args": ["homeboy", "bench"],
                "materialization": {
                    "canonical_root": workspace.path(),
                    "content_identity": "recorded",
                },
            });
            agent_task_lifecycle::persist_controller_plan_in_store(
                &test_lifecycle_store(),
                &options.identity.initial_run_id,
                &replay_plan,
            )
            .expect("persist generic Lab replay plan");
            if !cook_owned {
                agent_task_lifecycle::submit_plan(&replay_plan, Some("standalone-replay")).unwrap();
                agent_task_lifecycle::record_pre_execution_failure(
                    "standalone-replay",
                    &replay_plan,
                    "lab_daemon_admission",
                    &Error::internal_unexpected("daemon unavailable").with_retryable(true),
                )
                .unwrap();
            }
            let source = if cook_owned {
                options.identity.initial_run_id.as_str()
            } else {
                "standalone-replay"
            };
            // Neither public entry point may reserve a generic replay without preflight.
            assert!(
                crate::agent_task_service::retry(
                    source,
                    crate::agent_task_service::AgentTaskRetryOptions {
                        new_run_id: Some("unvalidated"),
                        ..Default::default()
                    }
                )
                .is_err(),
                "{case}"
            );
            assert!(
                agent_task_lifecycle::retry(source, Some("unvalidated")).is_err(),
                "{case}"
            );
            assert!(
                !agent_task_lifecycle::run_record_exists("unvalidated").unwrap(),
                "{case}"
            );
            let (change_started_tx, change_started_rx) = mpsc::sync_channel(0);
            let (change_done_tx, change_done_rx) = mpsc::sync_channel(0);
            let changed_marker = marker.clone();
            let changer = std::thread::spawn(move || {
                change_started_rx
                    .recv()
                    .expect("wait for initial preflight");
                std::fs::write(changed_marker, "changed").expect("change workspace concurrently");
                change_done_tx.send(()).expect("report workspace change");
            });
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let error = crate::agent_task_service::retry(
                source,
                crate::agent_task_service::AgentTaskRetryOptions {
                    new_run_id: Some("cook-generic-lab-replay-race-attempt-2"),
                    preflight: Some(&|plan| {
                        assert!(plan.metadata["generic_lab_command_replay"].is_object());
                        let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let identity = std::fs::read_to_string(&marker).expect("read workspace");
                        if call == 0 {
                            assert_eq!(identity, "recorded", "initial preflight succeeds");
                            change_started_tx.send(()).expect("start workspace change");
                            change_done_rx.recv().expect("wait for workspace change");
                            return Ok(());
                        }
                        if identity != "recorded" {
                            return Err(Error::validation_invalid_argument(
                                "workspace",
                                "generic Lab replay workspace changed during retry admission",
                                None,
                                None,
                            ));
                        }
                        Ok(())
                    }),
                    ..Default::default()
                },
            )
            .expect_err("locked retry revalidation rejects the concurrent workspace change");
            changer.join().expect("workspace changer");

            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                expected_calls,
                "{case}"
            );
            assert!(
                error.message.contains("changed during retry admission"),
                "{case}"
            );
            assert!(
                !agent_task_lifecycle::run_record_exists("cook-generic-lab-replay-race-attempt-2")
                    .expect("check retry reservation"),
                "{case}: revalidation failure must leave no successor"
            );
        });
    }
}

#[test]
fn cook_lab_workspace_stage_failure_advertises_runtime_refresh_and_retry() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let run_id = "cook-invalid-input-attempt-1";
        let mut options = batch_cook_options(
            "cook-invalid-input",
            Arc::new(AdmissionFailingAttemptDispatcher {
                message: "invalid controller-owned Lab handoff input",
                runtime_recovery: Some(
                    agent_task_lifecycle::AgentTaskLabRuntimeRecovery::refresh_homeboy(
                        "homeboy-lab",
                        "homeboy 1.2.3+required",
                        "required",
                    ),
                ),
                phase: "lab_staging_controller",
                retryable: false,
            }),
        );
        options.provider_transport.provider_invocation =
            Some(homeboy_core::command_invocation::CommandInvocation {
                argv: vec!["fixture-provider".to_string()],

                ..Default::default()
            });
        options.identity.initial_run_id = run_id.to_string();
        options.retry_policy.max_attempts = 2;

        let result = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("cook returns the persisted input failure");

        assert_eq!(result.exit_code, 1);
        assert_eq!(result.value.status.as_str(), "pre_execution_failure");
        assert_eq!(result.value.attempts.len(), 1);
        assert_eq!(result.value.history_run_ids, vec![run_id]);
        let context = result
            .value
            .failure_context
            .as_ref()
            .expect("failure context");
        let runtime_actions: Vec<_> = context
            .legal_actions
            .iter()
            .filter(|action| action.action == "refresh_lab_runtime")
            .collect();
        assert_eq!(runtime_actions.len(), 1);
        assert_eq!(
            runtime_actions[0].command,
            "homeboy runner refresh-homeboy homeboy-lab --ref required"
        );
        // No provider ran, so the recipe replays the attempt once repaired.
        assert_eq!(
            context.recovery_step,
            Some(crate::agent_task_service::CookRecoveryStep::Retry {
                replaces_checkpoint: false
            })
        );
        assert!(context
            .next_actions
            .iter()
            .all(|action| action.action != "refresh_lab_runtime"));
        assert_eq!(
            result.value.terminal_phase.as_deref(),
            Some("lab_staging_controller")
        );
        assert_eq!(
            result.value.terminal_failure_classification.as_deref(),
            Some("invalid_input")
        );
        let record = agent_task_lifecycle::reconcile_status(run_id).expect("attempt exists");
        assert!(record.provider_handles().is_empty());
        assert_eq!(record.provider_executions_consumed(), 0);
    });
}

#[test]
fn concurrent_missing_task_base_capture_serializes_and_reuses_its_sha() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        std::fs::create_dir(&repository).expect("create repository");
        let git = |args: &[&str]| {
            homeboy_test_support::git::run(&repository, &args);
        };
        git(&["init", "-b", "main"]);
        std::fs::write(repository.join("fixture.txt"), "base\n").expect("write base");
        git(&["add", "fixture.txt"]);
        git(&[
            "-c",
            "user.name=Homeboy Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "base",
        ]);
        let stale_sha = homeboy_core::git::run_git(
            &repository,
            &["rev-parse", "HEAD"],
            "resolve stale checkout HEAD",
        )
        .expect("stale HEAD")
        .trim()
        .to_string();
        git(&[
            "remote",
            "add",
            "origin",
            repository.to_str().expect("repository path"),
        ]);
        let destination = temp.path().join("destination");
        git(&[
            "worktree",
            "add",
            "-b",
            "fixture-candidate",
            destination.to_str().expect("destination path"),
            "HEAD",
        ]);

        // A merge lands after the destination was created. Neither its HEAD
        // nor the recipe's pre-dispatch diff boundary may bypass admission.
        std::fs::write(repository.join("merged.txt"), "landed before admission\n").unwrap();
        git(&["add", "merged.txt"]);
        git(&[
            "-c",
            "user.name=Homeboy Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "merged change",
        ]);
        let expected_sha = homeboy_core::git::run_git(
            &repository,
            &["rev-parse", "HEAD"],
            "resolve fresh remote tip",
        )
        .unwrap()
        .trim()
        .to_string();
        assert_ne!(stale_sha, expected_sha);
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("isolated roots");
        let store = CookRecipeStore::new(roots.clone());
        let lifecycle_store = AgentTaskLifecycleStore::new(roots);
        let cook_id = "cook-concurrent-task-base-capture";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.workspace.source_worktree_path = Some(destination.clone());
        options.workspace.task_base_sha = Some(stale_sha);
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(destination.display().to_string());
        options.identity.initial_plan.tasks[0].workspace.kind =
            Some("homeboy-worktree".to_string());
        options.identity.initial_plan.tasks[0]
            .workspace
            .materialization = serde_json::json!({
            "kind": "homeboy-worktree",
            "id": options.workspace.to_worktree.clone(),
            "root": destination,
            "branch": "fixture-candidate",
        });
        homeboy_core::worktree::adopt(homeboy_core::worktree::WorktreeAdoptOptions {
            handle: options.workspace.to_worktree.clone(),
            path: destination.display().to_string(),
            kind: Some("test-fixture".to_string()),
            provenance: None,
        })
        .expect("register destination workspace");
        store
            .persist_initial_recipe(&options)
            .expect("persist incomplete recipe");
        materialize_initial_cook_attempt_with_stores(&store, &lifecycle_store, &options)
            .expect("materialize initial attempt");

        let capture_counter = Arc::new(WorkspaceBaseCaptureHook {
            workspace: destination.clone(),
            count: AtomicUsize::new(0),
            fail_after_recipe_persistence: AtomicBool::new(false),
        });
        *WORKSPACE_BASE_CAPTURE_HOOK
            .lock()
            .expect("install workspace base capture counter") = Some(Arc::clone(&capture_counter));
        // Two controllers reach the base capture together. Only the capture is
        // concurrent: whole spines of one Cook cannot run side by side, because
        // `run_cook_with_runtime` admits a single driver per Cook (#15566).
        let mut winner_options = options.clone();
        let mut loser_options = options.clone();
        let barrier = Arc::new(Barrier::new(2));
        let (winner, loser) = std::thread::scope(|scope| {
            let winner = scope.spawn(|| {
                barrier.wait();
                pin_and_persist_initial_cook_workspace_base(
                    &store,
                    &lifecycle_store,
                    &mut winner_options,
                )
            });
            let loser = scope.spawn(|| {
                barrier.wait();
                pin_and_persist_initial_cook_workspace_base(
                    &store,
                    &lifecycle_store,
                    &mut loser_options,
                )
            });
            (
                winner.join().expect("capture owner joins"),
                loser.join().expect("capture peer joins"),
            )
        });
        winner.expect("first concurrent controller captures the missing base");
        loser.expect("second concurrent controller reuses the captured base");
        for captured in [&winner_options, &loser_options] {
            assert_eq!(
                captured.workspace.task_base_sha.as_deref(),
                Some(expected_sha.as_str()),
                "each controller proceeds from the one captured base"
            );
        }
        *WORKSPACE_BASE_CAPTURE_HOOK
            .lock()
            .expect("remove workspace base capture counter") = None;
        assert_eq!(
            capture_counter.count.load(Ordering::SeqCst),
            1,
            "only the recovered claim owner reaches origin"
        );
        let recipe = store.load_recipe(cook_id).expect("captured recipe");
        let advertised = homeboy_core::git::run_git(
            &destination,
            &["ls-remote", "--heads", "origin", "main"],
            "observe admission tip",
        )
        .expect("remote tip");
        assert_eq!(
            advertised.split_whitespace().next(),
            Some(expected_sha.as_str())
        );
        let behind = homeboy_core::git::run_git(
            &destination,
            &[
                "rev-list",
                "--count",
                &format!("{expected_sha}..refs/remotes/origin/main"),
            ],
            "count commits behind at admission",
        )
        .expect("admission freshness");
        assert_eq!(behind.trim(), "0");
        assert_eq!(
            recipe.finalization["task_base_sha"],
            serde_json::json!(expected_sha)
        );
        assert_eq!(
            store
                .load_recipe(cook_id)
                .expect("reloaded recipe")
                .finalization["task_base_sha"],
            serde_json::json!(expected_sha)
        );
    });
}

#[cfg(unix)]
#[test]
fn declared_base_admission_requeues_until_origin_recovers_or_budget_exhausts() {
    homeboy_core::test_support::with_isolated_home(|home| {
        use homeboy_core::test_support::EnvVarGuard;
        use std::os::unix::fs::PermissionsExt;

        let (repository, _) = unreachable_origin_repository(home.path(), false);
        let destination = home.path().join("candidate");
        let git = |args: &[&str]| homeboy_test_support::git::run(&repository, args);
        git(&["remote", "set-url", "origin", repository.to_str().unwrap()]);
        git(&[
            "worktree",
            "add",
            "-b",
            "candidate",
            destination.to_str().unwrap(),
            "main",
        ]);
        let _capacity =
            homeboy_core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                home.path(),
            );
        let path = std::env::var_os("PATH").unwrap();
        let real_git = std::env::split_paths(&path)
            .map(|p| p.join("git"))
            .find(|p| p.is_file())
            .unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let wrapper = bin.join("git");
        std::fs::write(&wrapper, "#!/bin/sh\nif [ \"$1\" = ls-remote ] && [ -f \"$COOK_TEST_OUTAGE\" ]; then\n echo 'fatal: Could not resolve host: origin.example' >&2\n exit 1\nfi\nexec \"$COOK_TEST_REAL_GIT\" \"$@\"\n").unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let outage = home.path().join("outage");
        let _path = EnvVarGuard::set(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
        );
        let _real_git = EnvVarGuard::set("COOK_TEST_REAL_GIT", real_git);
        let _outage = EnvVarGuard::set("COOK_TEST_OUTAGE", &outage);
        let _no_retry = without_in_place_base_retries();
        let store = test_lifecycle_store();
        let observation = store.open_observation_initialized().unwrap();
        // Exhaustion first so the successful Cook's workspace ownership cannot
        // affect the refusal case. Drive the queue with a synthetic drain time.
        for recover in [false, true] {
            std::fs::write(&outage, "offline").unwrap();
            let dispatches = Arc::new(AtomicUsize::new(0));
            let mut options = batch_cook_options(
                if recover {
                    "base-recovers"
                } else {
                    "base-exhausts"
                },
                Arc::new(RecordingDetachedAttemptDispatcher {
                    dispatches: dispatches.clone(),
                }),
            );
            options.workspace.source_worktree_path = Some(destination.clone());
            options.workspace.to_worktree = destination.display().to_string();
            options.identity.initial_plan.tasks[0].workspace.root =
                Some(destination.display().to_string());
            let run_id = &options.identity.initial_run_id;
            for attempt in 1..=5 {
                if attempt == 5 && recover {
                    std::fs::remove_file(&outage).unwrap();
                }
                let report =
                    run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor))).unwrap();
                let record = store.read_record(run_id).unwrap();
                if attempt == 5 {
                    if recover {
                        assert_eq!(
                            dispatches.load(Ordering::SeqCst),
                            1,
                            "{:?}",
                            report.value.stop_reason
                        );
                    } else {
                        assert_eq!(dispatches.load(Ordering::SeqCst), 0);
                        assert_eq!(report.value.status.as_str(), "pre_execution_failure");
                        let failure = record.runner_phase().failure();
                        assert_eq!(failure["error_code"], "git.transient_transport");
                        assert_eq!(failure["failure_classification"], "transient");
                        assert_eq!(failure["details"]["attempts"], 5);
                        assert!(failure["message"]
                            .as_str()
                            .unwrap()
                            .contains("5 Cook admission attempts"));
                    }
                    break;
                }
                assert_eq!(
                    report.value.status.as_str(),
                    "queued",
                    "{:?}",
                    report.value.stop_reason
                );
                assert!(record.runner_phase().failure().is_null());
                assert_eq!(dispatches.load(Ordering::SeqCst), 0);
                assert!(observation
                    .next_pending_work_intent(homeboy_engine_primitives::now_ms())
                    .unwrap()
                    .is_none());
                let work = observation
                    .next_pending_work_intent(i64::MAX as u64)
                    .unwrap()
                    .unwrap();
                let intent = crate::agent_task_service::current_execution_intent(&store, &record)
                    .unwrap()
                    .unwrap();
                assert_eq!(work.id, intent.intent_id);
                observation
                    .acknowledge_work_intent(&work.id, &serde_json::json!({}))
                    .unwrap();
                assert!(agent_task_lifecycle::claim_exact_execution_intent_in_store(
                    &store,
                    &intent,
                    |_, _| Ok(())
                )
                .unwrap()
                .is_some());
            }
        }
    });
}

/// An unreachable origin must not admit a potentially stale cached base.
#[test]
fn cook_base_pin_requires_reachable_origin_even_with_cached_ref() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("temporary repository");
        let (repository, _) = unreachable_origin_repository(temp.path(), true);
        let _no_retry = without_in_place_base_retries();

        let mut options = batch_cook_options(
            "cook-base-transport-fallback",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.workspace.source_worktree_path = Some(repository.clone());
        let error = pin_cook_workspace_base_at(&mut options, &repository)
            .expect_err("cached tracking refs cannot prove freshness at admission");
        assert_eq!(error.retryable, Some(true));
        assert!(options.workspace.task_base_sha.is_none());
        assert!(options.identity.initial_plan.cook_workspace_base.is_none());
    });
}

/// A purely local checkout has no remote tip to pin. Admission and every
/// re-entry (daemon restart, recovery) keep its pre-dispatch boundary instead
/// of failing to resolve an `origin` that was never configured (#18885).
#[test]
fn cook_base_pin_keeps_checkout_boundary_when_no_origin_is_configured() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("temporary repository");
        let (repository, head) = unreachable_origin_repository(temp.path(), false);
        homeboy_test_support::git::run(&repository, &["remote", "remove", "origin"]);
        assert!(!workspace_has_origin_remote(&repository));

        let mut options = batch_cook_options(
            "cook-base-no-origin",
            Arc::new(AcceptedDetachedAttemptDispatcher),
        );
        options.workspace.source_worktree_path = Some(repository.clone());
        options.workspace.task_base_sha = Some(head.clone());
        for _ in 0..2 {
            pin_cook_workspace_base_at(&mut options, &repository)
                .expect("a local-only checkout admits its own boundary");
            assert_eq!(
                options.workspace.task_base_sha.as_deref(),
                Some(head.as_str())
            );
            assert!(options.identity.initial_plan.cook_workspace_base.is_none());
        }
    });
}

/// A base preflight retries a refused connection in place for 90 seconds.
/// `declared_base_rides_out_a_resolver_outage` covers those retries; admission
/// tests only need the failure that follows them.
fn without_in_place_base_retries() -> homeboy_core::test_support::EnvVarGuard {
    homeboy_core::test_support::EnvVarGuard::set(
        crate::agent_task_promotion::TEST_DECLARED_BASE_RETRY_WINDOW_MS_ENV,
        "0",
    )
}

/// Build a checkout whose `origin` is unreachable, optionally retaining the
/// remote-tracking ref a previous fetch would have left behind.
#[cfg(test)]
fn unreachable_origin_repository(temp: &Path, with_tracking_ref: bool) -> (PathBuf, String) {
    let repository = temp.join("repository");
    std::fs::create_dir(&repository).expect("create repository");
    let git = |args: &[&str]| {
        homeboy_test_support::git::run(&repository, &args);
    };
    git(&["init", "-b", "main"]);
    std::fs::write(repository.join("fixture.txt"), "base\n").expect("write base");
    git(&["add", "fixture.txt"]);
    git(&[
        "-c",
        "user.name=Homeboy Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-m",
        "base",
    ]);
    let head = String::from_utf8(
        homeboy_test_support::git::GitFixture::new(&repository)
            .execute(&["rev-parse", "HEAD"])
            .stdout,
    )
    .expect("HEAD is UTF-8")
    .trim()
    .to_string();
    if with_tracking_ref {
        git(&["update-ref", "refs/remotes/origin/main", &head]);
    }
    // Port 1 refuses immediately, so the preflight fails as transport without
    // depending on any external network.
    git(&[
        "remote",
        "add",
        "origin",
        "https://127.0.0.1:1/repository.git",
    ]);
    (repository, head)
}

/// #18450: concurrent submissions sharing an admission key admit exactly one
/// Cook, and every caller receives its id. Once that Cook is terminal, the key
/// admits a new Cook.
#[test]
fn concurrent_submits_with_one_admission_key_admit_exactly_one_cook() {
    homeboy_core::test_support::with_isolated_home(|_| {
        const SUBMITTERS: usize = 6;
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("isolated roots");
        let store = CookRecipeStore::new(roots.clone());
        let lifecycle_store = AgentTaskLifecycleStore::new(roots);
        let dispatches = Arc::new(AtomicUsize::new(0));
        let submit = |cook_id: String| {
            let mut request = batch_cook_options(
                &cook_id,
                Arc::new(RecordingDetachedAttemptDispatcher {
                    dispatches: Arc::clone(&dispatches),
                }),
            );
            request.identity.initial_plan.metadata[super::super::COOK_ADMISSION_KEY_METADATA] =
                serde_json::json!("import-loop:task-61");
            CookService::run(
                request,
                CookRuntime::production(Arc::new(UnusedExecutor), &store, &lifecycle_store),
            )
            .expect("submission returns a Cook")
            .value
        };
        let barrier = Barrier::new(SUBMITTERS);
        let reports = std::thread::scope(|scope| {
            let handles = (0..SUBMITTERS)
                .map(|index| {
                    let (barrier, submit) = (&barrier, &submit);
                    scope.spawn(move || {
                        barrier.wait();
                        submit(format!("admission-key-cook-{index}"))
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("submitter"))
                .collect::<Vec<_>>()
        });

        let admitted = (0..SUBMITTERS)
            .map(|index| format!("admission-key-cook-{index}"))
            .filter(|cook_id| store.recipe_exists(cook_id))
            .collect::<Vec<_>>();
        assert_eq!(admitted.len(), 1, "exactly one Cook is admitted");
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
        let admitted = &admitted[0];
        let run_id = format!("{admitted}-run");
        for report in &reports {
            assert_eq!(&report.cook_id, admitted, "every caller receives its id");
            assert_eq!(report.latest_run_id.as_deref(), Some(run_id.as_str()));
            assert!(!report.disposition.is_terminal(), "{}", report.status);
        }

        agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
            record.set_state_for_test(RunExecutionState::Failed);
        })
        .expect("terminal Cook");
        let fresh = submit("admission-key-cook-after-terminal".to_string());
        assert_eq!(fresh.cook_id, "admission-key-cook-after-terminal");
        assert_eq!(dispatches.load(Ordering::SeqCst), 2);
    });
}

/// #19543: review feedback on a published Cook through the public
/// `submit_cook_feedback` lifecycle API.
mod published_review_feedback {
    use super::*;
    use crate::agent_task_service::{cook_feedback_work::advance_feedback, WorkJobStep};

    const PR: &str = "https://github.com/example/fixture/pull/7";

    pub(super) fn feedback_work(receipt: &Value) -> Value {
        let id = receipt["recovery"]["intent_id"]
            .as_str()
            .expect("queued intent");
        test_lifecycle_store()
            .open_observation_initialized()
            .unwrap()
            .work_intent_by_id(id)
            .unwrap()
            .expect("durable intent")
            .payload
    }

    pub(super) fn dispatch_feedback(receipt: &Value) -> Value {
        match advance_feedback(feedback_work(receipt)).unwrap() {
            WorkJobStep::Complete(report) => report,
            WorkJobStep::Continue { progress, .. } if progress["step"]["kind"] == "retry" => {
                progress
            }
            WorkJobStep::Continue { .. } => panic!("terminal source should admit rework"),
        }
    }

    /// A `gh` that reports the published PR open and refuses anything else.
    fn open_pr_gh(home: &tempfile::TempDir) -> homeboy_core::test_support::EnvVarGuard {
        let bin = home.path().join("fake-gh-bin");
        std::fs::create_dir_all(&bin).unwrap();
        homeboy_test_support::write_executable(
            &bin.join("gh"),
            r#"#!/bin/sh
case "$*" in
  'pr view '*' --json state') echo '{"state":"OPEN"}' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 1 ;;
esac
"#,
            0o755,
        )
        .unwrap();
        homeboy_core::test_support::EnvVarGuard::set(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
    }

    #[test]
    fn agent_task_finalization_advances_promoted_checkout_onto_moved_target() {
        use homeboy_test_support::git::{output, run as git};

        homeboy_core::test_support::with_isolated_home(|home| {
            let _gh = open_pr_gh(home);
            for obstructed in [false, true] {
                let fixture = tempfile::tempdir_in(home.path()).unwrap();
                let remote = fixture.path().join("origin.git");
                let upstream = fixture.path().join("upstream");
                let destination = fixture.path().join("destination");
                git(
                    home.path(),
                    &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
                );
                git(
                    home.path(),
                    &[
                        "clone",
                        remote.to_str().unwrap(),
                        upstream.to_str().unwrap(),
                    ],
                );
                git(&upstream, &["config", "user.name", "Test"]);
                git(&upstream, &["config", "user.email", "test@example.test"]);
                std::fs::write(upstream.join("trunk.txt"), "base\n").unwrap();
                std::fs::write(upstream.join("feature.txt"), "base\n").unwrap();
                git(&upstream, &["add", "."]);
                git(&upstream, &["commit", "-m", "base"]);
                git(&upstream, &["push", "origin", "main"]);
                git(
                    home.path(),
                    &[
                        "clone",
                        remote.to_str().unwrap(),
                        destination.to_str().unwrap(),
                    ],
                );
                git(&destination, &["config", "user.name", "Test"]);
                git(&destination, &["config", "user.email", "test@example.test"]);
                git(&destination, &["checkout", "-b", "fix/8058"]);
                let base = output(&destination, &["rev-parse", "HEAD"]);
                std::fs::write(destination.join("feature.txt"), "candidate\n").unwrap();
                git(&destination, &["commit", "-am", "candidate"]);
                let candidate = crate::agent_task::AgentTaskCandidate {
                    base_sha: base.clone(),
                    candidate_sha: output(&destination, &["rev-parse", "HEAD"]),
                    tree_sha: output(&destination, &["rev-parse", "HEAD^{tree}"]),
                    excluded_dependency_paths: 0,
                };
                git(&destination, &["reset", "--hard", &base]);

                let cook_id = if obstructed {
                    "cook-21332-obstructed"
                } else {
                    "cook-21332"
                };
                let mut options =
                    batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
                options.finalization.no_finalize = false;
                options.finalization.head = Some("fix/8058".into());
                options.workspace.to_worktree = destination.display().to_string();
                options.workspace.source_worktree_path = Some(destination.clone());
                options.workspace.task_base_sha = Some(base.clone());
                options.gates.verify = vec![
                    "test \"$(cat feature.txt)\" = candidate && git reset -q HEAD -- feature.txt"
                        .into(),
                ];
                let run_id = &options.identity.initial_run_id;
                persist_initial_recipe(&options).unwrap();
                super::super::super::materialize_initial_cook_attempt(&options).unwrap();
                test_lifecycle_store()
                    .record_run_aggregate(
                        run_id,
                        &options.identity.initial_plan,
                        &crate::agent_task_scheduler::AgentTaskAggregate {
                            outcomes: vec![crate::agent_task::AgentTaskOutcome {
                                task_id: "provider".into(),
                                status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
                                candidate: Some(candidate),
                                outputs: test_review_form_outputs(),
                                ..Default::default()
                            }],
                            totals: crate::agent_task_scheduler::AgentTaskAggregateTotals {
                                succeeded: 1,
                                ..Default::default()
                            },
                            schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.into(),
                            plan_id: options.identity.initial_plan.plan_id.clone(),
                            events: Vec::new(),
                            artifact_lineage: Vec::new(),
                            child_runs: Vec::new(),
                            artifact_bindings: Vec::new(),
                            queue: Default::default(),
                        },
                    )
                    .unwrap();
                succeed(run_id);
                let store = test_lifecycle_store();
                let promotion = promote_attempt_in_store(&store, &options, run_id).unwrap();
                assert_eq!(
                    promotion.status,
                    AgentTaskPromotionStatus::Applied,
                    "{promotion:#?}"
                );
                store
                    .record_promotion(run_id, serde_json::to_value(&promotion).unwrap())
                    .unwrap();

                std::fs::write(upstream.join("trunk.txt"), "advanced\n").unwrap();
                std::fs::write(upstream.join("added.txt"), "upstream\n").unwrap();
                git(&upstream, &["add", "."]);
                git(&upstream, &["commit", "-m", "advance main"]);
                if obstructed {
                    std::fs::write(destination.join(".git/info/exclude"), "added.txt\n").unwrap();
                    std::fs::write(destination.join("added.txt"), "operator\n").unwrap();
                }
                git(&upstream, &["push", "origin", "main"]);
                let moved = output(&upstream, &["rev-parse", "HEAD"]);
                // No status/diff in the destination before publication: those can
                // refresh the real index that promotion rebuilt with read-tree.
                let mut backend = CaptureBackend {
                    commit_real: true,
                    push_real: true,
                    hydrate_gate_proof_run_id: Some(run_id.clone()),
                    ..Default::default()
                };
                publish_cook_candidate(
                    run_id,
                    CookPublication::Automatic(&options, &promotion),
                    &mut backend,
                    test_publication_stores(
                        &CookRecipeStore::from_current_data_root().unwrap(),
                        &store,
                    ),
                )
                .unwrap();
                let published = output(&remote, &["rev-parse", "refs/heads/fix/8058"]);
                assert_eq!(
                    output(&destination, &["rev-parse", &format!("{published}^1")]),
                    moved
                );
                let feedback = || {
                    super::super::super::submit_cook_feedback(submission(cook_id, "Fix the review"))
                };
                let recorded = store.read_record(run_id).unwrap();
                let warning =
                    super::super::super::recorded_finalization_receipt(recorded.cook_delivery())
                        .and_then(|receipt| {
                            super::super::super::publication_receipt(receipt).worktree_warning
                        });
                if obstructed {
                    let warning = warning
                        .as_deref()
                        .expect("the published receipt records the refusal");
                    assert!(warning.contains("ignored file added.txt"), "{warning}");
                    assert_eq!(output(&destination, &["rev-parse", "HEAD"]), base);
                    assert_eq!(
                        output(&destination, &["write-tree"]),
                        promotion.candidate.as_ref().unwrap().tree_sha
                    );
                    assert_eq!(
                        std::fs::read_to_string(destination.join("added.txt")).unwrap(),
                        "operator\n"
                    );
                    let error =
                        feedback().expect_err("feedback must not reuse the refused checkout");
                    assert!(error.message.contains(warning), "{error}");
                    assert!(
                        error.message.contains("fast-forward the worktree"),
                        "{error}"
                    );

                    // Clear the obstruction, leaving the staged candidate intact.
                    std::fs::remove_file(destination.join("added.txt")).unwrap();
                    git(&destination, &["merge", "--ff-only", "origin/fix/8058"]);
                } else {
                    assert!(warning.is_none(), "{warning:?}");
                }

                assert_eq!(
                    output(&destination, &["rev-parse", "HEAD"]),
                    published,
                    "{warning:?}"
                );
                assert_eq!(
                    output(&destination, &["write-tree"]),
                    output(&destination, &["rev-parse", "HEAD^{tree}"])
                );
                assert_eq!(output(&destination, &["status", "--porcelain"]), "");
                let recovery = dispatch_feedback(&feedback().unwrap());
                let successor = recovery["run_id"]
                    .as_str()
                    .expect("feedback admitted a successor");
                let plan = store.read_controller_plan(successor).unwrap();
                let root = plan.tasks[0]
                    .workspace
                    .root
                    .as_deref()
                    .expect("feedback source");
                assert_eq!(Path::new(root), destination);
                let snapshot = homeboy_core::source_snapshot::collect_local_checked(
                    "local",
                    Path::new(root),
                    Some(root),
                    "git",
                )
                .unwrap();
                assert!(!snapshot.dirty, "{snapshot:?}");
            }
        });
    }

    fn succeed(run_id: &str) {
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Succeeded);
            record.lifecycle.execution.state = record.state().into();
        })
        .unwrap();
    }

    fn publish(run_id: &str, head: &str) {
        succeed(run_id);
        agent_task_lifecycle::record_cook_finalization_in_store(
            &test_lifecycle_store(),
            run_id,
            serde_json::json!({
                "status": "draft_published",
                "pr_url": PR,
                "publication_proof": {"binding": {"remote_sha": head}},
            }),
        )
        .unwrap();
    }

    fn cook(cook_id: &str, max_attempts: u32) -> String {
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = format!("{cook_id}-attempt-1");
        options.retry_policy.max_attempts = max_attempts;
        persist_initial_recipe(&options).unwrap();
        super::super::super::materialize_initial_cook_attempt(&options).unwrap();
        options.identity.initial_run_id
    }

    fn submission(cook_id: &str, text: &str) -> super::super::super::CookFeedbackSubmission {
        super::super::super::CookFeedbackSubmission {
            cook_id: cook_id.to_string(),
            candidate: None,
            author: "reviewer".to_string(),
            source: "review".to_string(),
            text: text.to_string(),
            idempotency_key: None,
        }
    }

    /// Reserve the Cook's next attempt from `source` the way an earlier
    /// review did, leaving no feedback pending.
    fn earlier_rework(cook_id: &str, source: &str) -> String {
        let store =
            crate::agent_task_feedback::CookFeedbackStore::from_current_data_root().unwrap();
        let (earlier, _) = store
            .submit(
                cook_id,
                "earlier",
                "reviewer",
                "review",
                "Earlier review",
                "earlier",
            )
            .unwrap();
        let successor = super::super::super::retry(source, Default::default())
            .unwrap()
            .record
            .run_id;
        store
            .acknowledge_attempt(cook_id, &[earlier], Some(&successor))
            .unwrap();
        successor
    }

    #[test]
    fn published_cook_with_exhausted_budget_admits_a_review_rework() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let _gh = open_pr_gh(home);
            let cook_id = "cook-19543-exhausted";
            // `--attempts 1`, spent by the attempt that published the PR.
            let source = cook(cook_id, 1);
            publish(&source, "54b806b");

            let result =
                super::super::super::submit_cook_feedback(submission(cook_id, "Fix the review"))
                    .expect("a published Cook takes review feedback on a fresh budget");

            assert_eq!(result["state"], "queued");
            assert_eq!(load_recipe(cook_id).unwrap().attempts.len(), 1);
            let recovery = dispatch_feedback(&result);
            let successor = recovery["run_id"].as_str().expect("continuation run ID");
            assert_ne!(successor, source);
            assert_eq!(result["created"], true);
            let recipe = load_recipe(cook_id).unwrap();
            assert_eq!(recipe.attempts.len(), 2);
            assert_eq!(recipe.attempts[1].attempt, 2);
            assert_eq!(recipe.attempts[1].run_id, successor);
            let plan = &recipe.attempts[1].plan.tasks[0];
            assert_eq!(plan.inputs["cook_loop"]["operator_feedback"], true);
            assert_eq!(plan.workspace.task_url.as_deref(), Some(PR));
            let feedback = crate::agent_task_feedback::CookFeedbackStore::from_current_data_root()
                .unwrap()
                .list(cook_id)
                .unwrap();
            assert_eq!(feedback.len(), 1);
            assert_eq!(
                feedback[0].state,
                crate::agent_task_feedback::FeedbackState::Pending
            );
        });
    }

    #[test]
    fn feedback_returns_to_pending_when_its_attempt_ends_unpublished() {
        use crate::agent_task_feedback::{
            feedback_delivery, CookFeedbackStore, FeedbackDelivery, FeedbackState,
        };

        homeboy_core::test_support::with_isolated_home(|home| {
            let _gh = open_pr_gh(home);
            let lifecycle = test_lifecycle_store();
            let feedback = CookFeedbackStore::new(lifecycle.data_root());
            for (case, status) in [
                ("provider failed", Some(CookStatus::DurableFailure)),
                ("discarded without candidate", Some(CookStatus::NoCandidate)),
                ("red gates", Some(CookStatus::Gate(GateVerdict::GateFailed))),
                ("published", Some(CookStatus::ReviewReady)),
                ("live", None),
            ] {
                let cook_id = format!("feedback-{}", case.replace(' ', "-"));
                let source = cook(&cook_id, 3);
                publish(&source, "54b806b");
                let receipt =
                    super::super::super::submit_cook_feedback(submission(&cook_id, case)).unwrap();
                let delivery = dispatch_feedback(&receipt);
                let attempt = delivery["run_id"].as_str().unwrap();
                let snapshot = feedback.list(&cook_id).unwrap();
                let key = &snapshot[0].idempotency_key;
                feedback
                    .acknowledge_attempt(&cook_id, &snapshot, Some(attempt))
                    .unwrap();
                let record_terminal = || {
                    if let Some(status) = status {
                        agent_task_lifecycle::record_cook_terminal_result_with_reason_in_store(
                            &lifecycle,
                            attempt,
                            status,
                            i32::from(case != "published"),
                            Some(case),
                        )
                        .unwrap();
                    }
                };
                if case == "published" {
                    publish(attempt, "64b806b");
                }
                record_terminal();
                let returned = status.is_some() && case != "published";
                assert_eq!(
                    feedback.list(&cook_id).unwrap()[0].state,
                    if returned {
                        FeedbackState::Pending
                    } else {
                        FeedbackState::Consumed
                    },
                    "{case}"
                );
                if !returned {
                    continue;
                }
                assert!(matches!(feedback_delivery(&cook_id, key, &source).unwrap(),
                    FeedbackDelivery::Undelivered { run_id, diagnostic } if run_id == attempt && diagnostic.contains(case)));
                assert_eq!(
                    feedback.status_value(&cook_id).unwrap()["undelivered"][0]["run_id"],
                    attempt
                );
                assert!(matches!(
                    advance_feedback(feedback_work(&receipt)).unwrap(),
                    WorkJobStep::Complete(_)
                ));
                assert_eq!(load_recipe(&cook_id).unwrap().attempts.len(), 2);

                if case == "discarded without candidate" {
                    let successor = super::super::super::retry(attempt, Default::default())
                        .unwrap()
                        .record
                        .run_id;
                    let mut request = lifecycle
                        .read_controller_plan(&successor)
                        .unwrap()
                        .tasks
                        .remove(0);
                    let context = crate::agent_task_schedule::AgentTaskExecutionContext {
                        plan_id: "feedback".into(),
                        run_id: Some(successor.clone()),
                        attempt: 1,
                        cancellation: Default::default(),
                        lifecycle_store: Some(lifecycle.clone()),
                        provider_capacity_key: None,
                        cook_attempt_scratch: None,
                    };
                    let (_, _, prepared) =
                        crate::agent_task_feedback::prepare_request(&mut request, &context)
                            .unwrap()
                            .unwrap();
                    assert_eq!(request.inputs["homeboy"]["cook_feedback"][0]["text"], case);
                    feedback
                        .acknowledge_attempt(&cook_id, &prepared, Some(&successor))
                        .unwrap();
                    record_terminal();
                    let finding = &feedback.list(&cook_id).unwrap()[0];
                    assert_eq!(finding.state, FeedbackState::Consumed);
                    assert_eq!(
                        finding.consumed_by_attempt_id.as_deref(),
                        Some(successor.as_str())
                    );
                }
            }
        });
    }

    #[test]
    fn feedback_intent_is_acknowledged_by_registered_scheduler() {
        use crate::agent_task_service::cook_feedback_work::{
            register_cook_feedback_work, FEEDBACK_JOB_SUBMIT,
        };
        use homeboy_core::daemon::orchestration::drain_work_intents;

        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-feedback-drain";
            succeed(&cook(cook_id, 2));
            let receipt = super::super::super::submit_cook_feedback(
                super::super::super::CookFeedbackSubmission {
                    candidate: Some("reviewed".to_string()),
                    ..submission(cook_id, "Fix the review")
                },
            )
            .unwrap();
            let intent_id = receipt["recovery"]["intent_id"].as_str().unwrap();
            let store = test_lifecycle_store()
                .open_observation_initialized()
                .unwrap();
            let intent = store.work_intent_by_id(intent_id).unwrap().unwrap();
            assert_eq!(intent.kind, "cook-feedback-continuation");

            register_cook_feedback_work();
            FEEDBACK_JOB_SUBMIT.set(Some(|submission| {
                let request = &submission["request"];
                assert_eq!(request["work_type"], "cook-feedback-continuation");
                assert_eq!(request["request"]["cook_id"], "cook-feedback-drain");
                assert_eq!(
                    submission["idempotency_key"],
                    request["request"]["intent_id"]
                );
                Ok("feedback-job".to_string())
            }));
            let pass = drain_work_intents(store.database_path());
            FEEDBACK_JOB_SUBMIT.set(None);
            let pass = pass.unwrap();
            assert_eq!(pass["deferred"], serde_json::json!([]), "{pass}");
            assert_eq!(
                pass["scheduled"],
                serde_json::json!([{"scheduled": true, "job_id": "feedback-job"}])
            );
            assert!(store
                .next_pending_work_intent(i64::MAX as u64)
                .unwrap()
                .is_none());
        });
    }

    #[test]
    fn resending_feedback_leaves_it_pending_for_the_queued_rework() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-feedback-resend";
            let source = cook(cook_id, 2);
            succeed(&source);
            let send = || {
                super::super::super::submit_cook_feedback(
                    super::super::super::CookFeedbackSubmission {
                        candidate: Some("reviewed".to_string()),
                        ..submission(cook_id, "Fix the review")
                    },
                )
            };
            let rework = send().expect("feedback admits a rework");
            let resend = send().expect("pending replay returns its receipt");
            assert_eq!(resend["created"], false);
            assert_eq!(resend["recovery"], rework["recovery"]);
            let feedback = crate::agent_task_feedback::CookFeedbackStore::from_current_data_root()
                .unwrap()
                .list(cook_id)
                .unwrap();
            assert_eq!(
                feedback[0].state,
                crate::agent_task_feedback::FeedbackState::Pending,
                "rework {rework} resend {resend:?}"
            );
        });
    }

    #[test]
    fn default_candidate_is_the_published_head_not_a_superseded_attempt() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let _gh = open_pr_gh(home);
            let cook_id = "cook-19543-candidate";
            let first = cook(cook_id, 3);
            // Attempt 1 left a candidate that attempt 2 superseded.
            let mut superseded = promotion(&first);
            superseded
                .candidate
                .as_mut()
                .expect("fixture candidate")
                .candidate_sha = "183c791".to_string();
            test_lifecycle_store()
                .record_promotion(&first, serde_json::to_value(superseded).unwrap())
                .unwrap();
            succeed(&first);
            let published = earlier_rework(cook_id, &first);
            let root = promotion_worktree_path();
            let root = Path::new(&root);
            use homeboy_test_support::git::{output, run as git};
            git(root, &["init"]);
            git(root, &["config", "user.name", "Test"]);
            git(root, &["config", "user.email", "test@example.test"]);
            git(root, &["commit", "--allow-empty", "-m", "published"]);
            let head = output(root, &["rev-parse", "HEAD"]);
            publish(&published, &head);
            git(
                root,
                &["commit", "--allow-empty", "-m", "newer local commit"],
            );

            let result =
                super::super::super::submit_cook_feedback(submission(cook_id, "Rework the PR"))
                    .expect("feedback lands on the published Cook");

            assert_eq!(result["feedback"]["candidate_sha"], head);
            assert_ne!(dispatch_feedback(&result)["run_id"], published.as_str());
        });
    }

    #[test]
    fn review_feedback_after_green_ci_dispatches_a_rework() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let _gh = open_pr_gh(home);
            let cook_id = "cook-feedback-after-green-ci";
            let source = cook(cook_id, 1);
            publish(&source, "54b806b");
            // `--verify-ci` settled the published PR green before review.
            crate::agent_task_service::cook_ci::save(
                &CookRecipeStore::for_lifecycle_store(&test_lifecycle_store()),
                cook_id,
                &serde_json::json!({"cook_id": cook_id, "pr_url": PR, "status": "completed"}),
            )
            .unwrap();

            let result =
                super::super::super::submit_cook_feedback(submission(cook_id, "Fix the review"))
                    .expect("review feedback after green CI dispatches a rework");

            let recovery = dispatch_feedback(&result);
            let successor = recovery["run_id"].as_str().expect("continuation run ID");
            let recipe = load_recipe(cook_id).unwrap();
            assert_eq!(recipe.attempts.len(), 2);
            assert_eq!(recipe.attempts[1].run_id, successor);
        });
    }

    #[test]
    fn feedback_queues_and_replays_while_lab_attempt_is_live() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let _gh = open_pr_gh(home);
            let cook_id = "cook-19543-unconsumed";
            let source = cook(cook_id, 3);
            publish(&source, "54b806b");
            // A rework attempt already dispatched its provider, so it can
            // never read feedback submitted now.
            let live = earlier_rework(cook_id, &source);
            agent_task_lifecycle::rewrite_record_for_test(&live, |record| {
                record.set_state_for_test(RunExecutionState::Running);
                record.lifecycle.execution.state = record.state().into();
            })
            .unwrap();

            // GitHub is unavailable during submission; only the worker may
            // perform live PR admission, once the attempt has stopped.
            let _no_gh =
                homeboy_core::test_support::EnvVarGuard::set("PATH", home.path().join("empty-bin"));
            let send = || {
                super::super::super::submit_cook_feedback(submission(cook_id, "Late review"))
                    .expect("in-flight feedback is durably queued")
            };
            let started = std::time::Instant::now();
            let receipt = send();
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            let replay = send();
            assert_eq!(receipt["state"], "queued");
            assert_eq!(receipt["feedback_id"], receipt["idempotency_key"]);
            assert_eq!(
                receipt["next_action"],
                format!("homeboy agent-task status {cook_id} --watch")
            );
            assert_eq!(replay["created"], false);
            assert_eq!(receipt["feedback"], replay["feedback"]);
            assert_eq!(receipt["recovery"], replay["recovery"]);
            let WorkJobStep::Continue {
                checkpoint, wait, ..
            } = advance_feedback(feedback_work(&receipt)).unwrap()
            else {
                panic!("a live attempt must defer feedback admission");
            };
            let WorkJobStep::Continue {
                wait: next_wait, ..
            } = advance_feedback(checkpoint).unwrap()
            else {
                panic!("the live attempt still owns the Cook");
            };
            assert!(next_wait > wait);
            assert_eq!(load_recipe(cook_id).unwrap().attempts.len(), 2);

            drop(_no_gh);
            publish(&live, "98fd123");
            let successor = dispatch_feedback(&receipt)["run_id"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_ne!(successor, live);
            assert_eq!(load_recipe(cook_id).unwrap().attempts.len(), 3);
            let ledger =
                crate::agent_task_feedback::CookFeedbackStore::from_current_data_root().unwrap();
            let pending = ledger
                .list(cook_id)
                .unwrap()
                .into_iter()
                .filter(|item| item.idempotency_key == receipt["idempotency_key"].as_str().unwrap())
                .collect::<Vec<_>>();
            ledger
                .acknowledge_attempt(cook_id, &pending, Some(&successor))
                .unwrap();
            let consumed = send();
            assert_eq!(consumed["created"], false);
            assert_eq!(consumed["feedback_id"], receipt["feedback_id"]);
            assert_eq!(consumed["state"], "consumed");
            assert_eq!(consumed["run_id"], successor);
        });
    }

    #[test]
    fn feedback_queues_before_the_first_attempt_has_a_candidate() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-feedback-before-candidate";
            let run_id = cook(cook_id, 2);
            let result = super::super::super::submit_cook_feedback(submission(
                cook_id,
                "Please document the edge case",
            ))
            .unwrap();
            assert_eq!(result["state"], "queued");
            assert_eq!(
                result["feedback"]["candidate_sha"],
                format!("attempt:{run_id}")
            );
            assert!(matches!(
                advance_feedback(feedback_work(&result)).unwrap(),
                WorkJobStep::Continue { .. }
            ));
        });
    }

    #[test]
    fn exhausted_review_rework_refuses_with_the_pr_rework_command() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let _gh = open_pr_gh(home);
            let cook_id = "cook-19543-rework-exhausted";
            let source = cook(cook_id, 1);
            publish(&source, "54b806b");
            let rework = earlier_rework(cook_id, &source);
            agent_task_lifecycle::rewrite_record_for_test(&rework, |record| {
                record.set_state_for_test(RunExecutionState::Failed);
                record.lifecycle.execution.state = record.state().into();
            })
            .unwrap();

            let error =
                super::super::super::submit_cook_feedback(submission(cook_id, "Another review"))
                    .expect_err("the rework's own budget is spent");

            assert!(
                error
                    .message
                    .contains(&format!("homeboy agent-task cook --task-url {PR}")),
                "{error:?}"
            );
            // `cook --task-url <PR>` asks the same decision.
            let admission = super::super::super::published_feedback_admission(cook_id)
                .expect_err("the shared decision refuses too");
            assert_eq!(admission.message, error.message);
            let feedback = crate::agent_task_feedback::CookFeedbackStore::from_current_data_root()
                .unwrap()
                .list(cook_id)
                .unwrap();
            assert!(feedback
                .iter()
                .all(|item| item.state != crate::agent_task_feedback::FeedbackState::Pending));
        });
    }
}

/// #19592: a gated, passed candidate parked at `candidate_recoverable` after
/// its terminal continuation stopped on a Cook policy failure takes the
/// `publish` step. Status's recovery projection, the legal set and `recover`
/// agree; recovery never replays provider work with `retry`.
#[test]
fn gated_policy_failure_candidate_publishes_instead_of_retrying() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-19592";
        let run_id = "cook-19592-attempt-1";
        let target = tempfile::tempdir().expect("fixture target");
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        options.identity.initial_run_id = run_id.to_string();
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".to_string());
        persist_initial_recipe(&options).expect("persist recipe");
        agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(run_id))
            .expect("submit run");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("link recipe attempt");
        seed_substantive_candidate_aggregate(
            run_id,
            &options.identity.initial_plan,
            &target.path().join("candidate.patch"),
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        );
        let applied = promotion_with_existing_path(run_id, target.path());
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&applied).unwrap())
            .expect("record verified promotion");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.cook_delivery_for_test().write_outcome(Some(
                crate::agent_task_service::CookOutcome {
                    status: Some(CookStatus::PolicyFailure),
                    exit_code: Some(1),
                    stop_reason: None,
                    agent_blocked_next_action: None,
                },
            ));
            record.controller_record_for_test().failure = Some(crate::agent_task_lifecycle::CookControllerFailure::new(serde_json::json!({
                "code": "internal.unexpected",
                "message": "terminal Cook continuation exited with status 1: Cook policy_failure: candidaterecoverable",
                "phase": "terminal_continuation",
            })));
            record.set_state_for_test(
                homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
            );
        })
        .expect("park the gated candidate");

        let plan = crate::agent_task_service::plan_cook_recovery(cook_id).expect("plan");
        assert_eq!(plan.status, "policy_failure");
        assert_eq!(
            plan.step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );

        // The status projection reads the same planner: its step and legal set
        // name `recover`, never only `status, diagnose`.
        let store = test_lifecycle_store();
        let context = super::super::cook_promotion::cook_failure_context_with_probe_policy(
            &CookRecipeStore::for_lifecycle_store(&store),
            &store,
            cook_id,
            Some(run_id),
            &plan.status,
            false,
            None,
        )
        .expect("failure context");
        assert_eq!(context.recovery_step, Some(plan.step.clone()));
        let legal = context
            .legal_actions
            .iter()
            .map(|action| action.action.as_str())
            .collect::<Vec<_>>();
        assert_eq!(legal, ["status", "diagnose", "publish"]);
        assert!(
            context.legal_actions[2]
                .command
                .ends_with(&format!(" agent-task recover {cook_id}"))
                || context.legal_actions[2]
                    .command
                    .ends_with(&format!(" agent-task recover {run_id}")),
            "{}",
            context.legal_actions[2].command
        );
        assert_eq!(
            context.recovery_reason,
            "Legal recovery actions for this Cook state: status, diagnose, publish."
        );

        // `recover` pushes the candidate's destination branch and opens its
        // pull request; the performer panics on `retry`.
        let performer = CapturePublishRecoveryPerformer::new(applied);
        let (published, exit_code) = crate::agent_task_service::recover_cook(
            cook_id,
            crate::agent_task_service::CookRecoveryRequest::default(),
            &performer,
        )
        .expect("recover publishes the gated candidate");
        assert_eq!(exit_code, 0, "{:?}", published.failure);
        assert_eq!(
            published.step,
            crate::agent_task_service::CookRecoveryStep::Publish
        );
        assert!(
            performer.pushed.get(),
            "recover pushes the destination branch"
        );
        assert!(performer.created.get(), "recover opens the pull request");
    });
}

#[test]
fn status_and_recovery_repairs_moved_target_and_publishes_partial() {
    recover_recorded_target_move_conflict(TargetMoveFixture::Retained);
}

#[test]
fn cook_recovery_refuses_a_target_move_without_a_recorded_tip() {
    recover_recorded_target_move_conflict(TargetMoveFixture::TipNotRecorded);
}

#[test]
fn a_target_conflict_queues_its_repair_and_publishes() {
    recover_recorded_target_move_conflict(TargetMoveFixture::Automatic { max_attempts: 2 });
}

#[test]
fn workflow_driver_follows_the_queued_target_repair() {
    recover_recorded_target_move_conflict(TargetMoveFixture::Workflow);
}

#[test]
fn a_target_conflict_with_no_budget_left_ends_with_its_blocker() {
    recover_recorded_target_move_conflict(TargetMoveFixture::Automatic { max_attempts: 1 });
}

#[test]
fn recover_queues_a_target_repair_again_after_it_could_not_start() {
    recover_recorded_target_move_conflict(TargetMoveFixture::AutomaticRefused);
}

#[derive(Clone, Copy)]
enum TargetMoveFixture {
    Automatic { max_attempts: u32 },
    AutomaticRefused,
    Workflow,
    DestinationAdvanced,
    Retained,
    TipNotRecorded,
}

#[test]
fn recover_pins_a_clean_advanced_destination() {
    recover_recorded_target_move_conflict(TargetMoveFixture::DestinationAdvanced);
}

fn recover_recorded_target_move_conflict(fixture: TargetMoveFixture) {
    // This fixture drives both the feedback worker and Cook advancement in
    // process, where the debug build can exceed the test harness stack.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || drive_target_move_fixture(fixture))
        .unwrap()
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

fn drive_target_move_fixture(fixture: TargetMoveFixture) {
    use crate::agent_task_feedback::CookFeedbackStore;
    use crate::agent_task_finalization::{PublicationTarget, PublicationTargetKind, TargetMove};
    use crate::agent_task_service::CookRecoveryStep;

    const REMAINING: &str = "Six remaining files need migration.";
    struct RepairExecutor(String, Arc<AtomicUsize>, bool);
    impl AgentTaskExecutorAdapter for RepairExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            context: crate::agent_task_schedule::AgentTaskExecutionContext,
        ) -> crate::agent_task::AgentTaskOutcome {
            let root = request.workspace.root.as_deref().unwrap();
            assert_eq!(
                homeboy_test_support::git::output(root, &["rev-parse", "HEAD"]),
                self.0
            );
            assert!(!self.2 || request.instructions.contains("conflict.txt"));
            assert!(request.instructions.contains(&self.0));
            std::fs::write(
                std::path::Path::new(root).join("conflict.txt"),
                "repaired\n",
            )
            .unwrap();
            self.1.fetch_add(1, Ordering::SeqCst);
            let mut outcome = ImmediateSuccessExecutor.execute(request, context);
            outcome.outputs = serde_json::json!({"review_form": test_review_form()});
            outcome
        }
    }

    homeboy_core::test_support::with_isolated_home(|_| {
        let repo = tempfile::tempdir().unwrap();
        let git = homeboy_test_support::git::GitFixture::new(repo.path());
        let run_git = |args: &[&str]| homeboy_test_support::git::output(repo.path(), args);
        git.run(&["init", "--initial-branch=main"]);
        run_git(&["config", "user.name", "Fixture"]);
        run_git(&["config", "user.email", "fixture@example.com"]);
        std::fs::write(repo.path().join("conflict.txt"), "old\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "base"]);
        let base = run_git(&["rev-parse", "HEAD"]);
        std::fs::write(repo.path().join("conflict.txt"), "candidate\n").unwrap();
        run_git(&["commit", "-am", "candidate"]);
        let candidate = run_git(&["rev-parse", "HEAD"]);
        let tree = run_git(&["rev-parse", "HEAD^{tree}"]);
        run_git(&["checkout", "--detach", &base]);
        std::fs::write(repo.path().join("conflict.txt"), "upstream\n").unwrap();
        run_git(&["commit", "-am", "advance target"]);
        let tip = run_git(&["rev-parse", "HEAD"]);
        run_git(&["branch", "-f", "main", &tip]);
        run_git(&["remote", "add", "origin", "."]);
        let destination = repo.path().join("destination");
        run_git(&[
            "worktree",
            "add",
            "-b",
            "cook",
            destination.to_str().unwrap(),
            &candidate,
        ]);

        let cook_id = "cook-target-conflict";
        let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
        let automatic = matches!(
            fixture,
            TargetMoveFixture::Automatic { .. } | TargetMoveFixture::AutomaticRefused
        );
        options.retry_policy.max_attempts = match fixture {
            TargetMoveFixture::Automatic { max_attempts } => max_attempts,
            _ => 2,
        };
        let workflow = matches!(fixture, TargetMoveFixture::Workflow);
        if automatic || workflow {
            options.finalization.no_finalize = false;
        }
        options.workspace.task_base_sha = Some(base.clone());
        options.workspace.source_worktree_path = Some(destination.clone());
        options.workspace.to_worktree = destination.display().to_string();
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(options.workspace.to_worktree.clone());
        options.gates.verify.push("test -f conflict.txt".into());
        options.workspace.source_refs = vec!["https://github.com/o/tracker/issues/1".into()];
        options.identity.initial_plan.tasks[0].executor.model = Some("fixture-model".into());
        let run_id = &options.identity.initial_run_id;
        persist_initial_recipe(&options).unwrap();
        super::super::materialize_initial_cook_attempt(&options).unwrap();
        let store = test_lifecycle_store();
        let retained = matches!(fixture, TargetMoveFixture::Retained);
        let partial = || super::super::CookRecoveryRequest {
            publish: super::super::CookPublishRequest {
                partial: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut promotion = promotion_with_existing_path(run_id, &destination);
        promotion
            .verified_base
            .as_mut()
            .unwrap()
            .sha
            .clone_from(&base);
        promotion.changed_files = vec!["conflict.txt".into()];
        promotion.candidate = Some(crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: base,
            candidate_sha: candidate.clone(),
            tree_sha: tree,
        });
        let mut aggregate = review_form_aggregate(&options.identity.initial_plan);
        aggregate.outcomes[0].candidate = promotion.candidate.clone();
        if retained {
            aggregate.outcomes[0].outputs["review_form"]["completion"] = Value::from("incomplete");
            aggregate.outcomes[0].outputs["review_form"]["incomplete_reason"] =
                Value::from(REMAINING);
        }
        store
            .record_run_aggregate(run_id, &options.identity.initial_plan, &aggregate)
            .unwrap();
        agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(&promotion).unwrap())
            .unwrap();
        if workflow {
            let recipes = CookRecipeStore::for_lifecycle_store(&store);
            let executed = Arc::new(AtomicUsize::new(0));
            let executor: SharedAgentTaskExecutor =
                Arc::new(RepairExecutor(tip.clone(), executed.clone(), true));
            let finalize = |store: &AgentTaskLifecycleStore,
                            options: &CookRequest,
                            id: &str,
                            promotion: &AgentTaskPromotionReport| {
                let mut backend = CaptureBackend {
                    live_base: Some(tip.clone()),
                    synthetic_gate_proof: Some(promotion.clone()),
                    committed_sha: promotion
                        .candidate
                        .as_ref()
                        .map(|c| c.candidate_sha.clone()),
                    ..Default::default()
                };
                publish_cook_candidate(
                    id,
                    CookPublication::Automatic(options, promotion),
                    &mut backend,
                    test_publication_stores(&recipes, store),
                )
            };
            let runtime = || {
                CookRuntime::with_finalizer(
                    executor.clone(),
                    &recipes,
                    &store,
                    finalize,
                    &noop_cook_progress_observer,
                )
            };
            let passes = std::cell::Cell::new(0);
            let result = CookService::run_with_wait(
                options.clone(),
                runtime().as_workflow_step(Some("target-repair".into())),
                || {
                    passes.set(passes.get() + 1);
                    match passes.get() {
                        1 => {
                            let record = store.read_record(run_id).unwrap();
                            assert!(super::super::target_repair_queued(&store, &record).unwrap());
                        }
                        2 => {
                            assert_eq!(recipes.load_recipe(cook_id).unwrap().attempts.len(), 1);
                            let findings = CookFeedbackStore::new(store.data_root())
                                .list(cook_id)
                                .unwrap();
                            assert_eq!(findings.len(), 1);
                            let id = super::super::cook_feedback_work::feedback_intent_id(
                                &findings[0],
                                None,
                            );
                            let receipt =
                                published_review_feedback::dispatch_feedback(&serde_json::json!({
                                    "recovery": {"intent_id": id},
                                }));
                            assert_eq!(receipt["step"]["kind"], "retry", "{receipt}");
                            assert_eq!(
                                store.read_cook_index(cook_id).unwrap().latest_run_id,
                                receipt["run_id"].as_str().unwrap()
                            );
                        }
                        3 => {
                            // The workflow must leave the queued attempt to its exact child.
                            let successor = store.read_cook_index(cook_id).unwrap().latest_run_id;
                            let intent = current_intent(&store, &successor);
                            agent_task_lifecycle::claim_exact_execution_intent_in_store(
                                &store,
                                &intent,
                                |_, _| Ok(()),
                            )
                            .unwrap()
                            .expect("workflow left the successor queued");
                            let result = CookService::advance(
                                cook_id,
                                &successor,
                                &|_| {
                                    Ok(Some(Arc::new(ExactRetryFixtureDispatcher(
                                        executor.clone(),
                                    ))))
                                },
                                runtime(),
                            )
                            .unwrap();
                            assert_eq!(
                                result.value.status,
                                CookStatus::DraftPublished,
                                "{result:?}"
                            );
                        }
                        _ => panic!("workflow did not observe the repair outcome"),
                    }
                },
            )
            .unwrap();
            let recipe = recipes.load_recipe(cook_id).unwrap();
            assert_eq!(recipe.attempts.len(), 2);
            let successor = &recipe.attempts[1];
            assert_eq!(
                successor.lineage,
                Some(super::super::cook_lineage::CookAttemptLineage::retry(
                    run_id
                ))
            );
            assert_eq!(executed.load(Ordering::SeqCst), 1);
            assert_eq!(
                result.value.latest_run_id.as_deref(),
                Some(successor.run_id.as_str())
            );
            assert_eq!(
                result.value.status,
                CookStatus::DraftPublished,
                "{result:?}"
            );
            assert_eq!(result.exit_code, 0);
            return;
        }
        let receipt = if automatic {
            let recipes = CookRecipeStore::for_lifecycle_store(&store);
            let mut backend = CaptureBackend {
                live_base: Some(tip.clone()),
                synthetic_gate_proof: Some(promotion.clone()),
                committed_sha: Some(candidate.clone()),
                ..Default::default()
            };
            let mut effects = CookSideEffects::new(|_, options, run_id, promotion| {
                publish_cook_candidate(
                    run_id,
                    CookPublication::Automatic(options, promotion),
                    &mut backend,
                    test_publication_stores(&recipes, &store),
                )
            });
            let mut attempts = Vec::new();
            let mut delivery = super::super::cook_delivery::CookDeliveryContext {
                store: &recipes,
                lifecycle_store: &store,
                options: &options,
                side_effects: &mut effects,
                observer: None,
                cook_id,
                run_id,
                attempt: 1,
                attempts: &mut attempts,
            };
            let result =
                super::super::cook_delivery::ensure_published(&mut delivery, promotion.clone())
                    .unwrap();
            let observation = store.open_observation_initialized().unwrap();
            let queued = || {
                observation
                    .next_pending_work_intent(i64::MAX as u64)
                    .unwrap()
            };
            let record = store.read_record(run_id).unwrap();
            let blocker = super::super::cook_recovery::recorded_delivery_blocker(&record).unwrap();
            assert_eq!(blocker.code.as_str(), "base_conflict");
            assert_eq!(blocker.target_move.unwrap().tip, tip);
            assert!(blocker
                .message
                .contains(&format!("homeboy agent-task recover {run_id}")));
            if options.retry_policy.max_attempts == 1 {
                assert_eq!(result.exit_code, 1);
                assert_eq!(result.value.status, CookStatus::Blocked);
                assert!(result.value.disposition.is_terminal());
                assert!(queued().is_none());
                assert!(CookFeedbackStore::new(store.data_root())
                    .list(cook_id)
                    .unwrap()
                    .is_empty());
                return;
            }
            assert_eq!(result.exit_code, 0);
            assert_eq!(result.value.status, CookStatus::InFlight);
            assert!(!result.value.disposition.is_terminal());
            let intent = queued().expect("repair must be durably queued");
            // Reopen the stores and record the verdict again before the worker runs.
            let recipes = CookRecipeStore::from_current_data_root().unwrap();
            delivery.store = &recipes;
            let replay = CookService::run(
                options.clone(),
                CookRuntime::production(Arc::new(UnusedExecutor), &recipes, &store),
            )
            .unwrap();
            assert_eq!(replay.value.status, CookStatus::InFlight);
            assert_eq!(queued().unwrap().id, intent.id);
            super::super::finish_cook_terminal(&store, cook_id).unwrap();
            let status = crate::orchestration::run_from_current_environment(cook_id).unwrap();
            assert!(!status.state.is_terminal(), "{status:?}");
            assert!(status.blocker.is_none());
            if matches!(fixture, TargetMoveFixture::AutomaticRefused) {
                let feedback = CookFeedbackStore::new(store.data_root());
                let mut intents = vec![intent.id];
                for _ in 0..2 {
                    let finding = feedback.list(cook_id).unwrap().pop().unwrap();
                    feedback
                        .record_continuation_refusal(
                            cook_id,
                            &finding.idempotency_key,
                            run_id,
                            "runner unavailable",
                        )
                        .unwrap();
                    // Delivery does not repeat a refused repair by itself.
                    let blocked = super::super::cook_delivery::ensure_published(
                        &mut delivery,
                        promotion.clone(),
                    )
                    .unwrap();
                    assert_eq!(blocked.value.status, CookStatus::Blocked);
                    let (report, code) = super::super::recover_cook(
                        run_id,
                        Default::default(),
                        &crate::recovery_action::ControlPlaneRecoveryPerformer,
                    )
                    .unwrap();
                    assert_eq!(code, 0, "{:?}", report.failure);
                    assert_eq!(report.status, "queued");
                    let id = report.result.unwrap()["recovery"]["intent_id"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    assert!(!intents.contains(&id), "{id} was already refused");
                    intents.push(id);
                    let record = store.read_record(run_id).unwrap();
                    assert!(super::super::target_repair_queued(&store, &record).unwrap());
                }
                return;
            }
            serde_json::json!({"recovery": {"intent_id": intent.id}})
        } else {
            if retained {
                agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                    record.set_state_for_test(RunExecutionState::CandidateRecoverable);
                })
                .unwrap();
                let mut performer = CapturePublishRecoveryPerformer::new(promotion);
                performer.live_base = Some(tip.clone());
                let (report, exit) =
                    super::super::recover_cook(cook_id, partial(), &performer).unwrap();
                assert_eq!(exit, 1, "{report:?}");
                let failure = report.failure.unwrap();
                assert_eq!(
                    failure["details"]["target_move"]["cause"], "target_move.conflict",
                    "{failure}"
                );
                assert_eq!(
                    failure["details"]["next_command"],
                    format!("homeboy agent-task recover {run_id}")
                );
                assert!(!performer.pushed.get());
            } else if matches!(fixture, TargetMoveFixture::DestinationAdvanced) {
                let git_destination =
                    |args: &[&str]| homeboy_test_support::git::output(&destination, args);
                git_destination(&["reset", "--hard", &tip]);
                let mut error =
                    Error::invalid_argument("promotion.candidate.base_sha", "base mismatch");
                error.details["expected"] = serde_json::json!(options.workspace.task_base_sha);
                error.details["actual"] = serde_json::json!(tip);
                error.details["destination"] = serde_json::json!(destination);
                std::fs::write(destination.join("dirty.txt"), "keep me").unwrap();
                super::super::cook_attempt_workspace::record_moved_destination(
                    &store, &options, run_id, &error,
                )
                .unwrap();
                assert!(super::super::cook_recovery::recorded_delivery_blocker(
                    &store.read_record(run_id).unwrap()
                )
                .is_none());
                std::fs::remove_file(destination.join("dirty.txt")).unwrap();
                super::super::cook_attempt_workspace::record_moved_destination(
                    &store, &options, run_id, &error,
                )
                .unwrap();
                assert_eq!(git_destination(&["rev-parse", "HEAD"]), tip);
            } else {
                let error = TargetMove::Conflict {
                    tip: tip.clone(),
                    paths: vec!["conflict.txt".into()],
                }
                .refusal(
                    &PublicationTarget {
                        kind: PublicationTargetKind::BaseBranch,
                        branch: "main".into(),
                        live_sha: Some(tip.clone()),
                        behind_by: Some(1),
                        ahead: Some(0),
                    },
                    &candidate,
                    run_id,
                )
                .unwrap();
                let mut blocker =
                    super::super::CookDeliveryBlocker::from_target_move(&error).unwrap();
                blocker.target_move = None;
                store.record_cook_delivery_blocker(run_id, blocker).unwrap();
            }
            let (report, code) = super::super::recover_cook(
                run_id,
                Default::default(),
                &crate::recovery_action::ControlPlaneRecoveryPerformer,
            )
            .unwrap();
            assert_eq!(report.step, CookRecoveryStep::RepairTarget);
            if matches!(fixture, TargetMoveFixture::TipNotRecorded) {
                let failure = report.failure.unwrap().to_string();
                assert_eq!(code, 1, "{failure}");
                assert!(failure.contains("records no target tip"), "{failure}");
                assert!(
                    failure.contains(&format!("agent-task recover {cook_id} --replace")),
                    "{failure}"
                );
                assert!(CookFeedbackStore::new(store.data_root())
                    .list(cook_id)
                    .unwrap()
                    .is_empty());
                let recipe = super::super::load_recipe(cook_id).unwrap();
                assert_eq!(recipe.attempts.len(), 1);
                return;
            }
            assert_eq!(code, 0, "{:?}", report.failure);
            assert_eq!(report.status, "queued");
            report.result.unwrap()
        };
        let findings = CookFeedbackStore::new(store.data_root())
            .list(cook_id)
            .unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].candidate_sha, candidate);
        assert!(
            matches!(fixture, TargetMoveFixture::DestinationAdvanced)
                || findings[0].text.contains("conflict.txt")
        );
        let branch = if matches!(fixture, TargetMoveFixture::DestinationAdvanced) {
            "cook"
        } else {
            "main"
        };
        assert!(findings[0]
            .text
            .contains(&format!("Target `{branch}` at {tip}")));

        assert_eq!(
            super::super::load_recipe(cook_id).unwrap().attempts.len(),
            1
        );
        published_review_feedback::dispatch_feedback(&receipt);
        let recipe = super::super::load_recipe(cook_id).unwrap();
        let successor = &recipe.attempts[1];
        assert_eq!(
            successor.plan.tasks[0].inputs["cook_loop"]["source_run_id"],
            *run_id
        );
        let successor_record = store.read_record(&successor.run_id).unwrap();
        assert_eq!(successor_record.state(), RunExecutionState::Queued);
        let pin = successor_record
            .delivery_repair_base()
            .expect("reserved repair base");
        assert_eq!(pin.sha, tip);
        assert_eq!(
            pin.branch,
            if matches!(fixture, TargetMoveFixture::DestinationAdvanced) {
                "cook"
            } else {
                "main"
            }
        );
        assert_eq!(successor.plan.delivery_repair_base.as_ref(), Some(pin));
        assert!(store
            .read_record(run_id)
            .unwrap()
            .delivery_repair_base()
            .is_none());
        let executed = Arc::new(AtomicUsize::new(0));
        let executor: SharedAgentTaskExecutor = Arc::new(RepairExecutor(
            tip.clone(),
            Arc::clone(&executed),
            !matches!(fixture, TargetMoveFixture::DestinationAdvanced),
        ));
        let exit = if automatic {
            let recipes = CookRecipeStore::for_lifecycle_store(&store);
            let mut backend = CaptureBackend {
                live_base: Some(tip.clone()),
                ..Default::default()
            };
            let runtime = CookRuntime::with_finalizer(
                executor.clone(),
                &recipes,
                &store,
                |store, options, run_id, promotion| {
                    backend.synthetic_gate_proof = Some(promotion.clone());
                    backend.committed_sha = promotion
                        .candidate
                        .as_ref()
                        .map(|candidate| candidate.candidate_sha.clone());
                    publish_cook_candidate(
                        run_id,
                        CookPublication::Automatic(options, promotion),
                        &mut backend,
                        test_publication_stores(&recipes, store),
                    )
                },
                &noop_cook_progress_observer,
            );
            let intent = current_intent(&store, &successor.run_id);
            if let super::super::ExecutionStepMode::QueuedRun {
                retry_preparation: Some(preparation),
            } = &intent.mode
            {
                super::super::execution::prepare_reserved_cook_retry(
                    &store,
                    &successor.run_id,
                    preparation,
                )
                .unwrap();
            }
            agent_task_lifecycle::claim_exact_execution_intent_in_store(&store, &intent, |_, _| {
                Ok(())
            })
            .unwrap()
            .unwrap();
            let result = CookService::advance(
                cook_id,
                &successor.run_id,
                &|_| {
                    Ok(Some(Arc::new(ExactRetryFixtureDispatcher(
                        executor.clone(),
                    ))))
                },
                runtime,
            )
            .unwrap();
            assert_eq!(
                result.value.status,
                CookStatus::DraftPublished,
                "{:?}",
                result.value.stop_reason
            );
            assert!(backend.pushed && backend.created);
            result.exit_code
        } else {
            execute_reserved_retry_fixture(&successor.run_id, executor)
        };
        assert_eq!(
            exit,
            i32::from(retained),
            "{:?}",
            store
                .read_record(&successor.run_id)
                .unwrap()
                .controller_failure()
        );
        assert_eq!(
            executed.load(Ordering::SeqCst),
            1,
            "{:?}",
            store
                .read_record(&successor.run_id)
                .unwrap()
                .controller_failure()
        );
        assert_eq!(
            recipe.finalization["task_base_sha"],
            options.workspace.task_base_sha.as_deref().unwrap()
        );
        assert_eq!(
            super::super::cook_recipe::reconstruct_options_without_dispatcher(&recipe)
                .unwrap()
                .gates
                .verify,
            options.gates.verify
        );
        let repaired = super::super::persisted_promotion_for_attempt(&successor.run_id)
            .unwrap()
            .unwrap();
        assert!(repaired.applied_with_passing_verdict());
        let candidate = repaired.candidate.as_ref().unwrap();
        assert_eq!(candidate.base_sha, tip);
        if !retained && !automatic {
            // --no-finalize delivers the complete repair to the local branch.
            for reference in ["HEAD", "refs/heads/cook"] {
                assert_eq!(
                    homeboy_test_support::git::output(&destination, &["rev-parse", reference]),
                    candidate.candidate_sha
                );
            }
        }
        // The fixture runs the detached controller in this process, so
        // release its runner ownership to model that controller exiting.
        agent_task_lifecycle::rewrite_record_for_test(&successor.run_id, |record| {
            record.release_run_owner(
                &agent_task_lifecycle::SealedWrite::for_test(),
                agent_task_lifecycle::RunOwnerRole::Runner,
            );
        })
        .unwrap();
        if automatic {
            return;
        }
        let mut performer = CapturePublishRecoveryPerformer::new(repaired);
        performer.live_base = Some(tip);
        let request = if !retained {
            super::super::CookRecoveryRequest {
                publish: super::super::CookPublishRequest {
                    publish: true,
                    ..Default::default()
                },
                ..Default::default()
            }
        } else {
            partial()
        };
        let (report, exit) = super::super::recover_cook(cook_id, request, &performer).unwrap();
        assert_eq!(report.run_id, successor.run_id);
        assert_eq!(exit, 0, "{:?}", report.failure);
        assert!(performer.created.get());
        if retained {
            assert_eq!(report.result.unwrap()["status"], "succeeded_partial");
            assert!(performer.body.borrow().contains(REMAINING));
        }
    });
}

#[test]
fn gated_candidate_feedback_recovery_reserves_a_revision_or_names_the_handoff() {
    use crate::agent_task_feedback::{CookFeedbackStore, FeedbackState};
    use crate::agent_task_service::CookRecoveryStep;
    use homeboy_control_plane_contract::{ControlPlaneAction, ControlPlaneActionAvailability};
    const PR: &str = "https://github.com/example/project/pull/42";

    for max_attempts in [1, 2] {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-green-feedback";
            let target = tempfile::tempdir().unwrap();
            let mut options =
                batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
            options.retry_policy.max_attempts = max_attempts;
            options.identity.initial_plan.tasks[0].workspace.task_url = Some(PR.into());
            let run_id = options.identity.initial_run_id.as_str();
            persist_initial_recipe(&options).unwrap();
            super::super::materialize_initial_cook_attempt(&options).unwrap();
            let store = test_lifecycle_store();
            let feedback = CookFeedbackStore::new(store.data_root());
            let submit = |key, text| {
                feedback
                    .submit(cook_id, "reviewed", "operator", "review", text, key)
                    .unwrap()
            };
            submit("early", "Include an example");
            let mut dispatch_plan = options.identity.initial_plan.clone();
            let (_, snapshot) = crate::agent_task_feedback::hand_off_for_detached_dispatch(
                &mut dispatch_plan,
                &store,
                cook_id,
            )
            .unwrap();
            feedback
                .acknowledge_attempt(cook_id, &snapshot, Some(run_id))
                .unwrap();
            assert_eq!(
                feedback.list(cook_id).unwrap()[0]
                    .consumed_by_attempt_id
                    .as_deref(),
                Some(run_id)
            );
            assert!(feedback.list(cook_id).unwrap()[0].consumed_at.is_some());

            seed_substantive_candidate_aggregate(
                run_id,
                &options.identity.initial_plan,
                &target.path().join("candidate.patch"),
                "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
            );
            let applied = promotion_with_existing_path(run_id, target.path());
            agent_task_lifecycle::record_promotion(run_id, serde_json::to_value(applied).unwrap())
                .unwrap();
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.set_state_for_test(
                    homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
                );
            })
            .unwrap();
            assert_eq!(
                super::super::plan_cook_recovery(cook_id).unwrap().step,
                CookRecoveryStep::Publish
            );

            submit("late", "Cover the other case too");
            let late = &feedback.list(cook_id).unwrap()[1];
            assert_eq!(late.state, FeedbackState::Pending);
            assert!(late.consumed_at.is_none() && late.consumed_by_attempt_id.is_none());
            let plan = super::super::plan_cook_recovery(cook_id).unwrap();
            let context = super::super::cook_promotion::cook_failure_context_with_probe_policy(
                &CookRecipeStore::for_lifecycle_store(&store),
                &store,
                cook_id,
                Some(run_id),
                &plan.status,
                false,
                None,
            )
            .unwrap();
            assert_eq!(context.recovery_step.as_ref(), Some(&plan.step));
            if max_attempts == 1 {
                let CookRecoveryStep::FeedbackHandoff { command } = plan.step else {
                    panic!("{:?}", plan.step)
                };
                assert!(command.contains(&format!("cook --task-url {PR}")));
                assert!(context
                    .legal_actions
                    .iter()
                    .any(|action| action.command == command));

                // The operator vouches that the green candidate already
                // covers the finding: it publishes instead of being recooked.
                let candidate = super::super::cook_feedback::delivery_candidate(
                    &store.read_record(run_id).unwrap(),
                )
                .expect("retained candidate");
                let resolve = |candidate: &str| {
                    super::super::resolve_cook_feedback(cook_id, "late", candidate, "operator")
                };
                assert!(resolve("0000000").is_err(), "another commit is refused");
                assert_eq!(
                    feedback.list(cook_id).unwrap()[1].state,
                    FeedbackState::Pending
                );
                let receipt = resolve(&candidate).unwrap();
                assert_eq!(receipt["state"], "superseded", "{receipt}");
                assert_eq!(resolve(&candidate).unwrap(), receipt);
                assert_eq!(
                    super::super::plan_cook_recovery(cook_id).unwrap().step,
                    CookRecoveryStep::Publish
                );
                return;
            }

            assert!(matches!(plan.step, CookRecoveryStep::Retry { .. }));
            assert!(context
                .legal_actions
                .iter()
                .any(|action| action.command.contains("agent-task recover ")));
            let status = super::super::control_plane_run(run_id).unwrap();
            assert!(status
                .action_eligibility
                .unwrap()
                .actions
                .iter()
                .any(|action| action.action == ControlPlaneAction::Recover
                    && action.availability == ControlPlaneActionAvailability::Available));
            let (report, code) = super::super::recover_cook(
                cook_id,
                Default::default(),
                &crate::recovery_action::ControlPlaneRecoveryPerformer,
            )
            .unwrap();
            assert_eq!(code, 0, "{:?}", report.failure);
            let recipe = super::super::load_recipe(cook_id).unwrap();
            assert_eq!(recipe.attempts.len(), 2);
            assert_ne!(recipe.attempts[1].run_id, run_id);
            assert_eq!(
                recipe.attempts[1].plan.tasks[0].inputs["cook_loop"]["operator_feedback"],
                true
            );
        });
    }
}
