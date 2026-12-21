use homeboy_core::git::run_git_trimmed;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::agent_task_service::DerivedCookBaselineCapability;

use super::scheduling::UsageCapSkip;
use super::*;

/// How often a running plan re-reads its own durable record for cancellation.
const DURABLE_CANCELLATION_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Authoritative execution adapter consumed by the agent-task scheduler.
///
/// Provider lifecycle payloads live with the agent-task schemas, but execution
/// dispatch goes through this single adapter shape so provider selection,
/// outcome normalization, timeouts, and cancellation do not drift across seams.
pub trait AgentTaskExecutorAdapter: Send + Sync + 'static {
    /// Stable effective provider/account/config identity used for capacity
    /// evidence. Production adapters include resolved credential fingerprints.
    fn provider_route_capacity_key(&self, request: &AgentTaskRequest) -> String {
        crate::agent_task_provider::provider_usage_cap_key_for_request(request)
    }

    /// Return the cached, model-scoped readiness known for this exact route.
    /// The scheduler calls this before materialization and execution accounting.
    fn provider_route_readiness(&self, _request: &AgentTaskRequest) -> ProviderRouteReadiness {
        ProviderRouteReadiness::dispatchable()
    }

    /// Let the adapter retain provider-owned capacity evidence for later plans.
    fn record_provider_outcome(
        &self,
        _request: &AgentTaskRequest,
        _capacity_key: &str,
        _outcome: &AgentTaskOutcome,
    ) {
    }

    fn execute(
        &self,
        request: AgentTaskRequest,
        context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome;
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ProviderRouteEvidence {
    pub backend: String,
    pub selector: Option<String>,
    pub model: Option<String>,
    pub state: String,
    pub reason: String,
    pub reset_at: Option<String>,
    pub classification: Option<String>,
    pub retryable: bool,
    pub remediation: Option<String>,
    pub cache_identity: Option<String>,
    pub provider_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_evidence: Option<crate::agent_task_provider::AgentTaskProviderRuntimeEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<crate::agent_task_provider::AgentTaskProviderDispatchabilityChecks>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_data: Option<ProviderRouteDiagnosticData>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderRouteDiagnosticData {
    ProviderMissing {
        backend: String,
    },
    ProviderSelectorMismatch {
        backend: String,
        selector: Option<String>,
        available_provider_ids: Vec<String>,
        hint: Option<String>,
    },
    ProviderCapabilityUnavailable {
        layer: String,
        required_capabilities: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct ProviderRouteReadiness {
    pub ready: bool,
    pub state: String,
    pub reason: String,
    pub reset_at: Option<chrono::DateTime<chrono::Utc>>,
    pub classification: Option<String>,
    pub retryable: bool,
    pub remediation: Option<String>,
    pub cache_identity: Option<String>,
    pub provider_identity: Option<String>,
    /// Final provider-reported account/config identity for this exact probe.
    pub capacity_key: Option<String>,
    pub diagnostic_data: Option<ProviderRouteDiagnosticData>,
}

impl ProviderRouteReadiness {
    pub fn dispatchable() -> Self {
        Self {
            ready: true,
            state: "ready".to_string(),
            reason: "route is dispatchable".to_string(),
            reset_at: None,
            classification: Some("ready".to_string()),
            retryable: false,
            remediation: None,
            cache_identity: None,
            provider_identity: None,
            capacity_key: None,
            diagnostic_data: None,
        }
    }

    fn evidence(&self, request: &AgentTaskRequest) -> ProviderRouteEvidence {
        ProviderRouteEvidence {
            backend: request.executor.backend.clone(),
            selector: request.executor.selector.clone(),
            model: request.executor.model().map(str::to_string),
            state: self.state.clone(),
            reason: self.reason.clone(),
            reset_at: self.reset_at.map(|value| value.to_rfc3339()),
            classification: self.classification.clone(),
            retryable: self.retryable,
            remediation: self.remediation.clone(),
            cache_identity: self.cache_identity.clone(),
            provider_identity: self.provider_identity.clone(),
            runtime_evidence: None,
            checks: None,
            diagnostic_data: self.diagnostic_data.clone(),
        }
    }
}

/// The one shape an executor takes once it reaches the scheduler.
///
/// Execution dispatch is a runtime choice -- extension provider, test double,
/// bench harness -- and never a compile-time one, so the executor is carried as
/// an erased shared pointer rather than a type parameter. The trait is
/// object-safe by construction: `execute` and `cancel` both take `&self`,
/// neither is generic, and neither mentions `Self` in return position.
///
/// Sharing is the whole point. A Cook hands the executor to each retry attempt
/// and each parallel branch, and `Arc` makes that a refcount bump onto one
/// underlying adapter instead of a copy -- which matters, because a provider
/// adapter holds real state. `AgentTaskScheduler` has always stored its executor
/// behind an `Arc`, so this is the ownership model that was already in effect,
/// now written into the type.
pub type SharedAgentTaskExecutor = Arc<dyn AgentTaskExecutorAdapter>;

pub struct AgentTaskScheduler {
    executor: SharedAgentTaskExecutor,
    run_id: Option<String>,
    harvest_context: HarvestExecutionContext,
    lifecycle_store: Option<crate::agent_task_lifecycle::AgentTaskLifecycleStore>,
    /// The store the durable provider-execution records resolve against when
    /// no caller injected one. It is resolved at most once per scheduler so
    /// that the reservation, the terminal record, and the cleanup record are
    /// guaranteed to name the same installation (#7505).
    resolved_lifecycle_store: OnceLock<crate::agent_task_lifecycle::AgentTaskLifecycleStore>,
}

impl AgentTaskScheduler {
    pub fn new(executor: SharedAgentTaskExecutor) -> Self {
        Self::new_controller(executor)
    }

    /// Construct a controller-local scheduler that intentionally ignores
    /// ambient Lab transport metadata.
    pub fn new_controller(executor: SharedAgentTaskExecutor) -> Self {
        Self {
            executor,
            run_id: None,
            harvest_context: HarvestExecutionContext::default(),
            lifecycle_store: None,
            resolved_lifecycle_store: OnceLock::new(),
        }
    }

    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    pub fn with_harvest_context(mut self, context: HarvestExecutionContext) -> Self {
        self.harvest_context = context;
        self
    }

    pub(crate) fn with_lifecycle_store(
        mut self,
        lifecycle_store: crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    ) -> Self {
        self.lifecycle_store = Some(lifecycle_store);
        self
    }

    /// The store the durable provider-execution records are written through.
    ///
    /// A reservation, its terminal record, and its cleanup record are one
    /// exactly-once sequence spanning a provider execution that can run for
    /// minutes. Resolving the store at most once here keeps a repoint
    /// mid-execution from reserving in one installation and recording the
    /// terminal state in another, which would leave the reservation held
    /// (#7505).
    fn durable_lifecycle_store(
        &self,
    ) -> homeboy_core::Result<&crate::agent_task_lifecycle::AgentTaskLifecycleStore> {
        if let Some(store) = self.lifecycle_store.as_ref() {
            return Ok(store);
        }
        if let Some(store) = self.resolved_lifecycle_store.get() {
            return Ok(store);
        }
        #[cfg(test)]
        let store = match self.run_id.as_ref() {
            Some(_) => {
                let store =
                    crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
                homeboy_core::paths::assert_isolated_test_data_root(store.roots().data());
                store
            }
            None => crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(
                tempfile::Builder::new()
                    .prefix("homeboy-scheduler-test-")
                    .tempdir()
                    .map_err(|error| homeboy_core::Error::internal_io(error.to_string(), None))?
                    .keep(),
            ),
        };
        #[cfg(not(test))]
        let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
        Ok(self.resolved_lifecycle_store.get_or_init(|| store))
    }

    pub fn run(&self, plan: AgentTaskPlan) -> AgentTaskAggregate {
        self.run_with_derived_cook_baseline(plan, None)
    }

    pub(crate) fn run_with_derived_cook_baseline(
        &self,
        plan: AgentTaskPlan,
        derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> AgentTaskAggregate {
        // Production cancellation is durable: a separate controller can mark
        // the run cancelled while this scheduler owns provider children. Bridge
        // that record into the same token gates and providers already poll.
        let cancellation = AgentTaskCancellationToken::default();
        let watcher = self.durable_cancellation_watcher(&cancellation);
        let aggregate = self.run_with_cancellation_and_derived_cook_baseline(
            plan,
            cancellation,
            derived_cook_baseline,
        );
        if let Some((stop, watcher)) = watcher {
            drop(stop);
            let _ = watcher.join();
        }
        aggregate
    }

    /// Bridge a durable cancellation into the in-process token. The watcher
    /// reads only this run's own record, once per
    /// [`DURABLE_CANCELLATION_POLL_INTERVAL`]: it runs for the provider's whole
    /// lifetime, and a 25 ms poll made every idle run-plan re-read the store
    /// continuously (#17760). Dropping the returned sender stops it at once.
    fn durable_cancellation_watcher(
        &self,
        cancellation: &AgentTaskCancellationToken,
    ) -> Option<(mpsc::Sender<()>, thread::JoinHandle<()>)> {
        let run_id = self.run_id.clone()?;
        let store = self.durable_lifecycle_store().ok()?.clone();
        let (stop, stopped) = mpsc::channel::<()>();
        let watcher_cancellation = cancellation.clone();
        Some((
            stop,
            thread::spawn(move || loop {
                if store.read_record(&run_id).is_ok_and(|record| {
                    crate::agent_task_lifecycle::CookRunState::of(&record).phase
                        == crate::agent_task_lifecycle::CookRunPhase::Cancelled
                }) {
                    watcher_cancellation.cancel();
                    return;
                }
                if stopped.recv_timeout(DURABLE_CANCELLATION_POLL_INTERVAL)
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    return;
                }
            }),
        ))
    }

    #[cfg(test)]
    // Cancellation harness entry point; production drives run() directly.
    pub(crate) fn run_with_cancellation(
        &self,
        plan: AgentTaskPlan,
        cancellation: AgentTaskCancellationToken,
    ) -> AgentTaskAggregate {
        self.run_with_cancellation_and_derived_cook_baseline(plan, cancellation, None)
    }

    fn run_with_cancellation_and_derived_cook_baseline(
        &self,
        plan: AgentTaskPlan,
        cancellation: AgentTaskCancellationToken,
        derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> AgentTaskAggregate {
        let mut plan = plan.canonicalize();
        let execution_deadline_unix_ms = plan.options.execution_budget.deadline_unix_ms;
        // A scheduler without a durable run record still needs a private
        // controller-scratch namespace. Plan IDs are semantic labels and can
        // legitimately repeat across independent in-process executions.
        #[cfg(test)]
        let scratch_run_id = self
            .run_id
            .clone()
            .unwrap_or_else(|| format!("ephemeral-{}", uuid::Uuid::new_v4()));
        #[cfg(not(test))]
        let scratch_run_id = self
            .run_id
            .clone()
            .unwrap_or_else(|| format!("ephemeral-{}", uuid::Uuid::new_v4()));
        let max_concurrency = plan.options.max_concurrency.max(1);
        let total_tasks = plan.tasks.len();
        let services = match super::managed_services::ManagedServices::start(
            &plan.services,
            &scratch_run_id,
        ) {
            Ok(services) => Some(services),
            Err(error) => {
                let (evidence_refs, evidence) =
                    super::managed_services::startup_failure_evidence(&scratch_run_id);
                let outcomes = plan
                    .tasks
                    .iter()
                    .map(|request| AgentTaskOutcome {
                        task_id: request.task_id.clone(),
                        status: AgentTaskOutcomeStatus::Failed,
                        summary: Some(error.clone()),
                        failure_classification: Some(
                            AgentTaskFailureClassification::ExecutionFailed,
                        ),
                        evidence_refs: evidence_refs.clone(),
                        diagnostics: vec![AgentTaskDiagnostic {
                            class: "managed_service_startup".to_string(),
                            message: error.clone(),
                            data: evidence.clone(),
                        }],
                        ..Default::default()
                    })
                    .collect::<Vec<_>>();
                return AgentTaskAggregate {
                    schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
                    plan_id: plan.plan_id,
                    totals: AgentTaskAggregateTotals::from_outcomes(total_tasks, &outcomes),
                    outcomes,
                    events: Vec::new(),
                    artifact_lineage: Vec::new(),
                    child_runs: Vec::new(),
                    artifact_bindings: Vec::new(),
                    queue: Default::default(),
                };
            }
        };
        let recovered_outcomes =
            postprocess::recovered_upstream_outcomes(&plan, self.run_id.as_deref());
        let recovered_ids: std::collections::HashSet<_> = recovered_outcomes
            .iter()
            .map(|outcome| outcome.task_id.as_str())
            .collect();
        plan.tasks
            .retain(|task| !recovered_ids.contains(task.task_id.as_str()));
        let max_queue_depth = plan.options.max_queue_depth.or(plan.options.max_tasks);
        let retry_budget_total = plan.options.retry.max_retries_total;
        let mut retry_budget_used = 0;
        let mut backpressure = Vec::new();
        let mut blocked_count = 0;
        let accepted_tasks = max_queue_depth
            .map(|max_queue_depth| max_queue_depth.min(plan.tasks.len()))
            .unwrap_or(plan.tasks.len());
        let blocked_tasks = if accepted_tasks < plan.tasks.len() {
            plan.tasks.split_off(accepted_tasks)
        } else {
            Vec::new()
        };
        let plan_rotation = plan.options.rotation.clone();
        let mut queued: VecDeque<ScheduledTask> = plan
            .tasks
            .drain(..)
            .map(|mut request| {
                request.limits.execution_deadline_unix_ms = match (
                    request.limits.execution_deadline_unix_ms,
                    execution_deadline_unix_ms,
                ) {
                    (Some(task_deadline), Some(plan_deadline)) => {
                        Some(task_deadline.min(plan_deadline))
                    }
                    (Some(task_deadline), None) => Some(task_deadline),
                    (None, plan_deadline) => plan_deadline,
                };
                let rotation_policy = AgentTaskScheduleSupport::rotation_policy_for_request(
                    &request,
                    plan_rotation.as_ref(),
                );
                if let Some(policy) = rotation_policy.as_ref() {
                    AgentTaskScheduleSupport::apply_rotation_policy_limits(&mut request, policy);
                    // Backfill the initial attempt's model from the first entry
                    // so a configured model default is persisted before the run
                    // and finalization does not fail after publishing (#9013).
                    if let Some(entry) = policy.entries.first() {
                        AgentTaskScheduleSupport::apply_initial_rotation_entry_model(
                            &mut request,
                            entry,
                        );
                    }
                }
                let rotation_index = request
                    .metadata
                    .pointer("/provider_readiness_routing/next_rotation_index")
                    .and_then(serde_json::Value::as_u64)
                    .map(|index| index as usize)
                    .unwrap_or_else(|| {
                        rotation_policy.as_ref().map_or(0, |policy| {
                            AgentTaskScheduleSupport::initial_rotation_index(&request, policy)
                        })
                    });
                let rotation_transitions_used = request
                    .metadata
                    .pointer("/provider_readiness_routing/provider_rotations_used")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default() as usize;
                let readiness_skips = request
                    .metadata
                    .pointer("/provider_readiness_routing/skipped")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                ScheduledTask {
                    workspace_key: AgentTaskScheduleSupport::workspace_key(&request),
                    request,
                    resource_wait: None,
                    attempt: 1,
                    // The first matching entry describes this initial attempt,
                    // so a failure must advance to the next entry rather than
                    // immediately repeat the exhausted provider route.
                    rotation_index,
                    rotation_transitions_used,
                    rotation_attempts: Vec::new(),
                    readiness_skips: readiness_skips
                        .into_iter()
                        .filter_map(|value| serde_json::from_value(value).ok())
                        .collect(),
                    capacity_key: None,
                    candidate_artifacts: Vec::new(),
                    retry_attempts: Vec::new(),
                    task_base_sha: None,
                    adoption: None,
                    queued_at: Some(std::time::Instant::now()),
                    usage_cap_wait_until: None,
                }
            })
            .collect();
        let mut running: Vec<RunningTask> = Vec::new();
        // Providers this run has already learned are over their usage cap,
        // plus the reset time each carried. Shared across every task in this
        // plan so a fanout sibling skips a known-capped rotation entry
        // instead of spending its own execution rediscovering it (#13644).
        let mut usage_caps = crate::agent_task_provider::ProviderUsageCapRegistry::default();
        let mut outcomes = recovered_outcomes;
        let mut completed_by_task: HashMap<String, AgentTaskOutcome> = outcomes
            .iter()
            .map(|outcome| (outcome.task_id.clone(), outcome.clone()))
            .collect();
        let mut events = Vec::new();
        let execution_budget = plan.options.execution_budget.clone();
        // The retry policy is an operator-facing cap; the execution
        // budget adds a shared hard ceiling across retries and rotations.
        let retry_max_attempts = plan.options.retry.max_attempts;
        let (tx, rx) = mpsc::channel();
        let cancellation_tx = tx.clone();
        cancellation.on_cancel(Arc::new(move || {
            let _ = cancellation_tx.send(SchedulerEvent::Cancellation);
        }));
        let mut adaptive_decisions = Vec::new();
        let mut last_effective_concurrency = None;
        let candidate_completion = plan.options.candidate_completion;

        for task in &queued {
            events.push(event(
                &task.request.task_id,
                ControlPlaneState::Queued,
                1,
                None,
            ));
        }

        for request in blocked_tasks {
            blocked_count += 1;
            let message = format!(
                "task blocked by max_queue_depth={}",
                max_queue_depth.unwrap_or_default()
            );
            backpressure.push(AgentTaskBackpressureStatus {
                kind: "queue_depth".to_string(),
                message: message.clone(),
                task_id: Some(request.task_id.clone()),
            });
            events.push(event(
                &request.task_id,
                ControlPlaneState::Blocked,
                1,
                Some(message.clone()),
            ));
            outcomes.push(AgentTaskScheduleSupport::blocked_outcome(
                request.task_id,
                message,
            ));
        }

        while !queued.is_empty() || !running.is_empty() {
            if cancellation.is_cancelled() {
                // Running tasks hold child tokens, so they observed this cancel.
                AgentTaskScheduleSupport::cancel_queued(&mut queued, &mut outcomes, &mut events);
            }

            let adaptive_decision = adaptive_concurrency_decision(
                plan.options.adaptive_concurrency.as_ref(),
                max_concurrency,
                queued.len(),
                running.len(),
                &plan.options.resource_budget,
                active_resource_units(&running),
                last_effective_concurrency,
            );
            let effective_concurrency = adaptive_decision
                .as_ref()
                .map(|decision| decision.effective_concurrency)
                .unwrap_or(max_concurrency);
            if let Some(decision) = adaptive_decision {
                last_effective_concurrency = Some(decision.effective_concurrency);
                if adaptive_decisions
                    .last()
                    .map(|previous: &AgentTaskAdaptiveConcurrencyDecision| {
                        previous.action != decision.action
                            || previous.effective_concurrency != decision.effective_concurrency
                            || previous.reason != decision.reason
                    })
                    .unwrap_or(true)
                {
                    adaptive_decisions.push(decision);
                }
            }

            if effective_concurrency == 0 && running.is_empty() && !queued.is_empty() {
                while let Some(task) = queued.pop_front() {
                    let message = "adaptive concurrency paused dispatch".to_string();
                    AgentTaskScheduleSupport::block_and_record_scheduled_task(
                        &task,
                        "adaptive_concurrency",
                        message,
                        &mut backpressure,
                        &mut events,
                        &mut outcomes,
                        &mut blocked_count,
                    );
                }
                break;
            }

            while running.len() < effective_concurrency
                && !queued.is_empty()
                && !cancellation.is_cancelled()
            {
                let Some(next_index) = AgentTaskScheduleSupport::next_dispatchable_index(
                    &queued,
                    &running,
                    &plan.options.per_executor_concurrency,
                    &plan.options.per_model_concurrency,
                    &plan.options.resource_budget,
                ) else {
                    if let Some(wait) = earliest_usage_cap_wait(&queued) {
                        if running.is_empty() {
                            // Only cancellation can arrive while nothing runs;
                            // the loop head acts on it.
                            let _ = rx.recv_timeout(wait);
                        }
                        break;
                    }
                    if running.is_empty() {
                        if let Some(task) = queued.pop_front() {
                            let task_units =
                                task_resource_units(&task.request, &plan.options.resource_budget);
                            let max_active_units = plan
                                .options
                                .resource_budget
                                .max_active_units
                                .unwrap_or_default();
                            let message = format!(
                                "task requires resource_units={task_units} over max_active_units={max_active_units}"
                            );
                            AgentTaskScheduleSupport::block_and_record_scheduled_task(
                                &task,
                                "resource_budget",
                                message,
                                &mut backpressure,
                                &mut events,
                                &mut outcomes,
                                &mut blocked_count,
                            );
                            continue;
                        }
                        break;
                    }
                    if let Some(task) = queued.front_mut() {
                        AgentTaskScheduleSupport::record_resource_wait(
                            task,
                            &running,
                            &plan.options.resource_budget,
                            &mut events,
                        );
                    }
                    backpressure.push(AgentTaskBackpressureStatus {
                        kind: AgentTaskScheduleSupport::backpressure_kind(
                            &queued,
                            &running,
                            &plan.options.per_executor_concurrency,
                            &plan.options.per_model_concurrency,
                            &plan.options.resource_budget,
                        )
                        .to_string(),
                        message: "queued tasks are waiting for scheduler capacity".to_string(),
                        task_id: queued.front().map(|task| task.request.task_id.clone()),
                    });
                    break;
                };
                let mut scheduled = queued.remove(next_index).expect("queued task");
                if let Some(queued_at) = scheduled.queued_at.take() {
                    let waited_ms =
                        u64::try_from(queued_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                    scheduled.request.limits.execution_deadline_unix_ms = scheduled
                        .request
                        .limits
                        .execution_deadline_unix_ms
                        .map(|deadline| deadline.saturating_add(waited_ms));
                }
                let execution_deadline_unix_ms =
                    scheduled.request.limits.execution_deadline_unix_ms;
                if crate::agent_task_timeout::remaining_execution_deadline_ms(
                    execution_deadline_unix_ms,
                ) == Some(0)
                {
                    let outcome = execution_deadline_outcome(
                        scheduled.request.task_id.clone(),
                        execution_deadline_unix_ms.expect("checked deadline"),
                        "provider_readiness",
                    );
                    record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                    continue;
                }
                let rotation_policy_for_skip =
                    AgentTaskScheduleSupport::rotation_policy_for_request(
                        &scheduled.request,
                        plan_rotation.as_ref(),
                    );
                let usage_cap_skips = AgentTaskScheduleSupport::skip_capped_rotation_entries(
                    &mut scheduled,
                    rotation_policy_for_skip.as_ref(),
                    &usage_caps,
                    chrono::Utc::now(),
                    &|request| self.executor.provider_route_capacity_key(request),
                );
                for skip in &usage_cap_skips {
                    events.push(event(
                        &scheduled.request.task_id,
                        ControlPlaneState::Queued,
                        scheduled.attempt,
                        Some(format!(
                            "provider usage cap active: backend={} (selector={}) resets at {}; skipping without spending an attempt",
                            skip.backend,
                            skip.selector.as_deref().unwrap_or("<default>"),
                            skip.reset_at.to_rfc3339(),
                        )),
                    ));
                }
                // Every usable route is capped: wait for its known reset when
                // that lies inside the task's deadline instead of failing.
                let capped_reset_at = match rotation_policy_for_skip {
                    Some(_) => usage_cap_skips
                        .last()
                        .filter(|skip| skip.exhausted)
                        .map(|skip| skip.reset_at),
                    None => usage_caps.active(
                        &self
                            .executor
                            .provider_route_capacity_key(&scheduled.request),
                        chrono::Utc::now(),
                    ),
                };
                if let Some(reset_at) = capped_reset_at.filter(|reset_at| {
                    usage_cap_reset_within_deadline(*reset_at, execution_deadline_unix_ms)
                }) {
                    events.push(event(
                        &scheduled.request.task_id,
                        ControlPlaneState::Queued,
                        scheduled.attempt,
                        Some(format!(
                            "every usable provider route is usage capped; waiting for reset at {}",
                            reset_at.to_rfc3339()
                        )),
                    ));
                    scheduled.usage_cap_wait_until = Some(reset_at);
                    queued.push_back(scheduled);
                    continue;
                }
                if usage_cap_skips.last().is_some_and(|skip| skip.exhausted) {
                    let outcome = usage_cap_exhausted_outcome(
                        &scheduled,
                        &usage_cap_skips,
                        &execution_budget,
                    );
                    events.push(event(
                        &scheduled.request.task_id,
                        ControlPlaneState::Failed,
                        scheduled.attempt,
                        outcome.summary.clone(),
                    ));
                    record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                    continue;
                }
                for skip in usage_cap_skips {
                    scheduled.readiness_skips.push(ProviderRouteEvidence {
                        backend: skip.backend,
                        selector: skip.selector,
                        model: skip.model,
                        state: "usage_capped".to_string(),
                        reason: "known provider usage cap is active".to_string(),
                        reset_at: Some(skip.reset_at.to_rfc3339()),
                        classification: Some("capacity".to_string()),
                        retryable: true,
                        remediation: Some("wait for the provider usage cap to reset or switch account credentials".to_string()),
                        cache_identity: None,
                        provider_identity: None,
                        runtime_evidence: None,
                        checks: None,
                        diagnostic_data: None,
                    });
                }
                let readiness_policy = AgentTaskScheduleSupport::rotation_policy_for_request(
                    &scheduled.request,
                    plan_rotation.as_ref(),
                );
                loop {
                    if crate::agent_task_timeout::remaining_execution_deadline_ms(
                        execution_deadline_unix_ms,
                    ) == Some(0)
                    {
                        let outcome = execution_deadline_outcome(
                            scheduled.request.task_id.clone(),
                            execution_deadline_unix_ms.expect("checked deadline"),
                            "provider_readiness",
                        );
                        record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                        break;
                    }
                    let readiness = self.executor.provider_route_readiness(&scheduled.request);
                    if readiness.ready {
                        scheduled.capacity_key = readiness.capacity_key.or_else(|| {
                            Some(
                                self.executor
                                    .provider_route_capacity_key(&scheduled.request),
                            )
                        });
                        break;
                    }
                    let skip = readiness.evidence(&scheduled.request);
                    events.push(event(
                        &scheduled.request.task_id,
                        ControlPlaneState::Queued,
                        scheduled.attempt,
                        Some(format!(
                            "provider route unavailable: backend={}, model={}, state={}; skipping without spending an execution",
                            scheduled.request.executor.backend,
                            scheduled.request.executor.model().unwrap_or("not recorded"),
                            skip.state,
                        )),
                    ));
                    scheduled.readiness_skips.push(skip);
                    let Some(policy) = readiness_policy.as_ref() else {
                        let outcome =
                            provider_readiness_exhausted_outcome(&scheduled, &execution_budget);
                        record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                        break;
                    };
                    if scheduled.rotation_index >= policy.entries.len() {
                        let outcome =
                            provider_readiness_exhausted_outcome(&scheduled, &execution_budget);
                        record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                        break;
                    }
                    AgentTaskScheduleSupport::apply_rotation_entry(
                        &mut scheduled.request,
                        &policy.entries[scheduled.rotation_index],
                        policy,
                    );
                    scheduled.rotation_index += 1;
                    // Readiness routing is admission, not a paid provider
                    // rotation. Only a dispatched provider failure spends that
                    // budget.
                }
                if completed_by_task.contains_key(&scheduled.request.task_id) {
                    continue;
                }
                let mut request = scheduled.request;
                if let Some(services) = services.as_ref() {
                    services.bind_into(&mut request.inputs, &mut request.metadata);
                }
                let task_id = request.task_id.clone();
                if crate::agent_task_timeout::remaining_execution_deadline_ms(
                    execution_deadline_unix_ms,
                ) == Some(0)
                {
                    let outcome = execution_deadline_outcome(
                        task_id.clone(),
                        execution_deadline_unix_ms.expect("checked deadline"),
                        "materialization",
                    );
                    events.push(event(
                        &task_id,
                        ControlPlaneState::TimedOut,
                        scheduled.attempt,
                        outcome.summary.clone(),
                    ));
                    record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                    continue;
                }
                let source_identity_valid = request
                    .metadata
                    .get("cook_workspace_identity")
                    .map(|attestation| {
                        request.workspace.root.as_deref().is_some_and(|root| {
                            crate::agent_task_workspace_identity::workspace_matches_attestation(
                                Path::new(root),
                                attestation,
                            )
                        })
                    })
                    .unwrap_or(true);
                if !source_identity_valid {
                    let root = request.workspace.root.as_deref().unwrap_or("<missing>");
                    let outcome = committed_harvest_failure(
                        committed_harvest_preflight_outcome(task_id.clone()),
                        HarvestError::Git {
                            command: "verify Cook source workspace identity".to_string(),
                            cwd: Path::new(root).to_path_buf(),
                            message: "source workspace no longer matches its Cook admission identity attestation".to_string(),
                        },
                    );
                    events.push(event(
                        &task_id,
                        ControlPlaneState::Failed,
                        scheduled.attempt,
                        outcome.summary.clone(),
                    ));
                    record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                    continue;
                }
                let harvest_preflight = match prepare_committed_harvest(
                    &request,
                    derived_cook_baseline,
                    &self.harvest_context,
                ) {
                    Ok(preflight) => preflight,
                    Err(error) => {
                        record_harvest_setup_failure(
                            &task_id,
                            scheduled.attempt,
                            error,
                            &mut completed_by_task,
                            &mut outcomes,
                            &mut events,
                        );
                        continue;
                    }
                };
                let mut task_base_sha = scheduled
                    .task_base_sha
                    .clone()
                    .or(harvest_preflight.base_sha.clone());
                let source_workspace_root = request.workspace.root.clone();
                let mut source_provenance = harvest_preflight.source_provenance;
                let scratch = self.durable_lifecycle_store().and_then(|lifecycle_store| {
                    crate::controller_scratch::allocate_attempt_at(
                        &lifecycle_store.data_root(),
                        &scratch_run_id,
                        &plan.plan_id,
                        &request.task_id,
                        scheduled.attempt,
                    )
                    .map(|scratch| (scratch, lifecycle_store.data_root()))
                });
                let (scratch, data_root) = match scratch {
                    Ok(scratch) => scratch,
                    Err(error) => {
                        let outcome =
                            scratch_allocation_failure(task_id.clone(), error.to_string());
                        events.push(event(
                            &task_id,
                            ControlPlaneState::Failed,
                            scheduled.attempt,
                            outcome.summary.clone(),
                        ));
                        record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                        continue;
                    }
                };
                let attempt_workspace = match prepare_attempt_workspace_in_root(
                    &mut request,
                    task_base_sha.as_deref(),
                    harvest_preflight.candidate_baseline.as_ref(),
                    &scratch.path,
                    &data_root,
                ) {
                    Ok(workspace) => workspace,
                    Err(error) => {
                        let outcome = committed_harvest_failure(
                            committed_harvest_preflight_outcome(task_id.clone()),
                            error,
                        );
                        let _ =
                            release_scratch(&scratch, "attempt_workspace_setup_failed", &outcome);
                        events.push(event(
                            &task_id,
                            ControlPlaneState::Failed,
                            scheduled.attempt,
                            outcome.summary.clone(),
                        ));
                        record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                        continue;
                    }
                };
                if let Some(remote_head) =
                    request.metadata["cook_pr_head_resolution"]["remote_head"].as_str()
                {
                    task_base_sha = Some(remote_head.to_string());
                    let provenance = source_provenance.get_or_insert_with(|| serde_json::json!({}));
                    provenance["cook_pr_head_resolution"] =
                        request.metadata["cook_pr_head_resolution"].clone();
                }
                // Bind the attempt's base and Git registration to this durable
                // lease. Recorded here, at the producer, so a registration whose
                // directory later disappears can still be pruned by identity
                // (#10568) and terminal recovery bundles only the attempt's own
                // commits (#15052). A failure to record is not fatal: cleanup
                // reads the live worktree's own `.git` pointer first, and
                // recovery without a base bundles all of HEAD.
                if let Some(workspace) = attempt_workspace.as_ref() {
                    let _ = crate::controller_scratch::record_attempt_workspace(
                        &scratch,
                        workspace.root(),
                        workspace.base_sha(),
                    );
                }
                // The task base remains immutable when a retry checks out a candidate.
                if let Some(adoption) = scheduled.adoption.as_ref() {
                    if let Err(mut outcome) = validate_and_apply_candidate_adoption(
                        &request,
                        adoption,
                        task_base_sha.as_deref(),
                    ) {
                        outcome.task_id = task_id.clone();
                        let _ = release_scratch(&scratch, "candidate_adoption_failed", &outcome);
                        record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                        continue;
                    }
                }
                if let Some(root) = request.workspace.root.as_deref() {
                    request.executor.remap_workspace_root(root);
                }
                request
                    .executor
                    .set_runtime_tmpdir(scratch.path.to_string_lossy().as_ref());
                let executor_key = executor_key(&request);
                let executor = Arc::clone(&self.executor);
                let plan_id = plan.plan_id.clone();
                let task_timeout_ms = crate::agent_task_timeout::effective_provider_timeout_ms(
                    request.limits.timeout_ms.or(plan.options.timeout_ms),
                    request.limits.max_runtime_ms,
                );
                let task_timeout_ms = crate::agent_task_timeout::remaining_execution_deadline_ms(
                    request.limits.execution_deadline_unix_ms,
                )
                .map(|remaining| task_timeout_ms.min(remaining))
                .unwrap_or(task_timeout_ms);
                // The scheduler waits up to the CAP, not the base. The provider
                // runner owns the progress-aware decision to stop between the
                // two (#692 follow-up); a scheduler that cancelled at the base
                // would override every extension it granted.
                let task_cap_timeout_ms =
                    crate::agent_task_timeout::effective_provider_max_timeout_ms(
                        crate::agent_task_timeout::effective_provider_timeout_ms(
                            request.limits.timeout_ms.or(plan.options.timeout_ms),
                            request.limits.max_runtime_ms,
                        ),
                        request.limits.max_timeout_ms,
                    );
                let task_cap_timeout_ms =
                    crate::agent_task_timeout::remaining_execution_deadline_ms(
                        request.limits.execution_deadline_unix_ms,
                    )
                    .map(|remaining| task_cap_timeout_ms.min(remaining))
                    .unwrap_or(task_cap_timeout_ms)
                    .max(task_timeout_ms);
                request.limits.max_timeout_ms = Some(task_cap_timeout_ms);
                // The scheduler and provider must share one resolved budget.
                // Without this assignment an inherited/default timeout can
                // cancel the scheduler while the provider never sees the
                // actual amount of time it has left to finish cleanly.
                request.limits.timeout_ms = Some(task_timeout_ms);
                let tx = tx.clone();
                let attempt = scheduled.attempt;
                // A per-task token lets this task's deadline stop its provider
                // without cancelling the run.
                let task_cancellation = cancellation.child();
                let context = AgentTaskExecutionContext {
                    plan_id,
                    run_id: self.run_id.clone(),
                    attempt,
                    cancellation: task_cancellation.clone(),
                    lifecycle_store: self.durable_lifecycle_store().ok().cloned(),
                    provider_capacity_key: scheduled.capacity_key.clone(),
                    cook_attempt_scratch: request
                        .metadata
                        .get("cook_workspace_identity")
                        .map(|_| scratch.path.clone()),
                };

                // Assemble live operator context at the shared provider boundary,
                // not in a recovery-specific plan builder or immutable recipe.
                let feedback =
                    match crate::agent_task_feedback::prepare_request(&mut request, &context) {
                        Ok(feedback) => feedback,
                        Err(error) => {
                            let outcome =
                                scratch_allocation_failure(task_id.clone(), error.to_string());
                            let _ =
                                release_scratch(&scratch, "feedback_preparation_failed", &outcome);
                            record_completed_outcome(
                                &mut completed_by_task,
                                &mut outcomes,
                                outcome,
                            );
                            continue;
                        }
                    };

                if let Some(run_id) = self.run_id.as_deref() {
                    let reservation = self.durable_lifecycle_store().and_then(|store| {
                        store.reserve_provider_execution(run_id, &request, attempt)
                    });
                    match reservation {
                        Ok(crate::agent_task_lifecycle::ProviderExecutionReservation::Acquired) => {}
                        Ok(crate::agent_task_lifecycle::ProviderExecutionReservation::AlreadyReserved) => {
                            let outcome = scratch_allocation_failure(
                                task_id.clone(),
                                "provider execution was already reserved by an interrupted controller; reconcile the durable run instead of redispatching".to_string(),
                            );
                            let _ = release_scratch(&scratch, "provider_execution_already_reserved", &outcome);
                            events.push(event(&task_id, ControlPlaneState::Failed, attempt, outcome.summary.clone()));
                            record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                            continue;
                        }
                        Err(error) => {
                            let outcome = scratch_allocation_failure(
                            task_id.clone(),
                            format!(
                                "could not durably record provider execution: {}",
                                error.message
                            ),
                        );
                        let _ = release_scratch(
                            &scratch,
                            "provider_execution_persistence_failed",
                            &outcome,
                        );
                        events.push(event(
                            &task_id,
                            ControlPlaneState::Failed,
                            attempt,
                            outcome.summary.clone(),
                        ));
                        record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                        continue;
                        }
                    }
                }

                let resource_wait_message = scheduled.resource_wait.as_ref().map(|wait| {
                    format!(
                        "acquired exclusive resource '{}' after waiting {} ms; previous holder '{}'",
                        wait.key,
                        wait.started_at.elapsed().as_millis(),
                        wait.blocker_task_id
                    )
                });
                events.push(event(
                    &task_id,
                    ControlPlaneState::Running,
                    attempt,
                    resource_wait_message,
                ));
                running.push(RunningTask {
                    task_id: task_id.clone(),
                    request: request.clone(),
                    workspace_key: scheduled.workspace_key,
                    executor_key,
                    model_key: model_key(&request),
                    resource_units: task_resource_units(&request, &plan.options.resource_budget),
                    exclusive_resource_keys: AgentTaskScheduleSupport::exclusive_resource_keys(
                        &request,
                    ),
                    attempt,
                    started_at: Instant::now(),
                    timeout_ms: Some(task_cap_timeout_ms),
                    execution_deadline_unix_ms,
                    timeout_cancel_requested: false,
                    cancellation: task_cancellation,
                    rotation_index: scheduled.rotation_index,
                    rotation_transitions_used: scheduled.rotation_transitions_used,
                    rotation_attempts: scheduled.rotation_attempts,
                    readiness_skips: scheduled.readiness_skips,
                    provider_capacity_key: scheduled
                        .capacity_key
                        .unwrap_or_else(|| self.executor.provider_route_capacity_key(&request)),
                    candidate_artifacts: scheduled.candidate_artifacts,
                    retry_attempts: scheduled.retry_attempts,
                    source_workspace_root,
                    _attempt_workspace: attempt_workspace.clone(),
                    run_id: self.run_id.clone(),
                    artifact_root: self
                        .durable_lifecycle_store()
                        .ok()
                        .map(|store| store.artifact_root()),
                    artifact_nonce: uuid::Uuid::new_v4().to_string(),
                    task_base_sha,
                    source_provenance,
                    scratch: scratch.clone(),
                    adoption: scheduled.adoption,
                    join_handle: None,
                });

                // Re-bind the caller's notification route: it is thread-local,
                // so provider work dispatched here would otherwise run unrouted.
                let notification_route = homeboy_core::notification_route::capture();
                let join_handle = thread::spawn(move || {
                    notification_route.bind(|| {
                        let _attempt_workspace = attempt_workspace;
                        let outcome =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                let _timing =
                                    crate::agent_task_schedule::for_execution_timing(&context);
                                let _provider =
                                    homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                                        .into_guard("provider");
                                if let Some((store, cook_id, prepared)) = feedback {
                                    if let Err(error) = store.acknowledge_attempt(
                                        &cook_id,
                                        &prepared,
                                        context.run_id.as_deref(),
                                    ) {
                                        return scratch_allocation_failure(
                                            task_id.clone(),
                                            error.to_string(),
                                        );
                                    }
                                }
                                let mut request = request;
                                if request.executor.backend != "pi" {
                                    if let Err(error) =
                                        crate::agent_task_service::amend_non_live_prompt(
                                            &context,
                                            &mut request,
                                        )
                                    {
                                        return scratch_allocation_failure(
                                            task_id.clone(),
                                            error.to_string(),
                                        );
                                    }
                                }
                                executor.execute(request, context)
                            }))
                            .unwrap_or_else(|_| provider_worker_panic(task_id.clone()));
                        let _ = tx.send(SchedulerEvent::TaskResult(Box::new(TaskResult {
                            task_id,
                            attempt,
                            outcome,
                            scratch,
                            completed_at: Instant::now(),
                        })));
                    })
                });
                running
                    .last_mut()
                    .expect("running task inserted")
                    .join_handle = Some(join_handle);
            }

            AgentTaskScheduleSupport::cancel_expired_tasks(&mut running, &mut events);

            if running.is_empty() {
                continue;
            }

            // A cancelled task has no deadline left: its provider is being
            // terminated, and its result is awaited like any other.
            let wait_timeout = running
                .iter()
                .filter(|task| !task.timeout_cancel_requested)
                .filter_map(|task| {
                    task.timeout_ms.map(|ms| {
                        Duration::from_millis(ms).saturating_sub(task.started_at.elapsed())
                    })
                })
                .chain(earliest_usage_cap_wait(&queued))
                .min();
            match wait_timeout.map_or_else(
                || rx.recv().map_err(|_| None),
                |timeout| rx.recv_timeout(timeout).map_err(Some),
            ) {
                Ok(SchedulerEvent::Cancellation) => {
                    continue;
                }
                Ok(SchedulerEvent::TaskResult(result)) => {
                    if cancellation.is_cancelled() {
                        AgentTaskScheduleSupport::cancel_queued(
                            &mut queued,
                            &mut outcomes,
                            &mut events,
                        );
                    }
                    let running_task =
                        AgentTaskScheduleSupport::remove_running(&mut running, &result.task_id);
                    let Some(running_task) = running_task else {
                        continue;
                    };
                    debug_assert_eq!(result.scratch, running_task.scratch);
                    let mut running_task = running_task;
                    if let Some(join_handle) = running_task.join_handle.take() {
                        let _ = join_handle.join();
                    }
                    let mut outcome = result.outcome;
                    let provider_completed_at = result.completed_at;
                    attach_candidate_adoption_provenance(
                        &mut outcome,
                        running_task.adoption.as_ref(),
                    );
                    persist_resolved_provider_model_for_attempt(
                        &mut outcome,
                        &running_task.request,
                        !running_task.timeout_cancel_requested,
                    );
                    if let Some(run_id) = running_task.run_id.as_deref() {
                        let terminal_state = match outcome.status {
                            AgentTaskOutcomeStatus::Succeeded | AgentTaskOutcomeStatus::NoOp => {
                                "succeeded"
                            }
                            AgentTaskOutcomeStatus::Cancelled => "cancelled",
                            AgentTaskOutcomeStatus::Timeout => "timed_out",
                            AgentTaskOutcomeStatus::CandidateRecoverable => "candidate_recoverable",
                            _ if AgentTaskScheduleSupport::cargo_admission_refused(&outcome) => {
                                "admission_refused"
                            }
                            _ => "failed",
                        };
                        let terminal = self.durable_lifecycle_store().and_then(|store| {
                            // Persist before retry/rotation can discard this outcome.
                            // These identities came from harness response metadata,
                            // not dispatch model intent or the agent's review form.
                            if let Some(models) = outcome.metadata["served_models"].as_array() {
                                let models = models
                                    .iter()
                                    .filter_map(serde_json::Value::as_str)
                                    .map(str::to_string)
                                    .collect::<Vec<_>>();
                                store.mutate_record(run_id, |record| {
                                    record.record_served_models(models.clone())
                                })?;
                            }
                            store.record_provider_execution_terminal_with_model(
                                run_id,
                                &outcome.task_id,
                                result.attempt,
                                terminal_state,
                                outcome.selected_model(),
                            )
                        });
                        if let Err(error) = terminal {
                            outcome.status = AgentTaskOutcomeStatus::Failed;
                            outcome.failure_classification =
                                Some(AgentTaskFailureClassification::ExecutionFailed);
                            outcome.summary = Some(format!(
                                    "provider returned successfully but Homeboy could not durably record it: {}",
                                    error.message
                                ));
                            outcome.diagnostics.push(AgentTaskDiagnostic {
                                class: "agent_task.provider_execution_persistence_failed"
                                    .to_string(),
                                message: error.message,
                                data: serde_json::Value::Null,
                            });
                        }
                    }
                    if let (Some(run_id), Ok(store)) = (
                        running_task.run_id.as_deref(),
                        self.durable_lifecycle_store(),
                    ) {
                        let _ = crate::agent_task_lifecycle::record_cook_progress_in_store(
                            store,
                            run_id,
                            "harvesting",
                            result.attempt,
                            Some("provider exited; harvesting candidate"),
                        );
                    }
                    if let Err(error) = harvest_candidate_commit_in_store(
                        &mut outcome,
                        &running_task,
                        self.durable_lifecycle_store().ok(),
                    ) {
                        outcome = committed_harvest_failure(outcome, error);
                    }
                    // Harvest can add Homeboy-generated patch artifacts after the
                    // provider result was normalized. Keep their provenance tied
                    // to the same concrete model as the canonical outcome.
                    persist_resolved_provider_model_for_attempt(
                        &mut outcome,
                        &running_task.request,
                        !running_task.timeout_cancel_requested,
                    );
                    let outcome =
                        AgentTaskScheduleSupport::normalize_outcome(outcome, Some(&running_task));
                    let mut outcome = outcome;
                    // Timeout reconciliation can discover a patch written after
                    // the provider returned its incomplete result. Bind those
                    // late artifacts to this exact execution before selecting a
                    // recoverable candidate for promotion.
                    // Learn a usage cap this attempt surfaced so a later task
                    // in this same plan skips the same capped route instead of
                    // spending its own execution rediscovering it (#13644).
                    if let Some(reset_at) =
                        crate::agent_task_provider::reset_at_from_outcome(&outcome)
                    {
                        usage_caps.record(running_task.provider_capacity_key.clone(), reset_at);
                    }
                    self.executor.record_provider_outcome(
                        &running_task.request,
                        &running_task.provider_capacity_key,
                        &outcome,
                    );
                    // A fingerprinted, non-empty patch is a durable candidate.
                    // Let Cook admit and gate it before spending another full
                    // implementation-provider budget. Independent candidate
                    // tasks still follow the plan's candidate-completion policy;
                    // this only prevents sequential rotation of the same task.
                    //
                    // A supervisor-confirmed liveness timeout retains the same
                    // immutable candidate contract as a wall-clock timeout.
                    // Other provider-reported stalls still use explicit rotation
                    // adoption; generic error text is not timeout authority.
                    let provider_timed_out = outcome.diagnostics.iter().any(|diagnostic| {
                        matches!(
                            diagnostic.class.as_str(),
                            "agent_task.provider_timeout" | "agent_task.provider_liveness_timeout"
                        )
                    }) && matches!(
                        outcome.failure_classification,
                        Some(
                            AgentTaskFailureClassification::Timeout
                                | AgentTaskFailureClassification::Stalled
                        )
                    );
                    if provider_timed_out && outcome.outcome_candidate().is_some() {
                        outcome.status = AgentTaskOutcomeStatus::Timeout;
                        outcome.failure_classification =
                            Some(AgentTaskFailureClassification::Timeout);
                    }
                    let candidate_ready_for_convergence = outcome.failure_classification
                        != Some(AgentTaskFailureClassification::Stalled)
                        && outcome.outcome_candidate().is_some();
                    let cook_auth_blocked = running_task
                        .request
                        .metadata
                        .get("cook_workspace_identity")
                        .is_some()
                        && crate::agent_task_provider::credentials_rejected(&outcome);
                    let rotation_takes_over = !cook_auth_blocked
                        && !candidate_ready_for_convergence
                        && AgentTaskScheduleSupport::rotation_policy_for_request(
                            &running_task.request,
                            plan.options.rotation.as_ref(),
                        )
                        .is_some_and(|policy| {
                            let mut eligible = outcome.clone();
                            if running_task.timeout_cancel_requested {
                                eligible.status = AgentTaskOutcomeStatus::Timeout;
                                eligible.failure_classification =
                                    Some(AgentTaskFailureClassification::Timeout);
                            }
                            AgentTaskScheduleSupport::should_rotate_provider(
                                &eligible,
                                &policy,
                                running_task.rotation_index,
                                running_task.rotation_transitions_used,
                                result.attempt,
                                execution_budget.max_provider_executions,
                                execution_budget.max_provider_rotations,
                            )
                        });
                    if running_task.timeout_cancel_requested {
                        // Cancellation was requested at the deadline and this
                        // result proves the provider no longer owns the checkout.
                        // Harvest above is therefore race-free.
                        super::mark_timeout_workspace_candidates_incomplete(&mut outcome);
                        let recovered = outcome.outcome_candidate().is_some();
                        outcome.status = if recovered && !rotation_takes_over {
                            AgentTaskOutcomeStatus::CandidateRecoverable
                        } else {
                            AgentTaskOutcomeStatus::Timeout
                        };
                        outcome.failure_classification =
                            Some(AgentTaskFailureClassification::Timeout);
                        outcome.diagnostics.push(AgentTaskDiagnostic {
                            class: if running_task
                                .execution_deadline_unix_ms
                                .is_some_and(|deadline| {
                                    crate::agent_task_timeout::now_unix_ms() >= deadline
                                })
                            {
                                "agent_task.execution_deadline_exceeded".to_string()
                            } else {
                                "scheduler_timeout".to_string()
                            },
                            message: if recovered {
                                "provider exited after scheduler cancellation; a recoverable candidate patch was harvested".to_string()
                            } else {
                                "provider exited after scheduler cancellation at its deadline".to_string()
                            },
                            data: serde_json::json!({
                                "timeout_ms": running_task.timeout_ms,
                                "elapsed_ms": running_task.started_at.elapsed().as_millis() as u64,
                                "deadline_unix_ms": running_task.execution_deadline_unix_ms,
                                "remaining_budget_ms": running_task.execution_deadline_unix_ms.map(|deadline| deadline.saturating_sub(crate::agent_task_timeout::now_unix_ms())),
                                "completed_phase": "provider_execution",
                                "provider_backend": running_task.request.executor.backend,
                                "provider_model": running_task.request.executor.model(),
                                "candidate_recoverable": recovered,
                            }),
                        });
                        if recovered {
                            outcome.summary = Some(
                                "provider timed out after producing a recoverable candidate; promote the fingerprinted patch through controller gates".to_string(),
                            );
                        }
                    }
                    if candidate_ready_for_convergence
                        && outcome.status == AgentTaskOutcomeStatus::Timeout
                    {
                        super::mark_timeout_workspace_candidates_incomplete(&mut outcome);
                        outcome.status = AgentTaskOutcomeStatus::CandidateRecoverable;
                        outcome.summary = Some(
                            "provider reported a timeout after producing a recoverable candidate; promote the fingerprinted patch through controller gates".to_string(),
                        );
                        outcome.diagnostics.push(AgentTaskDiagnostic {
                            class: "agent_task.provider_timeout_recoverable_candidate".to_string(),
                            message: "a fingerprinted, non-empty patch was retained from a provider-reported timeout".to_string(),
                            data: serde_json::json!({
                                "required_validation": ["fresh_review", "deterministic_gates"],
                            }),
                        });
                    }
                    AgentTaskScheduleSupport::classify_provider_timeout_without_progress(
                        &mut outcome,
                    );
                    // A free stall re-run is not a funded execution: budgets
                    // see only the attempts the plan paid for.
                    let free_reruns = stall_reruns(&running_task.retry_attempts);
                    let retry_allowed = !cook_auth_blocked
                        && !AgentTaskScheduleSupport::rotation_preempts_retry(
                            &outcome,
                            rotation_takes_over,
                        )
                        && AgentTaskScheduleSupport::should_retry(
                            &outcome,
                            result.attempt.saturating_sub(free_reruns),
                            execution_budget.max_same_provider_retries,
                            execution_budget.max_provider_executions,
                            retry_max_attempts,
                            retry_budget_total,
                            retry_budget_used,
                            &plan.options.retry.retryable_failure_classifications,
                        );
                    // An explicit classification opt-in may retry a failed
                    // provider in a clean workspace while reset_attempt_request
                    // retains its patch. Default policy still stops for review;
                    // terminal recovery still happens after retry exhaustion.
                    let explicit_retry_allowed = retry_allowed
                        && !plan
                            .options
                            .retry
                            .retryable_failure_classifications
                            .is_empty();
                    if !rotation_takes_over && !explicit_retry_allowed {
                        AgentTaskScheduleSupport::preserve_base_bound_patch_after_provider_failure(
                            &mut outcome,
                        );
                    }
                    let state = crate::agent_task_schedule::from_outcome_status(outcome.status);
                    events.push(event(
                        &outcome.task_id,
                        state,
                        result.attempt,
                        outcome.summary.clone(),
                    ));
                    // A liveness stall or a rate limit before any candidate
                    // exists is transient: re-run it once on the same route,
                    // outside the execution budget, before it can settle the
                    // task. Plans with another route rotate instead.
                    let stall_rerun = !retry_allowed
                        && !rotation_takes_over
                        && free_reruns == 0
                        && matches!(
                            outcome.failure_classification,
                            Some(
                                AgentTaskFailureClassification::Stalled
                                    | AgentTaskFailureClassification::RateLimited
                            )
                        )
                        && outcome.outcome_candidate().is_none();
                    // A capped route with a known reset inside the deadline is
                    // temporary capacity: requeue it free and hold it queued
                    // until that reset (`#20437`).
                    let usage_cap_wait_until = crate::agent_task_provider::reset_at_from_outcome(
                        &outcome,
                    )
                    .filter(|reset_at| {
                        !rotation_takes_over
                            && outcome.outcome_candidate().is_none()
                            && usage_cap_reset_within_deadline(
                                *reset_at,
                                running_task.execution_deadline_unix_ms,
                            )
                    });
                    let usage_cap_wait = usage_cap_wait_until.is_some();
                    if (retry_allowed || stall_rerun || usage_cap_wait)
                        && outcome.status != AgentTaskOutcomeStatus::CandidateRecoverable
                    {
                        let timeout_compaction = matches!(
                            outcome.failure_classification,
                            Some(
                                AgentTaskFailureClassification::Timeout
                                    | AgentTaskFailureClassification::ProviderTimeoutNoProgress
                            )
                        )
                        .then_some("timeout");
                        let authorization = cleanup_attempt_workspace(
                            &mut outcome,
                            &running_task,
                            timeout_compaction,
                        );
                        release_and_compact_attempt_workspace(
                            &result.scratch,
                            "retry",
                            &mut outcome,
                            &running_task,
                            authorization,
                        );
                        let mut retry_evidence = retry_attempt_evidence(&outcome, &running_task);
                        if usage_cap_wait {
                            retry_evidence[USAGE_CAP_WAIT] = true.into();
                        } else if stall_rerun {
                            retry_evidence[STALL_RERUN] = true.into();
                        } else {
                            retry_budget_used += 1;
                        }
                        let mut retry_attempts = running_task.retry_attempts;
                        retry_attempts.push(retry_evidence);
                        let (mut request, candidate_artifacts) = reset_attempt_request(
                            running_task.request,
                            running_task.source_workspace_root,
                            running_task.candidate_artifacts,
                            &outcome,
                            true,
                        );
                        request.parent_plan_id = Some(plan.plan_id.clone());
                        let next_attempt = result.attempt + 1;
                        events.push(event(
                            &request.task_id,
                            ControlPlaneState::Queued,
                            next_attempt,
                            Some(match usage_cap_wait_until {
                                Some(reset_at) => format!(
                                    "provider usage capped; retry queued, waiting for reset at {}",
                                    reset_at.to_rfc3339()
                                ),
                                None => "retry queued".to_string(),
                            }),
                        ));
                        queued.push_back(ScheduledTask {
                            workspace_key: AgentTaskScheduleSupport::workspace_key(&request),
                            request,
                            resource_wait: None,
                            attempt: next_attempt,
                            rotation_index: running_task.rotation_index,
                            rotation_transitions_used: running_task.rotation_transitions_used,
                            rotation_attempts: running_task.rotation_attempts,
                            readiness_skips: running_task.readiness_skips,
                            capacity_key: None,
                            candidate_artifacts,
                            retry_attempts,
                            task_base_sha: running_task.task_base_sha,
                            adoption: running_task.adoption,
                            queued_at: None,
                            usage_cap_wait_until,
                        });
                        continue;
                    }
                    let rotation_policy = AgentTaskScheduleSupport::rotation_policy_for_request(
                        &running_task.request,
                        plan.options.rotation.as_ref(),
                    );
                    if !cook_auth_blocked && !candidate_ready_for_convergence {
                        if let Some(policy) = &rotation_policy {
                            if AgentTaskScheduleSupport::should_rotate_provider(
                                &outcome,
                                policy,
                                running_task.rotation_index,
                                running_task.rotation_transitions_used,
                                result.attempt,
                                execution_budget.max_provider_executions,
                                execution_budget.max_provider_rotations,
                            ) {
                                let authorization = cleanup_attempt_workspace(
                                    &mut outcome,
                                    &running_task,
                                    Some("provider_rotation"),
                                );
                                release_and_compact_attempt_workspace(
                                    &result.scratch,
                                    "provider_rotation",
                                    &mut outcome,
                                    &running_task,
                                    authorization,
                                );
                                let mut rotation_attempts = running_task.rotation_attempts.clone();
                                rotation_attempts.push(
                                    AgentTaskScheduleSupport::rotation_attempt_record(
                                        &running_task.request,
                                        &outcome,
                                        result.attempt,
                                        running_task.rotation_index,
                                    ),
                                );
                                let entry = &policy.entries[running_task.rotation_index];
                                let adoption = match entry.adoption.as_ref() {
                                    Some(template) => {
                                        match select_candidate_adoption(
                                            template,
                                            outcome.outcome_candidate(),
                                            &running_task,
                                        ) {
                                            Ok(adoption) => Some(adoption),
                                            Err(message) => {
                                                let mut outcome = outcome;
                                                outcome.diagnostics.push(AgentTaskDiagnostic {
                                                    class: "agent_task.candidate_adoption"
                                                        .to_string(),
                                                    message,
                                                    data: serde_json::Value::Null,
                                                });
                                                record_completed_outcome(
                                                    &mut completed_by_task,
                                                    &mut outcomes,
                                                    outcome,
                                                );
                                                continue;
                                            }
                                        }
                                    }
                                    None => None,
                                };
                                let (mut request, candidate_artifacts) = reset_attempt_request(
                                    running_task.request,
                                    running_task.source_workspace_root,
                                    running_task.candidate_artifacts,
                                    &outcome,
                                    false,
                                );
                                if request.metadata["model_selection"]["requested"].is_null() {
                                    if !request.metadata.is_object() {
                                        request.metadata = serde_json::json!({});
                                    }
                                    request.metadata["model_selection"]["requested"] =
                                        serde_json::json!(request.executor.model());
                                }
                                AgentTaskScheduleSupport::apply_rotation_entry(
                                    &mut request,
                                    entry,
                                    policy,
                                );
                                request.parent_plan_id = Some(plan.plan_id.clone());
                                let next_attempt = result.attempt + 1;
                                events.push(event(
                                &request.task_id,
                                ControlPlaneState::Queued,
                                next_attempt,
                                Some(format!(
                                    "provider rotation queued: entry {} of {}; backend={}, model={}",
                                    running_task.rotation_index + 1,
                                    policy.entries.len(),
                                    request.executor.backend,
                                    request.executor.model().unwrap_or("not recorded")
                                )),
                            ));
                                queued.push_back(ScheduledTask {
                                    workspace_key: AgentTaskScheduleSupport::workspace_key(
                                        &request,
                                    ),
                                    request,
                                    resource_wait: None,
                                    attempt: next_attempt,
                                    rotation_index: running_task.rotation_index + 1,
                                    rotation_transitions_used: running_task
                                        .rotation_transitions_used
                                        + 1,
                                    rotation_attempts,
                                    readiness_skips: running_task.readiness_skips,
                                    capacity_key: None,
                                    candidate_artifacts,
                                    retry_attempts: running_task.retry_attempts,
                                    task_base_sha: running_task.task_base_sha,
                                    adoption,
                                    queued_at: None,
                                    usage_cap_wait_until: None,
                                });
                                continue;
                            }
                        }
                    }
                    #[expect(
                        clippy::redundant_locals,
                        reason = "the branch deliberately shadows its pre-retry outcome before terminal mutation"
                    )]
                    let mut outcome = outcome;
                    cleanup_attempt_workspace(&mut outcome, &running_task, None);
                    append_unique_artifacts(
                        &mut outcome.artifacts,
                        running_task.candidate_artifacts,
                    );
                    // A prior provider rotation may have captured a base-bound
                    // patch before this terminal provider failure. Decide
                    // recoverability after merging that retained evidence so the
                    // controller can promote the canonical candidate through its
                    // normal gates.
                    AgentTaskScheduleSupport::preserve_base_bound_patch_after_provider_failure(
                        &mut outcome,
                    );
                    // Captured before the loop consumes the vector; this is the
                    // same-provider retry count the budget diagnostic needs.
                    let same_provider_retries_used =
                        running_task.retry_attempts.len() - free_reruns as usize;
                    for retry_attempt in running_task.retry_attempts {
                        outcome.diagnostics.push(AgentTaskDiagnostic {
                            class: "agent_task.retry_attempt".to_string(),
                            message: "previous retry attempt failed; its diagnostics and patch evidence are retained".to_string(),
                            data: retry_attempt,
                        });
                    }
                    if !running_task.rotation_attempts.is_empty() {
                        let mut rotation_attempts = running_task.rotation_attempts.clone();
                        rotation_attempts.push(AgentTaskScheduleSupport::rotation_attempt_record(
                            &running_task.request,
                            &outcome,
                            result.attempt,
                            running_task.rotation_index,
                        ));
                        AgentTaskScheduleSupport::attach_rotation_evidence(
                            &mut outcome,
                            &rotation_attempts,
                        );
                        AgentTaskScheduleSupport::attach_rotation_exhaustion_diagnostic(
                            &mut outcome,
                            &rotation_attempts,
                        );
                    }
                    AgentTaskScheduleSupport::attach_readiness_skip_evidence(
                        &mut outcome,
                        &running_task.readiness_skips,
                    );
                    AgentTaskScheduleSupport::attach_execution_budget_evidence(
                        &mut outcome,
                        &execution_budget,
                        result.attempt,
                        running_task.rotation_transitions_used,
                        same_provider_retries_used,
                    );
                    let _ = release_scratch(
                        &result.scratch,
                        if running_task.timeout_cancel_requested {
                            "scheduler_timeout_completion"
                        } else {
                            terminal_reason(&outcome, cancellation.is_cancelled())
                        },
                        &outcome,
                    );
                    if let Some(run_id) = running_task.run_id.as_deref() {
                        let _ = self.durable_lifecycle_store().and_then(|store| {
                            store.record_provider_execution_cleanup_elapsed(
                                run_id,
                                &outcome.task_id,
                                result.attempt,
                                provider_completed_at.elapsed().as_millis() as u64,
                            )
                        });
                    }
                    record_completed_outcome(&mut completed_by_task, &mut outcomes, outcome);
                    if candidate_completion == AgentTaskCandidateCompletionPolicy::FirstGreen
                        && outcomes.last().is_some_and(|outcome| {
                            outcome.status == AgentTaskOutcomeStatus::Succeeded
                        })
                    {
                        let selected_task_id = outcomes
                            .last()
                            .expect("selected candidate outcome")
                            .task_id
                            .clone();
                        if let Some(selected) = outcomes.last_mut() {
                            if !selected.metadata.is_object() {
                                selected.metadata = serde_json::json!({});
                            }
                            selected.metadata["candidate_selection"] = serde_json::json!({
                                "policy": "first_green",
                                "selected_task_id": selected_task_id,
                                "promotion_action": "promote_selected_candidate_only",
                            });
                        }
                        AgentTaskScheduleSupport::cancel_queued(
                            &mut queued,
                            &mut outcomes,
                            &mut events,
                        );
                        AgentTaskScheduleSupport::stop_unselected_candidates(
                            &mut running,
                            &mut outcomes,
                            &mut events,
                            self.durable_lifecycle_store().ok(),
                        );
                        break;
                    }
                }
                Err(Some(mpsc::RecvTimeoutError::Timeout)) => {}
                Err(Some(mpsc::RecvTimeoutError::Disconnected)) | Err(None) => break,
            }
        }

        postprocess::run_postprocess_steps(
            &plan,
            self.run_id.as_deref(),
            &mut outcomes,
            &mut events,
            &cancellation,
        );

        let artifact_lineage =
            AgentTaskScheduleSupport::artifact_lineage(&outcomes, &plan.artifact_outputs);
        let child_runs = child_runs_for_outcomes(&outcomes);
        let artifact_bindings = artifact_bindings_for_outcomes(&outcomes);

        if candidate_completion == AgentTaskCandidateCompletionPolicy::WaitAll {
            if let Some(selected) = outcomes
                .iter_mut()
                .find(|outcome| outcome.status == AgentTaskOutcomeStatus::Succeeded)
            {
                if !selected.metadata.is_object() {
                    selected.metadata = serde_json::json!({});
                }
                selected.metadata["candidate_selection"] = serde_json::json!({
                    "policy": "wait_all",
                    "selected_task_id": selected.task_id,
                    "promotion_action": "promote_selected_candidate_only",
                });
            }
        }

        let services = services
            .map(|services| {
                services.cleanup(if cancellation.is_cancelled() {
                    "cancelled"
                } else {
                    "terminal"
                })
            })
            .unwrap_or_default();
        for outcome in &mut outcomes {
            if !outcome.metadata.is_object() {
                outcome.metadata = serde_json::json!({});
            }
            outcome.metadata["managed_services"] =
                serde_json::to_value(&services).unwrap_or(serde_json::Value::Null);
        }
        AgentTaskAggregate {
            schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: plan.plan_id,
            totals: AgentTaskAggregateTotals::from_outcomes(
                total_tasks + plan.postprocess_steps.len(),
                &outcomes,
            ),
            queue: AgentTaskScheduleSupport::queue_status(
                max_concurrency,
                plan.options.max_tasks,
                plan.options.max_queue_depth,
                blocked_count,
                &outcomes,
                &plan.options.per_executor_concurrency,
                &plan.options.per_model_concurrency,
                &plan.options.resource_budget,
                plan.options.adaptive_concurrency.as_ref(),
                &adaptive_decisions,
                &backpressure,
                retry_budget_total.map(|budget| budget.saturating_sub(retry_budget_used)),
            ),
            outcomes,
            events,
            artifact_lineage,
            child_runs,
            artifact_bindings,
        }
    }
}

#[cfg(test)]
pub(crate) fn persist_resolved_provider_model(
    outcome: &mut AgentTaskOutcome,
    request: &AgentTaskRequest,
) {
    persist_resolved_provider_model_for_attempt(outcome, request, true);
}

fn persist_resolved_provider_model_for_attempt(
    outcome: &mut AgentTaskOutcome,
    request: &AgentTaskRequest,
    provider_execution_identity_available: bool,
) {
    // A second normalization pass runs after patch harvest. Once the first pass
    // supplied a configured fallback in `metadata.model`, retain the original
    // runtime-report boundary instead of mistaking that fallback for a report.
    let provider_reported = outcome.metadata["model_identity"]["provider_reported"]
        .as_str()
        .filter(|model| !model.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            (!outcome.metadata["model_identity"].is_object())
                .then(|| outcome.selected_model().map(str::to_string))
                .flatten()
        })
        .or_else(|| {
            provider_execution_identity_available
                .then(|| provider_run_result_model(outcome))
                .flatten()
        });
    let requested = request.metadata["model_selection"]["requested"]
        .as_str()
        .filter(|model| !model.trim().is_empty())
        .map(str::to_string);
    let resolved = request
        .executor
        .model()
        .filter(|model| !model.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            request.metadata["model_selection"]["selected"]
                .as_str()
                .filter(|model| !model.trim().is_empty())
                .map(str::to_string)
        });
    // A runtime report is execution fact. When the runtime omits it, the
    // dispatch-selected model is the only concrete identity available.
    let actual = provider_reported.clone().or_else(|| resolved.clone());
    if !outcome.metadata.is_object() {
        outcome.metadata = serde_json::json!({});
    }
    let metadata = outcome
        .metadata
        .as_object_mut()
        .expect("outcome metadata object");
    // Keep each authority distinct: dispatch intent, selected runtime, and the
    // provider's response must never overwrite one another.
    metadata.insert(
        "model_identity".to_string(),
        serde_json::json!({
            "requested": requested,
            "attempted": resolved,
            "candidate_producing": provider_reported,
            // Retained for consumers of the previous outcome metadata shape.
            "resolved": resolved,
            "provider_reported": provider_reported,
            "actual": actual,
        }),
    );
    if let Some(actual) = actual {
        metadata.insert("model".to_string(), serde_json::json!(actual));
    }
    let actual = outcome.selected_model().map(str::to_string);
    for artifact in &mut outcome.artifacts {
        if artifact.kind != "patch" && artifact.role.as_deref() != Some("patch") {
            continue;
        }
        if !artifact.metadata.is_object() {
            artifact.metadata = serde_json::json!({});
        }
        artifact.metadata["provider_model"] = serde_json::json!(actual);
    }
}

