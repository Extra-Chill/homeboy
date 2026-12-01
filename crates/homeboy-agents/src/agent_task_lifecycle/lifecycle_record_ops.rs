use super::*;

pub(crate) fn lifecycle_for_submitted_plan(plan: &AgentTaskPlan) -> RunLifecycleRecord {
    let timestamp = now_timestamp();
    let mut lifecycle = RunLifecycleRecord::with_execution_state(RunExecutionState::Queued);
    lifecycle.updated_at = Some(timestamp.clone());
    lifecycle.execution.updated_at = Some(timestamp.clone());
    lifecycle.cleanup = cleanup_lifecycle_for_plan(plan, Some(timestamp.clone()));
    lifecycle.artifact_retention = ArtifactRetentionLifecycle {
        status: ArtifactRetentionStatus::Pending,
        policy: Some("retain".to_string()),
        updated_at: Some(timestamp),
    };
    lifecycle
}

pub(crate) fn update_lifecycle_from_record(record: &mut AgentTaskRunRecord, plan: &AgentTaskPlan) {
    set_run_state(record, record.state());
    record.lifecycle.cleanup = cleanup_lifecycle_for_plan(plan, record.updated_at.clone());
    record.lifecycle.artifact_retention = ArtifactRetentionLifecycle {
        status: if record.artifact_refs.is_empty() {
            ArtifactRetentionStatus::NotApplicable
        } else {
            ArtifactRetentionStatus::Retained
        },
        policy: Some("retain".to_string()),
        updated_at: record.updated_at.clone(),
    };
}

/// Record the concrete model each aggregate outcome ran on the task's
/// succeeded provider execution, the one store of what ran. Tasks keep what
/// was requested and handles keep only their identity; provider runtimes are
/// derived from these by [`AgentTaskRunRecord::provider_runtime`].
pub(crate) fn project_outcome_models(
    record: &mut AgentTaskRunRecord,
    aggregate: &AgentTaskAggregate,
) -> bool {
    let mut changed = false;
    for outcome in &aggregate.outcomes {
        if let Some(models) = outcome.metadata["served_models"].as_array() {
            changed |= record
                .record_served_models(models.iter().filter_map(Value::as_str).map(str::to_string));
        }
        let Some(model) = outcome.selected_model() else {
            continue;
        };
        let Some(executions) = record
            .metadata
            .get_mut("provider_executions")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for execution in executions.iter_mut().filter(|execution| {
            execution["task_id"] == outcome.task_id && execution["state"] == "succeeded"
        }) {
            if execution["model"].as_str() != Some(model) {
                execution["model"] = json!(model);
                changed = true;
            }
        }
    }
    if changed {
        let timestamp = now_timestamp();
        record.updated_at = Some(timestamp.clone());
        record.lifecycle.updated_at = Some(timestamp);
    }
    changed
}

impl AgentTaskRunRecord {
    /// The provider runtimes this run used, derived on every read.
    ///
    /// The single owner of "which provider and model ran". Durable provider
    /// executions answer it for every attempt they recorded; a provider handle
    /// without one answers with its native run id; a started task with
    /// neither answers with its canonical executor outcome. Queued, blocked,
    /// and skipped tasks never ran and contribute nothing.
    pub fn provider_runtime(&self) -> Vec<ProviderRuntimeLifecycle> {
        let durable_task_ids: std::collections::HashSet<&str> = self.metadata
            ["provider_executions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|execution| execution["task_id"].as_str())
            .collect();
        let mut runtime: Vec<ProviderRuntimeLifecycle> = self
            .provider_handles
            .iter()
            .filter(|handle| !durable_task_ids.contains(handle.task_id.as_str()))
            .map(|handle| self.handle_runtime(handle))
            .collect();
        for task in &self.tasks {
            let durable_executions = provider_executions_for_task(self, &task.task_id);
            if !durable_executions.is_empty() {
                runtime.extend(durable_executions);
                continue;
            }
            if self
                .provider_handles
                .iter()
                .any(|handle| handle.task_id == task.task_id)
                || matches!(
                    task.state(),
                    ControlPlaneState::Queued
                        | ControlPlaneState::Blocked
                        | ControlPlaneState::Skipped
                )
            {
                continue;
            }
            // A completed generic executor may only produce the canonical
            // aggregate outcome, without a provider-native run id. Preserve its
            // terminal evidence rather than treating the missing external id
            // as no execution.
            let (backend, selector, model) = self.executed_identity(task);
            runtime.push(ProviderRuntimeLifecycle {
                task_id: task.task_id.clone(),
                backend: backend.to_string(),
                state: provider_runtime_state_for_task_state(Some(task.state())),
                stream_uri: None,
                external_runtime_ids: Vec::new(),
                metadata: json!({
                    "evidence_source": "canonical_executor_outcome",
                    "executor": {
                        "backend": backend,
                        "selector": selector,
                        "model": model,
                    },
                    "model": model,
                    "route": model,
                }),
            });
        }
        runtime
    }

    /// The executor identity a task without a durable execution ran under:
    /// the terminal executor evidence for that task, else what it requested.
    fn executed_identity<'a>(
        &'a self,
        task: &'a AgentTaskRunTask,
    ) -> (&'a str, Option<&'a str>, Option<&'a str>) {
        match self
            .latest_executor_evidence
            .as_ref()
            .filter(|evidence| evidence.task_id == task.task_id)
        {
            Some(evidence) => (
                evidence.backend.as_str(),
                evidence.selector.as_deref(),
                evidence.model.as_deref(),
            ),
            None => (
                task.backend.as_str(),
                task.selector.as_deref(),
                task.model.as_deref(),
            ),
        }
    }

