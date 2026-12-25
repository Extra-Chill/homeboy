//! Tests for agent_task_lifecycle (extracted from mod.rs to keep mod.rs under structural thresholds).
#![cfg(test)]

use super::*;
use crate::agent_task::{
    AgentTaskArtifact, AgentTaskExecutor, AgentTaskLimits, AgentTaskPolicy, AgentTaskRequest,
    AgentTaskWorkspace, AGENT_TASK_REQUEST_SCHEMA,
};
use crate::agent_task_scheduler::{
    AgentTaskAggregate, AgentTaskAggregateTotals, AGENT_TASK_AGGREGATE_SCHEMA,
};
use homeboy_core::api_jobs::{JobEventKind, RemoteRunnerJobRequest};
use homeboy_core::test_support::with_isolated_home;
use sha2::{Digest, Sha256};
use std::sync::Once;

/// Register the runner-continuation provider reset as a hermetic-home cache-reset
/// hook exactly once. Every `with_isolated_home` setup then clears any provider a
/// previous test left registered, so the process-global slot cannot leak across
/// tests and make results order-dependent (#8964).
pub(crate) fn ensure_runner_continuation_provider_reset_hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        homeboy_core::test_support::register_test_cache_reset_hook(
            clear_runner_continuation_provider_for_test,
        );
    });
}

#[cfg(unix)]
pub(super) fn fake_controller_artifact(
    path: &std::path::Path,
    identity: &str,
    marker: &str,
) -> String {
    let identity = serde_json::to_string(identity).expect("serialize fake controller identity");
    homeboy_test_support::write_executable(path, format!(
            "#!/bin/sh\n# {marker}\nif [ \"$1\" = self ] && [ \"$2\" = identity ]; then\n  printf '%s\\n' '{{\"data\":{{\"display\":{identity}}}}}'\n  exit 0\nfi\nif [ \"$1\" = self ] && [ \"$2\" = status ]; then\n  printf '%s\\n' '{{\"data\":{{\"active_build_identity\":{{\"display\":{identity}}}}}}}'\n  exit 0\nfi\nexit 1\n"
        ), 0o700)
    .expect("write fake controller artifact");

    format!(
        "{:x}",
        Sha256::digest(std::fs::read(path).expect("read fake controller artifact"))
    )
}

/// Runner API submission fixture for an accepted runner job.
pub(crate) fn runner_api_submission(
    request: RemoteRunnerJobRequest,
) -> homeboy_runner_contract::RunnerApiSubmitRequest {
    request.into_runner_api_fixture()
}

pub(crate) fn replay_request(
    run_id: &str,
    command: &[String],
) -> homeboy_runner_contract::RunnerApiSubmitRequest {
    runner_api_submission(RemoteRunnerJobRequest {
        runner_id: "homeboy-lab".to_string(),
        project_id: None,
        operation: "runner.exec".to_string(),
        command: command.to_vec(),
        cwd: Some("/runner/workspace/homeboy".to_string()),
        env: Default::default(),
        extension_env_providers: Vec::new(),
        secret_env_names: Vec::new(),
        secret_env_plan: Default::default(),
        env_materialization: None,
        capture_patch: false,
        source_snapshot: None,
        path_materialization_plan: None,
        require_paths: Vec::new(),
        lab_runner_workload: None,
        lifecycle: None,
        workspace_claim_binding: None,
        workspace_owner_lease: None,
        metadata: Some(json!({
            "submission_key": format!("agent-task:v1:homeboy-lab:{run_id}"),
            "durable_run_id": run_id,
        })),
    })
}

/// A runner-continuation provider that reports a runner as connected and present
/// without a backing job store. Detached-handoff tests use this so a freshly
/// recorded running record reconciles against a connected runner rather than the
/// no-op default (which reports every runner disconnected and flags the record
/// `stale_running`), independent of any real runner subsystem (#8964).
#[derive(Clone)]
pub(crate) struct ConnectedRunnerProvider;

impl RunnerContinuationProvider for ConnectedRunnerProvider {
    fn runner_job_log_snapshot(
        &self,
        _runner_id: &str,
        _job_id: &str,
    ) -> Result<homeboy_core::api_jobs::RunnerJobLogSnapshot> {
        // No live snapshot; `reconcile_runner_job_state_in_store` treats an
        // error from a connected runner as "no new progress" and leaves the
        // record running.
        Err(Error::internal_unexpected(
            "no runner job log snapshot in test",
        ))
    }

