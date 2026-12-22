//! Shared imports, executors, and helpers for the `agent-task` command tests.
//!
//! Re-exports the command surface and fixtures so each concern submodule can
//! `use super::support::*` and stay focused on a single behavioral area.

pub(in crate::commands::agent_task) use crate::commands::runs::cook::EvidenceArgs;
pub(crate) use crate::commands::runs::{logs, RunsLogsArgs};

pub(crate) use std::process::Command;

pub(in crate::commands::agent_task) use super::super::args::ReconcileArgs;
pub(in crate::commands::agent_task) use super::super::args::{
    AgentTaskCookArgs, DiagnoseArgs, RecoverArgs, ReviewArgs, RunArgs, StatusArgs, ValidatePlanArgs,
};
pub(in crate::commands::agent_task) use super::super::run::CookContinueArgs;
pub(in crate::commands::agent_task) use super::super::run::{
    retry, retry_with, run_cook, run_cook_continuation_with, run_loaded_plan,
    run_recover_with_executor, run_submitted, run_submitted_with_executor, validate_cook_admission,
    validate_plan, CookEntryContext,
};
pub(in crate::commands::agent_task) use super::super::status::{
    cancel, diagnose, evidence, reconcile_run, status,
};
pub(in crate::commands::agent_task) use super::super::{
    review, CancelArgs, ProvidersArgs, RetryArgs,
};
pub(crate) use homeboy::agents::agent_task_provider::{
    ExtensionProviderAgentTaskExecutor, AGENT_TASK_EXECUTOR_PROVIDER_SCHEMA,
    AGENT_TASK_PROVIDER_CAPABILITY_CONTRACT_SCHEMA,
};
pub(crate) use homeboy::agents::agent_task_schedule::{AgentTaskAggregate, AgentTaskPlan};
pub(crate) use homeboy::agents::agent_task_scheduler::AgentTaskExecutorAdapter;

/// An isolated home where commands that queue daemon-scheduled work never
/// spawn this test binary as the scheduling daemon (#17506).
pub(crate) fn with_isolated_home<R>(body: impl FnOnce(&tempfile::TempDir) -> R) -> R {
    crate::test_support::with_isolated_home(|home| {
        // Identity tests have no linked PRs unless they install their own gh.
        let bin = home.path().join("issue-gh-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let original_path = std::env::var("PATH").unwrap();
        homeboy_test_support::write_executable(&bin.join("gh"), &format!(
            "#!/bin/sh\ncase \"$*\" in api*closedByPullRequestsReferences*) printf '[]' ;; 'pr list'*) printf '[]' ;; *) PATH='{}' exec gh \"$@\" ;; esac\n", original_path
        ), 0o755).unwrap();
        let _path = homeboy::core::test_support::EnvVarGuard::set(
            "PATH",
            format!("{}:{}", bin.display(), original_path),
        );
        homeboy::agents::agent_task_service::with_scheduling_daemon_start(|| Ok(()), || body(home))
    })
}
pub(crate) use homeboy::agents::agent_task::{
    AgentTaskArtifact, AgentTaskDiagnostic, AgentTaskEvidenceRef, AgentTaskExecutor,
    AgentTaskFailureClassification, AgentTaskLimits, AgentTaskOutcome, AgentTaskOutcomeStatus,
    AgentTaskPolicy, AgentTaskRequest, AgentTaskWorkspace, AGENT_TASK_ARTIFACT_SCHEMA,
    AGENT_TASK_OUTCOME_SCHEMA, AGENT_TASK_REQUEST_SCHEMA,
};
pub(crate) use homeboy::agents::agent_task_lifecycle::{
    self as agent_task_lifecycle, reconcile_status as lifecycle_status, AgentTaskRunRecord,
};
pub(crate) use homeboy::agents::agent_task_schedule::AgentTaskExecutionContext;
pub(crate) use homeboy_control_plane_contract::ControlPlaneState;
pub(crate) use homeboy_lifecycle_contract::RunExecutionState;
pub(crate) use serde_json::{json, Value};
pub(crate) use std::sync::{Arc, Mutex};

pub(in crate::commands::agent_task) use super::super::contract;
pub(in crate::commands::agent_task) use super::super::{ContractArgs, ContractFormat};

/// Create a committed, clean git checkout at `path` so dispatch-time runtime
/// dependency-graph resolution accepts it as a materialized component at a
/// known ref (#6121).
pub(crate) fn init_runtime_component_checkout(path: &std::path::Path) {
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(path)
            .status()
            .expect("git command runs");
        assert!(status.success(), "git {args:?} failed");
    };
    std::fs::write(path.join("plugin.php"), "<?php\n").expect("write component file");
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Homeboy Test"]);
    run(&["add", "plugin.php"]);
    run(&["commit", "-m", "init"]);
}