/// Provider adapters may retain their runtime identity inside the generic
/// provider run-result envelope instead of copying it to outcome metadata.
/// That is still execution evidence, including for a timeout whose candidate
/// is recovered from the attempt workspace.
fn provider_run_result_model(outcome: &AgentTaskOutcome) -> Option<String> {
    [
        outcome
            .outputs
            .pointer("/provider_run_result/metadata/model"),
        outcome.outputs.pointer("/provider_run_result/model"),
        outcome
            .metadata
            .pointer("/provider_run_result/metadata/model"),
        outcome.metadata.pointer("/provider_run_result/model"),
    ]
    .into_iter()
    .filter_map(|value| value.and_then(serde_json::Value::as_str))
    .map(str::trim)
    .find(|model| !model.is_empty())
    .map(str::to_string)
}

#[derive(Debug, Clone)]
pub(super) struct ScheduledTask {
    pub(super) request: AgentTaskRequest,
    pub(super) workspace_key: Option<String>,
    pub(super) resource_wait: Option<ResourceWait>,
    pub(super) attempt: u32,
    /// Rotation entries already consumed for this task (0 = original executor).
    pub(super) rotation_index: usize,
    /// Provider-route transitions already consumed, including readiness skips.
    pub(super) rotation_transitions_used: usize,
    /// Ordered evidence for prior dispatch attempts under a rotation policy.
    pub(super) rotation_attempts: Vec<AgentTaskProviderRotationAttempt>,
    /// Ordered routes rejected before dispatch; these consume no execution.
    pub(super) readiness_skips: Vec<ProviderRouteEvidence>,
    pub(super) capacity_key: Option<String>,
    /// Patch candidates produced by earlier retry or rotation attempts.
    pub(super) candidate_artifacts: Vec<AgentTaskArtifact>,
    /// Structured diagnostics retained from failed retries before finalization.
    pub(super) retry_attempts: Vec<serde_json::Value>,
    /// Captured before the first provider execution and reused by every sibling.
    pub(super) task_base_sha: Option<String>,
    pub(super) adoption: Option<AgentTaskCandidateAdoption>,
    /// When a first attempt entered the scheduler queue. Its execution
    /// deadline starts at spawn, so the queued interval is returned to it
    /// once, when it leaves the queue (#19213). Retries carry `None`: their
    /// deadline already started at the first spawn.
    pub(super) queued_at: Option<std::time::Instant>,
    /// Every route this task may use is capped; it stays queued until this
    /// known reset, which lies inside its execution deadline (`#20437`).
    pub(super) usage_cap_wait_until: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug)]