    fn is_runner_connected(&self, _runner_id: &str) -> bool {
        true
    }

    fn runner_authority(&self, _runner_id: &str) -> RunnerAuthority {
        RunnerAuthority::Configured
    }

    fn run_continuation_exec(
        &self,
        _runner_id: &str,
        _cwd: &str,
        _command: &[String],
        _run_id: &str,
    ) -> Result<i32> {
        Err(Error::internal_unexpected(
            "no runner continuation exec in test",
        ))
    }
}

/// The submission a rooted Lab-offload test hands to the
/// `*_with_submission_in_store` entry points.
///
/// Every Lab offload entry point reads its record first and submits only on the
/// fall-through, and that fall-through is the one reach a rooted Lab offload
/// function still makes past its lifecycle store: the default
/// `admitted_lab_offload_submission` calls `submit_plan_in_store`, which admits
/// through `homeboy_core::controller_runtime`, whose FIFO admission queue and
/// content-addressed pin store hang off `paths::controller_runtimes_store()` and
/// are machine-global on purpose (#7505, #12608). A test that no longer mutates
/// HOME would therefore enqueue against the *real operator* runtime store and
/// block on its cross-process lock. Naming the submission keeps the whole
/// operation inside the injected store and reaches nothing process-global at
/// all. This is the same stub admission every other rooted test in this crate
/// passes to `submit_plan_with_runtime_admission`.
///
/// The consequence to keep in mind when choosing what to migrate: the durable
/// run this creates carries `{}` for its controller-runtime pin rather than a
/// real admission, so a test that asserts on controller-runtime provenance
/// stays on `with_isolated_home`.
///
/// This lives here rather than beside its first caller because more than one
/// partition of these tests now needs it (#7505).
pub(super) fn stub_lab_offload_submission(
    lifecycle_store: &AgentTaskLifecycleStore,
    plan: &AgentTaskPlan,
    run_id: &str,
) -> Result<AgentTaskRunRecord> {
    lifecycle_store.submit_plan_with_runtime_admission(plan, run_id, |_| Ok(json!({})))
}

pub(super) fn outcome_with_refs(
    task_id: &str,
    artifacts: Vec<AgentTaskArtifact>,
    evidence_refs: Vec<AgentTaskEvidenceRef>,
) -> AgentTaskOutcome {
    AgentTaskOutcome {
        task_id: task_id.to_string(),
        status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
        summary: Some("ok".to_string()),
        artifacts,
        evidence_refs,
        ..Default::default()
    }
}

pub(super) fn artifact_ref_artifact(
    id: &str,
    kind: &str,
    url: Option<&str>,
    path: Option<&str>,
) -> AgentTaskArtifact {
    AgentTaskArtifact {
        schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
        id: id.to_string(),
        kind: kind.to_string(),
        name: Some(format!("{kind} artifact")),
        label: None,
        role: None,
        semantic_key: None,
        path: path.map(str::to_string),
        url: url.map(str::to_string),
        mime: None,
        size_bytes: None,
        sha256: None,
        metadata: Value::Null,
    }
}

pub(super) fn test_plan() -> AgentTaskPlan {
    AgentTaskPlan::new(
        "plan-a",
        vec![AgentTaskRequest {
            schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: "task-a".to_string(),
            group_key: None,
            parent_plan_id: None,
            executor: AgentTaskExecutor {
                backend: "test".to_string(),
                selector: Some("fixture".to_string()),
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
    )
}

pub(super) fn terminal_child_snapshot(
    aggregate: &AgentTaskAggregate,
) -> homeboy_core::api_jobs::RunnerJobLogSnapshot {
    let job_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000123").expect("job id");
    homeboy_core::api_jobs::RunnerJobLogSnapshot {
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
            message: Some("agent-task lifecycle event".to_string()),
            data: Some(json!({
                "schema": "homeboy/agent-task-run-plan-lifecycle-event/v1",
                "identity": {
                    "runner_id": "homeboy-lab",
                    "runner_job_id": job_id.to_string(),
                    "persisted_run_id": "agent-task-disconnected-child",
                    "run_id": "agent-task-disconnected-child",
                },
                "aggregate": aggregate,
            })),
        }],
    }
}

pub(super) fn persisted_terminal_result_snapshot(
    aggregate: &AgentTaskAggregate,
) -> homeboy_core::api_jobs::RunnerJobLogSnapshot {
    let mut snapshot = terminal_child_snapshot(aggregate);
    snapshot.events[0].kind = JobEventKind::Result;
    snapshot.events[0].data = Some(json!({
        "exit_code": 0,
        "stdout": format!("HOMEBOY_RUNNER_PROGRESS {{\"phase\":\"finished\"}}\n{}", json!({
            "schema": "homeboy/command-result/v3",
            "command": "agent-task",
            "success": true,
            "exit_code": 0,
            "data": {
                "schema": "homeboy/agent-task-dispatch/v1",
                "aggregate": aggregate,
            },
        }))
    }));
    snapshot
}

/// Rewrite a stored record through the ambient-rooted fixture writer, pointing
/// the ambient roots at `store` for the duration of the rewrite.
pub(super) fn rewrite_record_in_store<F>(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    rewrite: F,
) -> homeboy_core::Result<AgentTaskRunRecord>
where
    F: FnMut(&mut AgentTaskRunRecord),
{
    with_isolated_home(|_| {
        let _config = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
            store.roots().config(),
        );
        let _data = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
            store.roots().data(),
        );
        rewrite_record_for_test(run_id, rewrite)
    })
}