#[derive(Clone)]
pub(crate) struct InspectingExecutor {
    pub(crate) run_id: String,
    pub(crate) observed_status: Arc<Mutex<Option<AgentTaskRunRecord>>>,
}

impl AgentTaskExecutorAdapter for InspectingExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        let record = lifecycle_status(&self.run_id).expect("status exists before executor runs");
        *self
            .observed_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(record);

        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("ok".to_string()),
            ..Default::default()
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct CapturingExecutor {
    pub(crate) observed_request: Arc<Mutex<Option<AgentTaskRequest>>>,
}

impl AgentTaskExecutorAdapter for CapturingExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        *self
            .observed_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request.clone());

        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("ok".to_string()),
            ..Default::default()
        }
    }
}

pub(crate) struct DiagnosticFailureExecutor;

impl AgentTaskExecutorAdapter for DiagnosticFailureExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::ProviderError,
            summary: Some("Embedded agent runtime failed.".to_string()),
            failure_classification: Some(AgentTaskFailureClassification::Provider),
            diagnostics: vec![AgentTaskDiagnostic {
                    class: "provider_discovery".to_string(),
                    message: "Requested provider \"example-oauth\" is not registered. Registered provider plugins: []"
                        .to_string(),
                    data: json!({ "registered_provider_plugins": [] }),
                }],
            ..Default::default()
        }
    }
}

/// Fail with one exact typed failure classification so the read-side recovery
/// mapping can be exercised end to end from a durable run.
pub(crate) struct ClassifiedFailureExecutor {
    pub(crate) classification: AgentTaskFailureClassification,
}

impl AgentTaskExecutorAdapter for ClassifiedFailureExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Failed,
            summary: Some("classified failure fixture".to_string()),
            failure_classification: Some(self.classification),
            evidence_refs: vec![AgentTaskEvidenceRef {
                kind: "transcript".to_string(),
                uri: "target/agent-task-review/transcript.log".to_string(),
                label: Some("transcript".to_string()),
            }],
            diagnostics: vec![AgentTaskDiagnostic {
                class: "fixture.classified_failure".to_string(),
                message: "classified failure fixture".to_string(),
                data: Value::Null,
            }],
            ..Default::default()
        }
    }
}

pub(crate) struct ExecutorResultEvidenceFailureExecutor {
    pub(crate) evidence_uri: String,
}

impl AgentTaskExecutorAdapter for ExecutorResultEvidenceFailureExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::ProviderError,
            summary: Some(
                "Agent runtime did not produce required typed artifacts: concept_packet, design_packet."
                    .to_string(),
            ),
            failure_classification: Some(AgentTaskFailureClassification::Provider),
            evidence_refs: vec![AgentTaskEvidenceRef {
                kind: "executor-result".to_string(),
                uri: self.evidence_uri.clone(),
                label: Some("latest raw executor result".to_string()),
            }],
            diagnostics: vec![AgentTaskDiagnostic {
                class: "missing_required_typed_artifacts".to_string(),
                message: "Agent runtime did not produce required typed artifacts: concept_packet, design_packet."
                    .to_string(),
                data: json!({ "missing": ["concept_packet", "design_packet"] }),
            }],
            outputs: json!({
                "provider_result": {
                    "diagnostics": [
                        {
                            "class": "runtime.required_typed_artifacts_missing",
                            "message": "Agent runtime did not produce required typed artifacts: concept_packet, design_packet."
                        },
                        {
                            "class": "agent_runtime.task_run_failed",
                            "message": "RecipeValidationError: configured provider runtime path does not exist"
                        }
                    ]
                }
            }),
            metadata: json!({ "expected_artifacts": ["concept_packet", "design_packet"] }),
            ..Default::default()
        }
    }
}