pub(super) struct RunningTask {
    pub(super) task_id: String,
    pub(super) request: AgentTaskRequest,
    pub(super) workspace_key: Option<String>,
    pub(super) executor_key: String,
    pub(super) model_key: Option<String>,
    pub(super) resource_units: u32,
    pub(super) exclusive_resource_keys: Vec<String>,
    pub(super) attempt: u32,
    pub(super) started_at: Instant,
    pub(super) timeout_ms: Option<u64>,
    pub(super) execution_deadline_unix_ms: Option<u64>,
    /// Deadline cancellation has been sent; harvesting waits for TaskResult.
    pub(super) timeout_cancel_requested: bool,
    /// This task's provider cancellation, linked to the run's token.
    pub(super) cancellation: AgentTaskCancellationToken,
    /// Rotation entries already consumed for this task (0 = original executor).
    pub(super) rotation_index: usize,
    pub(super) rotation_transitions_used: usize,
    /// Ordered evidence for prior dispatch attempts under a rotation policy.
    pub(super) rotation_attempts: Vec<AgentTaskProviderRotationAttempt>,
    pub(super) readiness_skips: Vec<ProviderRouteEvidence>,
    pub(super) provider_capacity_key: String,
    pub(super) candidate_artifacts: Vec<AgentTaskArtifact>,
    /// Structured diagnostics retained from failed retries before finalization.
    pub(super) retry_attempts: Vec<serde_json::Value>,
    /// The caller-managed workspace used for preflight and as the clean base
    /// for each isolated provider dispatch.
    pub(super) source_workspace_root: Option<String>,
    /// Dropping the final owner removes this detached checkout. The executor
    /// thread holds a clone so timeout finalization cannot race provider I/O.
    pub(super) _attempt_workspace: Option<Arc<AttemptWorkspace>>,
    pub(super) run_id: Option<String>,
    pub(super) artifact_root: Option<std::path::PathBuf>,
    pub(super) artifact_nonce: String,
    /// Workspace HEAD captured immediately before the executor runs. It bounds
    /// any committed patch candidate to this dispatch attempt.
    pub(super) task_base_sha: Option<String>,
    /// Verified source identity for snapshot-backed candidate artifacts.
    pub(super) source_provenance: Option<serde_json::Value>,
    pub(super) scratch: crate::controller_scratch::ControllerScratchAllocation,
    pub(super) adoption: Option<AgentTaskCandidateAdoption>,
    pub(super) join_handle: Option<thread::JoinHandle<()>>,
}