pub(super) fn succeeded_aggregate(plan: &AgentTaskPlan) -> AgentTaskAggregate {
    AgentTaskAggregate {
        schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
        plan_id: plan.plan_id.clone(),
        totals: AgentTaskAggregateTotals {
            queued: 1,
            succeeded: 1,
            ..AgentTaskAggregateTotals::default()
        },
        outcomes: vec![AgentTaskOutcome {
            task_id: "task-a".to_string(),
            status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
            summary: Some("ok".to_string()),
            ..Default::default()
        }],
        events: vec![AgentTaskProgressEvent {
            task_id: "task-a".to_string(),
            state: ControlPlaneState::Succeeded,
            attempt: 1,
            message: Some("ok".to_string()),
        }],
        artifact_lineage: Vec::new(),
        child_runs: Vec::new(),
        artifact_bindings: Vec::new(),
        queue: Default::default(),
    }
}

/// The metadata keys that the typed field at `field` replaced are refused
/// without it and ignored beside it, and only a typed transition changes it.
/// Returns the run that holds `typed`.
fn assert_typed_or_refused(
    field: &str,
    old_keys: &[&str],
    typed: Value,
    name: &str,
    change: impl Fn(&mut AgentTaskRunRecord),
) -> AgentTaskRunRecord {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    store
        .submit_plan_with_runtime_admission(&test_plan(), "run", |_| Ok(json!({})))
        .expect("submitted");
    let db = rusqlite::Connection::open(store.observation_db_path()).expect("database");
    let set = |field: &str, value: &Value| {
        let path = format!("$.agent_task_run.{field}");
        db.execute(
            "UPDATE runs SET metadata_json = json_set(metadata_json, ?1, json(?2))",
            [path, value.to_string()],
        )
        .expect("write");
    };
    for key in old_keys {
        set("metadata", &json!({ *key: "unread" }));
        let error = load_plan_for_execution_in_store(&store, "run").unwrap_err();
        assert!(error.message.contains(&format!("`{key}`")), "{error:?}");
    }
    let beside: serde_json::Map<_, _> = old_keys
        .iter()
        .map(|key| (key.to_string(), json!("unread")))
        .collect();
    set("metadata", &json!(beside));
    set(field, &typed);
    load_plan_for_execution_in_store(&store, "run").expect("the typed field is used");

    let error = store
        .mutate_record("run", |record| {
            change(record);
            true
        })
        .expect_err("an annotation cannot change it");
    assert!(error.message.contains(name), "{error:?}");
    store.read_record("run").expect("record")
}

mod aggregate_status;
mod candidate_acceptance;
mod continuation_boundary;
mod controller_record;
mod cook_delivery_writer;
mod cook_effects;
mod cook_handoff_events;
mod cook_liveness;
mod cook_progress;
mod cook_settlement;
mod durable_progress;
mod handoff_and_proxy;
mod lifecycle_store;
mod materialization;
mod non_terminal_transitions;
mod private_attachment;
mod provider_execution;
mod provider_ledger;
mod read_projection_guard;
mod run_id_prefix;
mod runner_exec;
mod state_graph;
mod status_and_recovery;
mod status_purity;
mod submit_and_persist;
mod task_state;
mod terminal_and_reconcile;
mod terminal_evidence;
mod terminal_transitions;