pub(crate) struct ExecutorInputEvidenceExecutor {
    pub(crate) evidence_uris: Vec<String>,
}

impl AgentTaskExecutorAdapter for ExecutorInputEvidenceExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("captured executor input".to_string()),
            evidence_refs: self
                .evidence_uris
                .iter()
                .map(|uri| AgentTaskEvidenceRef {
                    kind: "executor-input".to_string(),
                    uri: uri.clone(),
                    label: Some("latest raw executor input".to_string()),
                })
                .collect(),
            ..Default::default()
        }
    }
}

pub(crate) struct ApplyArtifactExecutor;

impl AgentTaskExecutorAdapter for ApplyArtifactExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("produced patch".to_string()),
            artifacts: vec![AgentTaskArtifact {
                schema: AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
                id: "patch-a".to_string(),
                kind: "patch".to_string(),
                name: Some("changes.patch".to_string()),
                label: None,
                role: None,
                semantic_key: None,
                path: Some("target/agent-task-review/changes.patch".to_string()),
                url: None,
                mime: Some("text/x-diff".to_string()),
                size_bytes: Some(42),
                sha256: Some("abc123".to_string()),
                metadata: Value::Null,
            }],
            evidence_refs: vec![AgentTaskEvidenceRef {
                kind: "transcript".to_string(),
                uri: "target/agent-task-review/transcript.log".to_string(),
                label: Some("transcript".to_string()),
            }],
            ..Default::default()
        }
    }
}

pub(crate) fn with_temp_home(run: impl FnOnce()) {
    with_isolated_home(|_| {
        homeboy::agents::agent_task_lifecycle::clear_runner_continuation_provider_for_test();
        run();
    });
}

pub(crate) fn test_plan() -> AgentTaskPlan {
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

/// Claim and run the oldest queued durable run through the queue service the
/// daemon's queued-retry replay uses, projected the way the CLI reports runs.
pub(in crate::commands::agent_task) fn run_next_queued(
    executor: homeboy::agents::agent_task_scheduler::SharedAgentTaskExecutor,
) -> homeboy::core::Result<(serde_json::Value, i32)> {
    let result = homeboy::agents::agent_task_service::run_next_with_cook_dispatcher(
        executor,
        crate::commands::infra::route::reconstruct_cook_attempt_dispatcher,
        None,
    )?;
    Ok(match result.value {
        Some(aggregate) => (
            super::super::run::aggregate_value_with_failure_reasons(&aggregate),
            result.exit_code,
        ),
        None => (serde_json::json!({ "claimed": false }), 0),
    })
}

/// Store `count` more runs like `run_id`, as `<run_id>-<n>`, by copying its row.
/// Filling a page this way skips the fsyncs and process scans of real admission.
pub(super) fn copy_run_rows(run_id: &str, count: usize) {
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
    let copied = rusqlite::Connection::open(store.observation_db_path())
        .unwrap()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO runs (id, kind, started_at, status, metadata_json)
             SELECT id || '-' || i, kind, started_at, status,
                 json_set(metadata_json, '$.agent_task_run.run_id', id || '-' || i)
             FROM runs, n WHERE id = ?1",
            rusqlite::params![run_id, count],
        )
        .unwrap();
    assert_eq!(copied, count);
}