#[derive(Debug, Clone)]
pub(super) struct ResourceWait {
    pub(super) key: String,
    pub(super) blocker_task_id: String,
    pub(super) started_at: Instant,
}

struct TaskResult {
    task_id: String,
    attempt: u32,
    outcome: AgentTaskOutcome,
    scratch: crate::controller_scratch::ControllerScratchAllocation,
    /// Captured by the provider worker before controller-owned artifact work.
    completed_at: Instant,
}

pub(super) fn artifact_root_for_running(running: &RunningTask) -> Result<PathBuf, HarvestError> {
    if let Some(root) = running.artifact_root.as_ref() {
        return Ok(root.clone());
    }
    #[cfg(test)]
    {
        Ok(running.scratch.path.clone())
    }
    #[cfg(not(test))]
    {
        homeboy_core::artifacts::root().map_err(|error| HarvestError::ArtifactDirectory {
            path: Path::new("<artifact-root>").to_path_buf(),
            message: error.message,
        })
    }
}

/// Marks the retry evidence of the one free re-run a liveness stall or rate
/// limit gets.
const STALL_RERUN: &str = "stall_rerun";

/// Marks a requeue that waits out a known usage-cap reset; free like a stall
/// re-run.
const USAGE_CAP_WAIT: &str = "usage_cap_wait";