    fn handle_runtime(&self, handle: &AgentTaskRunProviderHandle) -> ProviderRuntimeLifecycle {
        let mut metadata = handle.metadata.clone();
        let model = self
            .tasks
            .iter()
            .find(|task| task.task_id == handle.task_id)
            .and_then(|task| self.executed_identity(task).2)
            .filter(|model| !model.trim().is_empty());
        if let Some(model) = model {
            if !metadata.is_object() {
                metadata = json!({});
            }
            let metadata = metadata.as_object_mut().expect("provider metadata object");
            if metadata.get("model").and_then(Value::as_str).is_none() {
                metadata.insert("model".to_string(), json!(model));
            }
        }
        ProviderRuntimeLifecycle {
            task_id: handle.task_id.clone(),
            backend: handle.backend.clone(),
            state: provider_runtime_state_for_task_state(handle.state),
            stream_uri: handle.stream_uri.clone(),
            external_runtime_ids: vec![ExternalRuntimeId {
                kind: "provider_run_id".to_string(),
                value: handle.provider_run_id.clone(),
                provider: Some(handle.backend.clone()),
                url: handle.stream_uri.clone(),
            }],
            metadata,
        }
    }
}

fn provider_executions_for_task(
    record: &AgentTaskRunRecord,
    task_id: &str,
) -> Vec<ProviderRuntimeLifecycle> {
    record.metadata["provider_executions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|execution| execution["task_id"] == task_id)
        .filter_map(|execution| {
            let backend = execution["backend"].as_str()?.to_string();
            let state = match execution["state"].as_str() {
                Some("running") => ProviderRuntimeState::Running,
                Some("succeeded") => ProviderRuntimeState::Succeeded,
                Some("cancelled") => ProviderRuntimeState::Cancelled,
                Some("timed_out") => ProviderRuntimeState::TimedOut,
                Some("candidate_recoverable") => ProviderRuntimeState::Failed,
                _ => ProviderRuntimeState::Failed,
            };
            Some(ProviderRuntimeLifecycle {
                task_id: task_id.to_string(),
                backend,
                state,
                stream_uri: None,
                external_runtime_ids: Vec::new(),
                metadata: json!({
                    "evidence_source": "durable_provider_execution",
                    "execution_key": execution["key"],
                    "attempt": execution["attempt"],
                    "model": execution["model"],
                    "route": execution["route"],
                }),
            })
        })
        .collect()
}

pub(crate) fn cleanup_lifecycle_for_plan(
    plan: &AgentTaskPlan,
    updated_at: Option<String>,
) -> CleanupLifecycle {
    let policies: Vec<String> = plan
        .tasks
        .iter()
        .filter_map(|task| task.workspace.cleanup.clone())
        .collect();
    let preserved = policies.iter().any(|policy| policy == "preserve");
    CleanupLifecycle {
        state: if preserved {
            CleanupState::Preserved
        } else if policies.is_empty() {
            CleanupState::Unknown
        } else {
            CleanupState::Pending
        },
        policy: (!policies.is_empty()).then(|| policies.join(",")),
        updated_at,
    }
}

fn provider_runtime_state_for_task_state(state: Option<ControlPlaneState>) -> ProviderRuntimeState {
    match state {
        None
        | Some(
            ControlPlaneState::Queued
            | ControlPlaneState::Blocked
            | ControlPlaneState::Skipped
            | ControlPlaneState::Unknown,
        ) => ProviderRuntimeState::NotStarted,
        Some(ControlPlaneState::Running) => ProviderRuntimeState::Running,
        Some(ControlPlaneState::Succeeded) => ProviderRuntimeState::Succeeded,
        Some(ControlPlaneState::CandidateRecoverable) => ProviderRuntimeState::Failed,
        Some(
            ControlPlaneState::Failed
            | ControlPlaneState::PartialFailure
            | ControlPlaneState::Stale,
        ) => ProviderRuntimeState::Failed,
        Some(ControlPlaneState::Cancelled) => ProviderRuntimeState::Cancelled,
        Some(ControlPlaneState::TimedOut) => ProviderRuntimeState::TimedOut,
    }
}

pub(crate) fn default_run_id() -> String {
    format!("agent-task-{}", Uuid::new_v4())
}

pub fn cook_attempt_run_id(cook_id: &str, attempt: u32) -> String {
    let cook_id = sanitize_run_id(cook_id);
    let suffix = Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..8];
    format!("{cook_id}-attempt-{attempt}-{suffix}")
}

pub(crate) use homeboy_engine_primitives::now_rfc3339 as now_timestamp;

pub(crate) fn sanitize_run_id(run_id: &str) -> String {
    let sanitized = paths::sanitize_path_segment(run_id);
    if sanitized.is_empty() {
        default_run_id()
    } else {
        sanitized
    }
}