/// Requeues the plan did not pay for: stall re-runs and usage-cap waits.
fn stall_reruns(retry_attempts: &[serde_json::Value]) -> u32 {
    retry_attempts
        .iter()
        .filter(|attempt| attempt[STALL_RERUN] == true || attempt[USAGE_CAP_WAIT] == true)
        .count() as u32
}

/// Whether a capped route may wait for its reset: only when the reset lands
/// before the task's execution deadline, so the wait never outlives the task.
fn usage_cap_reset_within_deadline(
    reset_at: chrono::DateTime<chrono::Utc>,
    execution_deadline_unix_ms: Option<u64>,
) -> bool {
    execution_deadline_unix_ms.is_some_and(|deadline| {
        u64::try_from(reset_at.timestamp_millis()).is_ok_and(|reset_ms| reset_ms < deadline)
    })
}

/// Time until the earliest queued usage-cap reset, if any task is waiting.
fn earliest_usage_cap_wait(queued: &VecDeque<ScheduledTask>) -> Option<Duration> {
    let now = chrono::Utc::now();
    queued
        .iter()
        .filter_map(|task| task.usage_cap_wait_until)
        .filter(|until| *until > now)
        .min()
        .map(|until| (until - now).to_std().unwrap_or_default())
}

fn retry_attempt_evidence(outcome: &AgentTaskOutcome, running: &RunningTask) -> serde_json::Value {
    serde_json::json!({
        "attempt": running.attempt,
        "status": outcome.status,
        "failure_classification": outcome.failure_classification,
        "summary": outcome.summary,
        "diagnostics": outcome.diagnostics,
        "artifacts": outcome.artifacts,
        "candidate": outcome.candidate,
        "evidence_refs": outcome.evidence_refs,
    })
}

pub(super) fn release_scratch(
    allocation: &crate::controller_scratch::ControllerScratchAllocation,
    reason: &str,
    outcome: &AgentTaskOutcome,
) -> homeboy_core::Result<()> {
    crate::controller_scratch::release_attempt(
        allocation,
        reason,
        serde_json::json!({
        "task_id": outcome.task_id,
        "status": outcome.status,
        "outcome": outcome,
        }),
    )
}

/// A clean attempt is unregistered from Git before its enclosing scratch lease
/// is released. Dirty, unpushed, and indeterminate checkouts remain registered
/// for lifecycle cleanup instead of being force-removed.
fn cleanup_attempt_workspace(
    outcome: &mut AgentTaskOutcome,
    running: &RunningTask,
    compaction_reason: Option<&str>,
) -> Option<RecoverableCommitProof> {
    let Some(workspace) = &running._attempt_workspace else {
        return None;
    };
    if let Err(error) = workspace.cleanup() {
        if let Some(reason) = compaction_reason {
            match recoverable_commit_proof(outcome, running, workspace) {
                Ok(proof) => return Some(proof.with_reason(reason)),
                Err(refusal) => outcome.diagnostics.push(AgentTaskDiagnostic {
                    class: "agent_task.attempt_workspace_compaction_refused".to_string(),
                    message: format!("attempt workspace retained: compact recovery proof refused: {refusal}"),
                    data: serde_json::json!({ "outcome": "refused", "reason": reason, "refusal_reason": refusal, "path": running.request.workspace.root }),
                }),
            }
        }
        outcome.diagnostics.push(AgentTaskDiagnostic {
            class: "agent_task.attempt_workspace_retained".to_string(),
            message: format!("attempt workspace retained for lifecycle cleanup: {error}"),
            data: serde_json::json!({
                "path": running.request.workspace.root,
                "reason": "dirty_unpushed_or_unknown",
            }),
        });
    }
    None
}

struct RecoverableCommitProof {
    candidate: crate::agent_task::AgentTaskCandidate,
    reason: String,
}

impl RecoverableCommitProof {
    fn with_reason(mut self, reason: &str) -> Self {
        self.reason = reason.to_string();
        self
    }
}

/// Persist terminal evidence before a force removal. A successful release is
/// also the durable authorization a later controller-scratch cleanup rechecks
/// if the process stops between these two operations.
fn release_and_compact_attempt_workspace(
    allocation: &crate::controller_scratch::ControllerScratchAllocation,
    reason: &str,
    outcome: &mut AgentTaskOutcome,
    running: &RunningTask,
    authorization: Option<RecoverableCommitProof>,
) {
    let Some(authorization) = authorization else {
        let _ = release_scratch(allocation, reason, outcome);
        return;
    };
    let evidence = serde_json::json!({
        "task_id": outcome.task_id,
        "status": outcome.status,
        "outcome": outcome,
        "compaction_authorization": {
            "outcome": "authorized",
            "reason": authorization.reason,
            "candidate": authorization.candidate,
        },
    });
    match crate::controller_scratch::release_attempt_with_compaction_authorization(
        allocation, reason, evidence,
    ) {
        Ok(()) => {
            let Some(workspace) = &running._attempt_workspace else {
                return;
            };
            match workspace.cleanup_verified_recoverable_patch() {
                Ok(()) => outcome.diagnostics.push(AgentTaskDiagnostic {
                    class: "agent_task.attempt_workspace_compacted".to_string(),
                    message: "attempt checkout was compacted after durable authorization and exact patch verification".to_string(),
                    data: serde_json::json!({
                        "outcome": "compacted",
                        "reason": authorization.reason,
                        "path": running.request.workspace.root,
                        "candidate": authorization.candidate,
                    }),
                }),
                Err(error) => outcome.diagnostics.push(AgentTaskDiagnostic {
                    class: "agent_task.attempt_workspace_compaction_refused".to_string(),
                    message: format!("attempt workspace retained after durable authorization: {error}"),
                    data: serde_json::json!({ "outcome": "refused", "reason": authorization.reason, "refusal_reason": "worktree_remove_failed", "path": running.request.workspace.root }),
                }),
            }
        }
        Err(error) => outcome.diagnostics.push(AgentTaskDiagnostic {
            class: "agent_task.attempt_workspace_compaction_refused".to_string(),
            message: format!("attempt workspace retained because durable compaction authorization could not be persisted: {}", error.message),
            data: serde_json::json!({ "outcome": "refused", "reason": authorization.reason, "refusal_reason": "authorization_persistence_failed", "path": running.request.workspace.root }),
        }),
    }
}

fn recoverable_commit_proof(
    outcome: &AgentTaskOutcome,
    running: &RunningTask,
    workspace: &AttemptWorkspace,
) -> Result<RecoverableCommitProof, String> {
    let candidate = outcome
        .outcome_candidate()
        .ok_or("no immutable candidate")?;
    crate::agent_task_promotion::validate_candidate_commit(workspace.root(), candidate)
        .map_err(|error| error.message)?;
    crate::agent_task_candidate_tree::validate_immutable_candidate_tree(
        workspace.root(),
        &candidate.candidate_sha,
    )
    .map_err(|error| error.message)?;
    let reference = format!(
        "{}{}",
        super::harvest::CANDIDATE_REF_PREFIX,
        homeboy_core::paths::sanitize_path_segment(
            running.run_id.as_deref().unwrap_or("unrecorded-run")
        )
    );
    if run_git_trimmed(workspace.root(), &["rev-parse", &reference])
        .map_err(|error| format!("{error:?}"))?
        != candidate.candidate_sha
    {
        return Err("candidate is not pinned to its producing run".to_string());
    }
    Ok(RecoverableCommitProof {
        candidate: candidate.clone(),
        reason: String::new(),
    })
}

fn terminal_reason(outcome: &AgentTaskOutcome, cancelled: bool) -> &'static str {
    if cancelled || outcome.status == AgentTaskOutcomeStatus::Cancelled {
        "cancelled"
    } else if outcome.status == AgentTaskOutcomeStatus::Timeout {
        "provider_timeout"
    } else if matches!(
        outcome.status,
        AgentTaskOutcomeStatus::Succeeded | AgentTaskOutcomeStatus::NoOp
    ) {
        "succeeded"
    } else {
        "provider_failure"
    }
}

fn scratch_allocation_failure(task_id: String, error: String) -> AgentTaskOutcome {
    AgentTaskOutcome {
        task_id,
        status: AgentTaskOutcomeStatus::Failed,
        summary: Some(format!("could not allocate provider scratch root: {error}")),
        failure_classification: Some(AgentTaskFailureClassification::ExecutionFailed),
        diagnostics: vec![AgentTaskDiagnostic {
            class: "agent_task.controller_scratch_allocation_failed".to_string(),
            message: error,
            data: serde_json::Value::Null,
        }],
        ..Default::default()
    }
}

fn attach_pre_dispatch_attempt_history(outcome: &mut AgentTaskOutcome, scheduled: &ScheduledTask) {
    for retry_attempt in &scheduled.retry_attempts {
        outcome.diagnostics.push(AgentTaskDiagnostic {
            class: "agent_task.retry_attempt".to_string(),
            message:
                "previous retry attempt failed; its diagnostics and patch evidence are retained"
                    .to_string(),
            data: retry_attempt.clone(),
        });
    }
    if !scheduled.rotation_attempts.is_empty() {
        AgentTaskScheduleSupport::attach_rotation_evidence(outcome, &scheduled.rotation_attempts);
        AgentTaskScheduleSupport::attach_rotation_exhaustion_diagnostic(
            outcome,
            &scheduled.rotation_attempts,
        );
    }
}

/// Terminal outcome for a task whose entire reachable rotation chain is
/// presently over its usage cap. Built without ever dispatching a provider,
/// so no attempt is spent chasing a provider Homeboy already knows will
/// refuse the request (#13644). The diagnostic names every skipped entry and
/// the earliest reset time so the reason for the failure is legible without
/// spelunking provider output.
fn usage_cap_exhausted_outcome(
    scheduled: &ScheduledTask,
    skipped: &[UsageCapSkip],
    budget: &AgentTaskExecutionBudget,
) -> AgentTaskOutcome {
    let earliest_reset_at = skipped
        .iter()
        .map(|skip| skip.reset_at)
        .min()
        .unwrap_or_else(chrono::Utc::now);
    let mut outcome = AgentTaskOutcome {
        task_id: scheduled.request.task_id.clone(),
        status: AgentTaskOutcomeStatus::Failed,
        summary: Some(format!(
            "every configured provider rotation entry is presently over its usage cap; earliest reset at {}",
            earliest_reset_at.to_rfc3339()
        )),
        failure_classification: Some(AgentTaskFailureClassification::RateLimited),
        diagnostics: vec![AgentTaskDiagnostic {
            class: "agent_task.provider_usage_cap_exhausted".to_string(),
            message: format!(
                "no rotation entry is dispatchable; earliest usage-cap reset at {}",
                earliest_reset_at.to_rfc3339()
            ),
            data: serde_json::json!({
                "earliest_reset_at": earliest_reset_at.to_rfc3339(),
                "skipped": skipped.iter().map(|skip| serde_json::json!({
                    "backend": skip.backend,
                    "selector": skip.selector,
                    "model": skip.model,
                    "reset_at": skip.reset_at.to_rfc3339(),
                })).collect::<Vec<_>>(),
            }),
        }],
        ..Default::default()
    };
    attach_pre_dispatch_attempt_history(&mut outcome, scheduled);
    AgentTaskScheduleSupport::attach_execution_budget_evidence(
        &mut outcome,
        budget,
        scheduled.attempt.saturating_sub(1),
        scheduled.rotation_transitions_used,
        scheduled.retry_attempts.len(),
    );
    outcome
}

/// Name every skipped route and the readiness evidence that skipped it. The
/// generic "unavailable from cached readiness evidence" summary sent #20281's
/// operator hunting for stale cache when each route had a fresh, specific
/// failure (a Pi launcher that could not start on the runner).
fn readiness_exhaustion_summary(skips: &[ProviderRouteEvidence]) -> String {
    let routes = skips
        .iter()
        .map(|skip| {
            format!(
                "{}{} ({}: {})",
                skip.backend,
                skip.model
                    .as_deref()
                    .map(|model| format!(" {model}"))
                    .unwrap_or_default(),
                skip.state,
                skip.reason,
            )
        })
        .collect::<Vec<_>>();
    if routes.is_empty() {
        return "all configured provider routes were skipped before dispatch".to_string();
    }
    format!(
        "all {} configured provider route(s) failed readiness before dispatch: {}",
        routes.len(),
        routes.join("; ")
    )
}

/// The summary plus the first route's remediation, so the diagnostic says how
/// to recover without a second lookup.
fn readiness_exhaustion_message(skips: &[ProviderRouteEvidence]) -> String {
    let summary = readiness_exhaustion_summary(skips);
    match skips.iter().find_map(|skip| skip.remediation.as_deref()) {
        Some(remediation) => format!("{summary}. Remediation: {remediation}"),
        None => summary,
    }
}

fn provider_readiness_exhausted_outcome(
    scheduled: &ScheduledTask,
    budget: &AgentTaskExecutionBudget,
) -> AgentTaskOutcome {
    let classifications = scheduled
        .readiness_skips
        .iter()
        .filter_map(|skip| skip.classification.as_deref())
        .fold(Vec::new(), |mut classifications, classification| {
            if !classifications.contains(&classification) {
                classifications.push(classification);
            }
            classifications
        });
    let retryable = scheduled.readiness_skips.iter().any(|skip| skip.retryable);
    let failure_classification = if classifications.contains(&"timeout") {
        AgentTaskFailureClassification::Timeout
    } else if classifications.contains(&"capacity") {
        AgentTaskFailureClassification::RateLimited
    } else if classifications.contains(&"transient_failure") {
        AgentTaskFailureClassification::Transient
    } else if classifications.contains(&"account") {
        AgentTaskFailureClassification::ProviderAccountBlocked
    } else if classifications.contains(&"auth_failure") {
        AgentTaskFailureClassification::ProviderCredentialsExhausted
    } else if classifications.contains(&"capability") {
        AgentTaskFailureClassification::CapabilityMissing
    } else {
        AgentTaskFailureClassification::Provider
    };
    let capability_only = !classifications.is_empty()
        && classifications
            .iter()
            .all(|classification| *classification == "capability");
    let route_diagnostic = scheduled.readiness_skips.iter().find_map(|route| {
        let class = match route.diagnostic_data.as_ref()? {
            ProviderRouteDiagnosticData::ProviderMissing { .. } => "agent_task.provider_missing",
            ProviderRouteDiagnosticData::ProviderSelectorMismatch { .. } => {
                "agent_task.provider_selector_mismatch"
            }
            ProviderRouteDiagnosticData::ProviderCapabilityUnavailable { .. } => return None,
        };
        Some((route, class))
    });
    let diagnostic_class = if let Some((_, class)) = route_diagnostic {
        class
    } else if capability_only {
        "agent_task.provider_capability_unavailable"
    } else {
        "agent_task.provider_readiness_routes_exhausted"
    };
    let diagnostic_data =
        if let Some(data) = route_diagnostic.and_then(|(route, _)| route.diagnostic_data.clone()) {
            serde_json::to_value(data).unwrap_or(serde_json::Value::Null)
        } else if capability_only {
            serde_json::json!({
                "layer": "provider",
                "required_capabilities": scheduled.request.executor.required_capabilities,
                "skipped": scheduled.readiness_skips,
                "classifications": classifications.clone(),
                "retryable": retryable,
            })
        } else {
            serde_json::json!({
                "skipped": scheduled.readiness_skips,
                "classifications": classifications.clone(),
                "retryable": retryable,
            })
        };
    let mut outcome = AgentTaskOutcome {
        task_id: scheduled.request.task_id.clone(),
        status: if failure_classification == AgentTaskFailureClassification::Timeout {
            AgentTaskOutcomeStatus::Timeout
        } else {
            AgentTaskOutcomeStatus::ProviderError
        },
        summary: Some(
            route_diagnostic
                .map(|(route, _)| route)
                .map(|route| route.reason.clone())
                .unwrap_or_else(|| readiness_exhaustion_summary(&scheduled.readiness_skips)),
        ),
        failure_classification: Some(failure_classification),
        diagnostics: vec![AgentTaskDiagnostic {
            class: diagnostic_class.to_string(),
            message: route_diagnostic
                .map(|(route, _)| route)
                .map(|route| route.reason.clone())
                .unwrap_or_else(|| readiness_exhaustion_message(&scheduled.readiness_skips)),
            data: diagnostic_data,
        }],
        ..Default::default()
    };
    if !outcome.metadata.is_object() {
        outcome.metadata = serde_json::json!({});
    }
    outcome.metadata["provider_readiness_exhaustion"] = serde_json::json!({
        "classifications": classifications,
        "retryable": retryable,
    });
    attach_pre_dispatch_attempt_history(&mut outcome, scheduled);
    AgentTaskScheduleSupport::attach_readiness_skip_evidence(
        &mut outcome,
        &scheduled.readiness_skips,
    );
    AgentTaskScheduleSupport::attach_execution_budget_evidence(
        &mut outcome,
        budget,
        scheduled.attempt.saturating_sub(1),
        scheduled.rotation_transitions_used,
        scheduled.retry_attempts.len(),
    );
    outcome
}

fn provider_worker_panic(task_id: String) -> AgentTaskOutcome {
    AgentTaskOutcome {
        task_id,
        status: AgentTaskOutcomeStatus::Failed,
        summary: Some("provider worker panicked".to_string()),
        failure_classification: Some(AgentTaskFailureClassification::ExecutionFailed),
        diagnostics: vec![AgentTaskDiagnostic {
            class: "agent_task.provider_worker_panicked".to_string(),
            message: "provider worker panicked before returning an outcome".to_string(),
            data: serde_json::Value::Null,
        }],
        ..Default::default()
    }
}

fn execution_deadline_outcome(
    task_id: String,
    deadline_unix_ms: u64,
    completed_phase: &str,
) -> AgentTaskOutcome {
    AgentTaskOutcome {
        task_id,
        status: AgentTaskOutcomeStatus::Timeout,
        summary: Some("agent-task execution deadline expired before provider dispatch".to_string()),
        failure_classification: Some(AgentTaskFailureClassification::Timeout),
        diagnostics: vec![AgentTaskDiagnostic {
            class: "agent_task.execution_deadline_exceeded".to_string(),
            message: format!(
                "the total execution deadline expired during {completed_phase}; no further work will be started"
            ),
            data: serde_json::json!({
                "deadline_unix_ms": deadline_unix_ms,
                "remaining_budget_ms": 0,
                "completed_phase": completed_phase,
            }),
        }],
        ..Default::default()
    }
}

fn reset_attempt_request(
    mut request: AgentTaskRequest,
    source_workspace_root: Option<String>,
    candidate_artifacts: Vec<AgentTaskArtifact>,
    outcome: &AgentTaskOutcome,
    carry_candidate: bool,
) -> (AgentTaskRequest, Vec<AgentTaskArtifact>) {
    if let (Some(attempt_root), Some(source_root)) = (
        request.workspace.root.clone(),
        source_workspace_root.clone(),
    ) {
        remap_workspace_config(
            &mut request.executor.config,
            Path::new(&attempt_root),
            Path::new(&source_root),
        );
    }
    request.workspace.root = source_workspace_root;
    // A same-provider retry resumes from the previous attempt's candidate
    // commit. A provider rotation never inherits implicitly: it starts from
    // the base candidate tree unless its rotation entry opted into adoption,
    // which the scheduler applies through the explicit adoption path.
    if !carry_candidate {
        if let Some(attempt) = request.workspace.attempt.as_mut() {
            attempt.adoption = None;
        }
    }
    if let (true, Some(attempt), Some(candidate)) = (
        carry_candidate,
        request.workspace.attempt.as_mut(),
        outcome.outcome_candidate(),
    ) {
        attempt.adoption = Some(crate::agent_task::AgentTaskCandidateAdoption {
            source_attempt: attempt.identity.clone(),
            candidate: candidate.clone(),
            provider_backend: request.executor.backend.clone(),
            provider_model: request.executor.model().map(str::to_string),
            decision: "retry previous candidate commit".to_string(),
        });
    }
    (request, candidate_artifacts)
}

enum SchedulerEvent {
    TaskResult(Box<TaskResult>),
    Cancellation,
}

/// Record a finalized outcome in the completed-by-task index and the ordered
/// outcomes list. Shared by the scheduler's dependency-block, dependency-render,
/// and task-completion paths to keep recording behavior identical.
fn record_completed_outcome(
    completed_by_task: &mut HashMap<String, AgentTaskOutcome>,
    outcomes: &mut Vec<AgentTaskOutcome>,
    outcome: AgentTaskOutcome,
) {
    completed_by_task.insert(outcome.task_id.clone(), outcome.clone());
    outcomes.push(outcome);
}

fn record_harvest_setup_failure(
    task_id: &str,
    attempt: u32,
    error: HarvestError,
    completed_by_task: &mut HashMap<String, AgentTaskOutcome>,
    outcomes: &mut Vec<AgentTaskOutcome>,
    events: &mut Vec<AgentTaskProgressEvent>,
) {
    let outcome =
        committed_harvest_failure(committed_harvest_preflight_outcome(task_id.into()), error);
    events.push(event(
        task_id,
        ControlPlaneState::Failed,
        attempt,
        outcome.summary.clone(),
    ));
    record_completed_outcome(completed_by_task, outcomes, outcome);
}

fn child_runs_for_outcomes(outcomes: &[AgentTaskOutcome]) -> Vec<AgentTaskChildRun> {
    outcomes
        .iter()
        .filter_map(|outcome| {
            let run_id = child_run_id(outcome)?;
            Some(AgentTaskChildRun {
                task_id: outcome.task_id.clone(),
                run_id,
                state: crate::agent_task_schedule::from_outcome_status(outcome.status),
                provider: outcome
                    .metadata
                    .get("provider")
                    .or_else(|| outcome.metadata.pointer("/provider_handle/backend"))
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string),
                metadata: child_run_metadata(outcome),
            })
        })
        .collect()
}

fn artifact_bindings_for_outcomes(
    outcomes: &[AgentTaskOutcome],
) -> Vec<AgentTaskArtifactRunBinding> {
    outcomes
        .iter()
        .filter_map(|outcome| child_run_id(outcome).map(|run_id| (outcome, run_id)))
        .flat_map(|(outcome, run_id)| {
            outcome
                .artifacts
                .iter()
                .map(move |artifact| AgentTaskArtifactRunBinding {
                    task_id: outcome.task_id.clone(),
                    run_id: run_id.clone(),
                    artifact_id: artifact.id.clone(),
                    kind: artifact.kind.clone(),
                    name: artifact.name.clone(),
                    path: artifact.path.clone(),
                    url: artifact.url.clone(),
                    sha256: artifact.sha256.clone(),
                })
        })
        .collect()
}

fn child_run_id(outcome: &AgentTaskOutcome) -> Option<String> {
    first_non_empty_json_string([
        outcome.metadata.get("child_run_id"),
        outcome.metadata.get("run_id"),
        crate::agent_task_lifecycle::legacy_remote_run_id(&outcome.metadata),
        outcome.metadata.get("provider_run_id"),
        outcome.metadata.pointer("/provider_handle/provider_run_id"),
        outcome.outputs.pointer("/provider_run_result/run_id"),
        outcome.outputs.pointer("/provider_run_result/id"),
    ])
}

fn child_run_metadata(outcome: &AgentTaskOutcome) -> serde_json::Value {
    let mut metadata = serde_json::Map::new();
    for key in ["provider", "provider_handle", "provider_handles"] {
        if let Some(value) = outcome.metadata.get(key) {
            metadata.insert(key.to_string(), value.clone());
        }
    }
    serde_json::Value::Object(metadata)
}

fn first_non_empty_json_string<'a>(
    values: impl IntoIterator<Item = Option<&'a serde_json::Value>>,
) -> Option<String> {
    values.into_iter().flatten().find_map(|value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    })
}
