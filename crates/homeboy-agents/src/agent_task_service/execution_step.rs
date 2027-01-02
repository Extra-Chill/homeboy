//! Agents-owned execution outbox. Submission inputs are frozen by the lifecycle
//! writer, never reconstructed by the daemon draining the outbox.
use homeboy_lifecycle_contract::RunExecutionState;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use homeboy_core::daemon::orchestration::WorkIntentReceipt;
use homeboy_core::daemon::step_job::{self, StepJobRequest, StepPlacement, StepWait};
use homeboy_core::observation::{WorkIntent, WorkIntentRetry};
use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_task_lifecycle::run_owner::OwnerLiveness;
use crate::agent_task_lifecycle::{
    AgentTaskLifecycleStore, AgentTaskRunRecord, DetachedAdmission, ExecutionScheduling,
    SealedWrite,
};
use crate::agent_task_scheduler::AgentTaskPlan;

pub const EXECUTION_STEP_KIND: &str = "agent-task-execution-step";
pub const EXECUTION_STEP_CONSUMER: &str = "agent-task.execution-step";
const SCHEMA: &str = "homeboy/agent-task-execution-step/v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryPreparation {
    pub cook_id: String,
    pub source_run_id: String,
    pub attempt: u32,
    pub replaces_source_attempt: bool,
    /// Digest of the source's immutable recipe attempt, not a mutable status row.
    pub source_recipe_revision: String,
    pub plan: AgentTaskPlan,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionStepMode {
    Recovery {
        step: super::CookRecoveryStep,
        overrides: super::CookRecoveryOverrides,
        /// Operator replacements for a regate step (#17802).
        #[serde(default, skip_serializing_if = "super::CookRegateInputs::is_empty")]
        regate: super::CookRegateInputs,
    },
    Admission {
        admission_request: Value,
    },
    QueuedRun {
        retry_preparation: Option<RetryPreparation>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionStepIntent {
    pub schema: String,
    pub intent_id: String,
    pub run_id: String,
    pub subject_id: String,
    pub epoch: u64,
    pub recovery_attempt: u32,
    pub superseded_intent_id: Option<String>,
    pub not_before: Option<String>,
    pub runner: Option<String>,
    pub mode: ExecutionStepMode,
    pub step: StepJobRequest,
}

/// CLI supplies normal parsing and Lab transport; all intent/lifecycle decisions
/// remain in this service. A transport validates workspace input before claim.
pub trait ExecutionStepTransport {
    fn admission(&self, argv: Vec<String>, runner: Option<String>) -> Result<i32>;
    /// Run one admission and return the Cook report it printed with its exit
    /// code. A failed admission's structured report (`failure_context`,
    /// `primary_failure`) is the cause the execution-step child publishes
    /// instead of a bare nonzero exit (#19411). Transports that cannot observe
    /// the report return `Value::Null`.
    fn admission_reported(
        &self,
        argv: Vec<String>,
        runner: Option<String>,
    ) -> Result<(Value, i32)> {
        self.admission(argv, runner).map(|code| (Value::Null, code))
    }
    /// Run one admitted recovery step, returning the step's own report with
    /// its exit code. The report carries the step's declared failure, which
    /// the execution-step child must publish as its cause.
    fn recovery(
        &self,
        _run_id: &str,
        _step: &super::CookRecoveryStep,
        _overrides: &super::CookRecoveryOverrides,
        _regate: &super::CookRegateInputs,
    ) -> Result<(Value, i32)> {
        Err(invalid("transport does not support recovery"))
    }
    fn queued_preflight(
        &self,
        _record: &AgentTaskRunRecord,
        _plan: &mut AgentTaskPlan,
        _intent: &ExecutionStepIntent,
    ) -> Result<()> {
        Ok(())
    }
    fn dispatch_queued(
        &self,
        _record: &AgentTaskRunRecord,
        _plan: &AgentTaskPlan,
        _intent: &ExecutionStepIntent,
    ) -> Result<Option<i32>> {
        Ok(None)
    }
}

impl ExecutionStepIntent {
    pub fn parse(payload: &Value) -> Result<Self> {
        let intent: Self = serde_json::from_value(payload.clone())
            .map_err(|error| invalid(format!("invalid execution intent: {error}")))?;
        if intent.schema != SCHEMA
            || crate::agent_task_lifecycle::sanitize_run_id(&intent.subject_id) != intent.subject_id
            || intent.epoch == 0
            || intent.run_id != intent.subject_id
            || intent.intent_id
                != intent_id(&intent.subject_id, intent.epoch, intent.recovery_attempt)
            || intent.step.key != intent.intent_id
            || intent.step.terminal_consumer != EXECUTION_STEP_CONSUMER
            || intent.step.linked_durable_run_id.as_deref() != Some(intent.subject_id.as_str())
            || intent.step.wait.not_before != intent.not_before
            || intent.step.wait.runner_eligible != intent.runner
            || intent.step.args != step_args(&intent.intent_id)
        {
            return Err(invalid("execution intent envelope does not match its step"));
        }
        intent.step.submission()?;
        Ok(intent)
    }

    pub fn authorizes(&self, record: &AgentTaskRunRecord) -> bool {
        record.run_id == self.subject_id
            && (matches!(self.mode, ExecutionStepMode::Recovery { .. })
                || record.state() == RunExecutionState::Queued)
            && record
                .execution_scheduling()
                .is_some_and(|scheduling| scheduling.epoch == self.epoch)
            && record.current_execution_intent_id() == Some(self.intent_id.as_str())
            // A cancelled detached handoff parent is fenced.
            && !(record.state() == RunExecutionState::Cancelled
                && record.detached_handoff().is_some())
    }

    pub fn work_intent(&self) -> Result<WorkIntent> {
        let payload = serde_json::to_value(self)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        Self::parse(&payload)?;
        Ok(WorkIntent {
            id: self.intent_id.clone(),
            run_id: self.run_id.clone(),
            kind: EXECUTION_STEP_KIND.into(),
            version: 1,
            retry: None,
            payload,
        })
    }
}

fn intent_id(subject: &str, epoch: u64, recovery_attempt: u32) -> String {
    format!("agent-task-exec:{subject}:{epoch}:{recovery_attempt}")
}

fn step_args(intent_id: &str) -> Vec<String> {
    ["agent-task", "execution-step", "--intent-id", intent_id]
        .map(str::to_string)
        .to_vec()
}

/// Step environments carry the lifecycle roots that admitted them.
fn store_from_step_env(step: &StepJobRequest) -> Option<AgentTaskLifecycleStore> {
    let root = |name| step.env.public_env.get(name).map(std::path::PathBuf::from);
    Some(AgentTaskLifecycleStore::new(
        homeboy_core::paths::PathRoots::new(
            root("HOMEBOY_CONFIG_ROOT")?,
            root("HOMEBOY_DATA_DIR")?,
            root("HOMEBOY_ARTIFACT_ROOT")?,
        ),
    ))
}

fn deterministic_failure(
    error: &Error,
    delivery: &step_job::StepTerminalDelivery,
) -> crate::agent_task_lifecycle::AgentTaskTransition {
    crate::agent_task_lifecycle::AgentTaskTransition::TerminateExecutionStep {
        outcome: RunExecutionState::Failed,
        scheduling: None,
        failure: homeboy_core::redaction::redact_json(&json!({
            "message": diagnostic_root_cause(&json!({"message": error.message, "details": error.details}))
                .unwrap_or_else(|| error.message.clone()),
            "code": error.code.as_str(), "details": error.details,
            "job_id": delivery.job_id, "step_key": delivery.key, "classification": "deterministic",
        })),
    }
}

/// The operator-facing cause of a step error. A generic class message such as
/// `IO error` is extended with its recorded context and OS error, so diagnose
/// and summary name the real cause, e.g.
/// `IO error: spawn step program /path: No such file or directory` (#18844).
pub(crate) fn diagnostic_root_cause(diagnostic: &Value) -> Option<String> {
    let message = diagnostic.get("message").and_then(Value::as_str)?;
    let mut cause = message.to_string();
    for detail in ["context", "error"] {
        if let Some(text) = [&diagnostic["details"], &diagnostic["data"]]
            .into_iter()
            .find_map(|details| details[detail].as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty() && !cause.contains(*text))
        {
            cause = format!("{cause}: {text}");
        }
    }
    Some(cause)
}

fn invalid(message: impl Into<String>) -> Error {
    Error::validation_invalid_argument("execution_intent", message, None, None)
}

fn deterministic_store_error(error: &Error) -> bool {
    matches!(
        error.code,
        homeboy_core::ErrorCode::ValidationInvalidArgument
            | homeboy_core::ErrorCode::InternalJsonError
    )
}

type RunnerWaitTarget = dyn Fn() -> Result<Option<String>> + Send + Sync;
static RUNNER_WAIT_TARGET: OnceLock<Arc<RunnerWaitTarget>> = OnceLock::new();

/// Transport inventory adapter. Selection of a configured target is captured at
/// admission; the outbox scheduler never queries mutable runner configuration.
pub fn register_execution_step_runner_target(target: Arc<RunnerWaitTarget>) {
    let _ = RUNNER_WAIT_TARGET.set(target);
}

/// Prepare explicit work for the next lifecycle transaction. The store consumes
/// the private draft before serializing the record, leaving only the fence.
pub(crate) fn prepare_execution_intent(
    store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    write: &SealedWrite,
    not_before: Option<String>,
) -> Result<()> {
    let scheduling = record.execution_scheduling().cloned().unwrap_or_default();
    let epoch = scheduling
        .epoch
        .checked_add(1)
        .ok_or_else(|| invalid("execution scheduling epoch exhausted"))?;
    let id = intent_id(&record.run_id, epoch, 0);
    let previous = current_execution_intent(store, record)?;
    let admission = record.unmaterialized_admission().cloned();
    let mode =
        if let Some(admission) = &admission {
            ExecutionStepMode::Admission {
                admission_request: admission.binding.clone(),
            }
        } else {
            ExecutionStepMode::QueuedRun {
                retry_preparation: record.execution_step().retry_preparation.clone().or_else(
                    || {
                        previous.as_ref().and_then(|intent| match &intent.mode {
                            ExecutionStepMode::QueuedRun { retry_preparation } => {
                                retry_preparation.clone()
                            }
                            _ => None,
                        })
                    },
                ),
            }
        };
    let retry_placement = record
        .retry_lineage()
        .and_then(|lineage| lineage.cook_placement.clone())
        .unwrap_or_default();
    let local = admission
        .as_ref()
        .is_some_and(|admission| admission.binding["placement"]["requested"] == "local")
        || retry_placement["kind"] == "local";
    let retry_runner = retry_placement["runner_id"]
        .as_str()
        .filter(|runner| !runner.is_empty() && *runner != "local");
    // Historical recipes recorded only `kind: lab`, without an admitted
    // runner. Keep their existing runtime-generation recovery behavior.
    let runner = if retry_placement["kind"] == "lab" && retry_runner.is_some() {
        retry_runner.map(str::to_string)
    } else if local {
        None
    } else {
        admission
            .as_ref()
            .and_then(crate::agent_task_lifecycle::UnmaterializedAdmission::runner_ref)
            .or_else(|| {
                record
                    .execution_placement_decision()
                    .and_then(|decision| decision.runner.as_ref())
                    .map(|runner| runner.runner_id.as_str())
            })
            .filter(|runner| *runner != "local")
            .map(str::to_string)
    };
    let runner = if runner.is_none() && admission.is_some() && !local {
        RUNNER_WAIT_TARGET
            .get()
            .map(|target| target())
            .transpose()?
            .flatten()
    } else {
        runner
    };
    let not_before = not_before.or_else(|| {
        (admission.is_some() && !local && runner.is_none())
            .then(|| (chrono::Utc::now() + chrono::Duration::seconds(15)).to_rfc3339())
    });
    let (program, cwd, mut env) = if let Some(previous) = &previous {
        (
            // Re-resolve: a program recorded by a replaced binary carries
            // Linux's ` (deleted)` suffix and cannot be spawned (#18844).
            homeboy_core::daemon::step_job::launchable_step_program(&previous.step.program),
            previous.step.cwd.clone(),
            previous.step.env.clone(),
        )
    } else {
        let program = homeboy_core::daemon::step_job::durable_step_program()?;
        let cwd =
            std::env::current_dir().map_err(|error| Error::internal_io(error.to_string(), None))?;
        (
            program.display().to_string(),
            cwd.display().to_string(),
            super::admitted_cook_environment([
                (
                    "HOMEBOY_CONFIG_ROOT".into(),
                    store.roots().config().display().to_string(),
                ),
                (
                    "HOMEBOY_DATA_DIR".into(),
                    store.roots().data().display().to_string(),
                ),
                (
                    "HOMEBOY_ARTIFACT_ROOT".into(),
                    store.roots().artifacts().display().to_string(),
                ),
            ])?,
        )
    };
    env.public_env.retain(|name, _| {
        !crate::agent_task_gate::COOK_SUPERVISOR_PRIVATE_ENV_VARS.contains(&name.as_str())
    });
    let mut step = StepJobRequest::new(
        &id,
        program,
        step_args(&id),
        cwd,
        env,
        EXECUTION_STEP_CONSUMER,
    )
    .with_linked_durable_run_id(&record.run_id)
    .with_wait(StepWait {
        not_before: not_before.clone(),
        runner_eligible: runner.clone(),
    });
    // A step that waits for a Lab runner orchestrates work placed there.
    step.execution_placement = if runner.is_some() || (admission.is_some() && !local) {
        StepPlacement::Lab
    } else {
        StepPlacement::Local
    };
    let intent = ExecutionStepIntent {
        schema: SCHEMA.into(),
        intent_id: id.clone(),
        run_id: record.run_id.clone(),
        subject_id: record.run_id.clone(),
        epoch,
        recovery_attempt: 0,
        superseded_intent_id: previous.as_ref().map(|intent| intent.intent_id.clone()),
        not_before,
        runner,
        mode,
        step,
    };
    let work = intent.work_intent()?;
    let step = record.execution_step_mut(write);
    step.retry_preparation = None;
    step.pending_intent = Some(work);
    step.scheduling = Some(ExecutionScheduling {
        epoch,
        current_intent_id: Some(id),
        recovery_failures: scheduling.recovery_failures,
        transport_attempts: scheduling.transport_attempts,
        ..Default::default()
    });
    Ok(())
}

/// Freeze recovery work in the same lifecycle outbox used by queued Cooks.
pub fn admit_recovery_execution_step(
    report: &super::CookRecoveryReport,
    overrides: &super::CookRecoveryOverrides,
) -> Result<Value> {
    if let Some(blocker) = super::ensure_scheduling_daemon() {
        return Err(invalid(format!("recovery daemon unavailable: {blocker}")));
    }
    let store = AgentTaskLifecycleStore::from_environment()?;
    if !store.record_exists(&report.run_id)? {
        let recipe = super::load_recipe(&report.cook_id)?;
        super::reconcile_recipe_attempt_for_continuation(&recipe, &report.run_id)?;
    }
    // A step whose job already finished no longer holds the run, even while
    // its terminal delivery is still pending.
    let finished = open_recovery_step(&store, &store.read_record(&report.run_id)?)?
        .filter(|step| step.finished)
        .map(|step| step.intent_id);
    let mut failure = None;
    let kind = crate::agent_task_lifecycle::AgentTaskAdvance::ProviderExecution;
    store.advance_when(&report.run_id, kind, |record, write| {
        let result = (|| -> Result<Value> {
            if let Some(step) = open_recovery_step(&store, record)? {
                if finished.as_deref() != Some(step.intent_id.as_str()) {
                    let receipt = step_in_flight_receipt(
                        &report.run_id,
                        &step.intent_id,
                        step.job_id.as_deref(),
                    );
                    if matches!(
                        report.step,
                        super::CookRecoveryStep::Regate | super::CookRecoveryStep::Reverify
                    ) {
                        return Err(regate_step_in_flight(&receipt));
                    }
                    return Ok(receipt);
                }
            }
            prepare_execution_intent(&store, record, write, None)?;
            let work = record
                .execution_step()
                .pending_intent
                .clone()
                .ok_or_else(|| invalid("execution intent was not prepared"))?;
            let mut intent = ExecutionStepIntent::parse(&work.payload)?;
            intent.mode = ExecutionStepMode::Recovery {
                step: report.step.clone(),
                overrides: overrides.clone(),
                regate: report.regate.clone().unwrap_or_default(),
            };
            // The step's recorded gate placement is where its heavy work runs;
            // daemon admission reads it from the step (#20206).
            if let Some(gates) = &report.gate_placement {
                intent.step.execution_placement = match gates {
                    homeboy_control_plane_contract::ControlPlaneGatePlacement::Local => {
                        StepPlacement::Local
                    }
                    homeboy_control_plane_contract::ControlPlaneGatePlacement::Lab { .. } => {
                        StepPlacement::Lab
                    }
                };
            }
            // Recovery's gate/continuation adapter owns its recorded transport.
            // Waiting on the terminal source's runner would discard this step.
            intent.runner = None;
            intent.step.wait.runner_eligible = None;
            intent.step.allows_terminal_linked_run = true;
            intent.step.waits_for_children = true;
            record.execution_step_mut(write).pending_intent = Some(intent.work_intent()?);
            Ok(json!({"status": "admitted", "intent_id": intent.intent_id,
                "status_command": format!("homeboy agent-task status {} --watch", report.run_id)}))
        })();
        match result {
            Ok(value) => {
                failure = Some(Ok(value));
                true
            }
            Err(error) => {
                failure = Some(Err(error));
                false
            }
        }
    })?;
    let mut receipt = failure.unwrap_or_else(|| Err(invalid("recovery record was not updated")))?;
    let intent = load_execution_intent(
        &store,
        receipt["intent_id"]
            .as_str()
            .expect("recovery receipt names its intent"),
    )?;
    let job_id = recovery_job_id(&intent)?;
    bind_recovery_step_job(&store, &intent, &job_id)?;
    receipt["job_id"] = json!(job_id);
    Ok(receipt)
}

pub fn regate_step_in_flight(receipt: &Value) -> Error {
    let run_id = receipt["run_id"].as_str().unwrap_or_default();
    let id = homeboy_core::error::posix_quote_arg(run_id);
    let owner = receipt["job_id"]
        .as_str()
        .or_else(|| receipt["intent_id"].as_str())
        .or_else(|| receipt["step"].as_str())
        .unwrap_or("recovery");
    let next = format!("homeboy agent-task recover {id} --cancel-step");
    let mut error = Error::invalid_argument_for(
        "regate",
        format!("step `{owner}` holds Cook attempt `{run_id}`"),
        run_id,
    );
    error.details["next_command"] = json!(next);
    error
}

/// Give an accepted runner result precedence over a recovery refusal. This
/// is a mutating recovery action, not part of the status ownership read.
pub fn reconcile_recovery_runner_step(run_id: &str) -> Result<Option<Value>> {
    use crate::agent_task_lifecycle as lifecycle;

    let store = AgentTaskLifecycleStore::from_environment()?;
    let Ok(record) = store.read_record(run_id) else {
        return Ok(None);
    };
    if super::live_cook_continuation(&record).is_some()
        && record.active_promotion_progress().is_some()
    {
        return lifecycle::reconcile_live_gate_job_in_store(&store, &record);
    }
    if record.state().is_terminal() || !lifecycle::CookRunState::accepted_lab_handoff(&record) {
        return Ok(None);
    }
    let current = lifecycle::reconcile_status_in_store(&store, run_id, Default::default(), true)?;
    let current = current.record;
    Ok(current.state().is_terminal().then(|| {
        json!({
            "status": "runner_job_terminal",
            "run_id": current.run_id,
            "state": current.state(),
            "runner_id": current.runner_id(),
            "job_id": current.runner_job_id(),
            "runner_job_status": current.runner_job_status(),
        })
    }))
}

/// Read ownership before planning or attempting any Cook driver lock.
pub fn recovery_step_in_flight(run_id: &str) -> Result<Option<Value>> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let record = match store.read_record(run_id) {
        Ok(record) => record,
        Err(_) => return Ok(None),
    };
    if super::live_cook_continuation(&record).is_some() {
        return Ok(Some(continuation_step_receipt(&record, "step_in_flight")));
    }
    Ok(open_recovery_step(&store, &record)?
        .filter(|step| !step.finished)
        .map(|step| step_in_flight_receipt(run_id, &step.intent_id, step.job_id.as_deref())))
}

/// The run's current recovery step until its terminal is delivered.
struct OpenRecoveryStep {
    intent_id: String,
    job_id: Option<String>,
    /// The bound job already finished; only its delivery is outstanding.
    finished: bool,
}

/// Opened without the lifecycle lock: a finished job's liveness comes from
/// the daemon ledger and cannot change back.
fn open_recovery_step(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Result<Option<OpenRecoveryStep>> {
    let Some(intent) = current_execution_intent(store, record)? else {
        return Ok(None);
    };
    if !matches!(intent.mode, ExecutionStepMode::Recovery { .. })
        || recovery_step_delivered(record, &intent.intent_id)
    {
        return Ok(None);
    }
    let owner = recovery_step_owner(record);
    Ok(Some(OpenRecoveryStep {
        intent_id: intent.intent_id,
        job_id: owner.map(|job| job.job_id.clone()),
        finished: owner.is_some_and(|job| {
            job.ledger_liveness(store.job_ledger().as_ref()) == OwnerLiveness::Dead
        }),
    }))
}

fn continuation_step_receipt(record: &AgentTaskRunRecord, status: &str) -> Value {
    let run_id = &record.run_id;
    let id = homeboy_core::error::posix_quote_arg(run_id);
    json!({
        "status": status,
        "run_id": run_id,
        "step": "terminal_continuation",
        "job_id": crate::agent_task_lifecycle::cook_live_phase(record).and_then(|phase| phase.runner_job_id),
        "status_command": format!("homeboy agent-task status {id} --watch"),
        "next_actions": [format!("homeboy agent-task recover {id} --cancel-step")],
    })
}

/// The `step_in_flight` refusal: the live step, how to watch it, and the
/// verbs that stop or replace it (#19576).
fn step_in_flight_receipt(run_id: &str, intent_id: &str, job_id: Option<&str>) -> Value {
    // A step held by daemon admission has not started: name what holds it.
    let blocker = super::step_admission_wait(intent_id);
    json!({
        "status": "step_in_flight",
        "run_id": run_id,
        "intent_id": intent_id,
        "job_id": job_id,
        "summary": blocker.as_ref().and_then(|wait| wait["message"].as_str()),
        "blocker": blocker,
        "status_command": format!("homeboy agent-task status {run_id} --watch"),
        "next_actions": [
            format!("homeboy agent-task status {run_id} --watch"),
            format!("homeboy agent-task recover {run_id} --cancel-step"),
            format!("homeboy agent-task recover {run_id} --replace --reason '<TEXT>' <RECOVER FLAGS>"),
        ],
    })
}

/// How long `recover --cancel-step` waits for the stopped step's terminal
/// delivery. The step withdraws its queued or running runner work on SIGTERM.
pub const RECOVERY_STEP_CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// A terminal attempt can own another step without changing its run state.
/// Include the admitted intent before its daemon job is bound, and gate
/// claims held by foreground recovery before the gate process starts.
pub(crate) fn recovery_uses_attempt(store: &AgentTaskLifecycleStore, run_id: &str) -> Result<bool> {
    if !store
        .observation_db_path()
        .try_exists()
        .map_err(|error| Error::internal_io(error.to_string(), None))?
        || !store.record_exists_readonly(run_id)?
    {
        return Ok(false);
    }
    let record = store.read_record_bounded(run_id)?;
    Ok(
        open_recovery_step(store, &record)?.is_some_and(|step| !step.finished)
            || recovery_gate_lease_held(store, run_id)?,
    )
}

fn recovery_gate_lease_held(store: &AgentTaskLifecycleStore, run_id: &str) -> Result<bool> {
    for key in [
        super::cook_promotion::replacement_gate_operation_key(run_id),
        super::cook_admission::promotion_operation_key(run_id),
    ] {
        if crate::agent_task_lifecycle::operation_lease_is_active_in_store(store, run_id, &key)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Stop the in-flight recovery step of `run_id` the same way a daemon
/// cancellation stops any step: the step child receives SIGTERM, withdraws
/// its runner work and releases its operation lease. Waits up to `wait` for
/// the step's terminal delivery, after which `recover` admits a new step.
/// `status` is `no_step_in_flight`, `step_cancelled` or `cancel_pending`.
pub fn cancel_recovery_step(run_id: &str, wait: std::time::Duration) -> Result<Value> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let deadline = std::time::Instant::now() + wait;
    let Some(receipt) = recovery_step_in_flight(run_id)? else {
        // The daemon may already have delivered the cancelled step while its
        // last lease is still active (e.g. the child was killed).
        while recovery_gate_lease_held(&store, run_id)? {
            if std::time::Instant::now() >= deadline {
                return Ok(json!({"status": "cancel_pending", "run_id": run_id}));
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        return Ok(json!({"status": "no_step_in_flight", "run_id": run_id}));
    };
    if receipt["step"] == "terminal_continuation" {
        let record = store.read_record(run_id)?;
        if crate::agent_task_lifecycle::request_cook_continuation_cancel(&store, run_id)? {
            while super::live_cook_continuation(&store.read_record(run_id)?).is_some()
                || recovery_gate_lease_held(&store, run_id)?
            {
                if std::time::Instant::now() >= deadline {
                    return Ok(continuation_step_receipt(&record, "cancel_pending"));
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            return Ok(continuation_step_receipt(&record, "step_cancelled"));
        }
        return Ok(json!({"status": "no_step_in_flight", "run_id": run_id}));
    }
    let intent_id = receipt["intent_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let job_id = match receipt["job_id"].as_str() {
        Some(job_id) => job_id.to_string(),
        // The outbox has not scheduled the step yet. Submission is idempotent
        // by step key, so this names the job the outbox would create.
        None => recovery_job_id(&load_execution_intent(&store, &intent_id)?)?,
    };
    let client = homeboy_core::daemon::LocalControllerJobClient::connect_existing_job(&job_id)?;
    client.cancel(&job_id, "operator cancelled the recovery step")?;
    let delivered = || -> Result<bool> {
        let record = store.read_record(run_id)?;
        if record.current_execution_intent_id() != Some(intent_id.as_str()) {
            return Ok(true);
        }
        Ok(recovery_step_delivered(&record, &intent_id)
            && !recovery_gate_lease_held(&store, run_id)?)
    };
    let mut done = delivered()?;
    while !done && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
        done = delivered()?;
    }
    Ok(json!({
        "status": if done { "step_cancelled" } else { "cancel_pending" },
        "run_id": run_id,
        "intent_id": intent_id,
        "job_id": job_id,
        "status_command": format!("homeboy agent-task status {run_id} --watch"),
    }))
}

/// The latest admitted recovery step of `record` (regate, continuation,
/// rearm), read from recorded evidence only: the lifecycle fence, the frozen
/// intent and the step job's own exit and log files. `status` reports it so an
/// admitted step that already ran (and failed before touching the candidate,
/// for example on a resource guard) is never invisible behind the source
/// attempt's original gate verdict (#18657).
pub fn recovery_step_projection(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Option<Value> {
    let job = recovery_step_owner(record)?;
    let intent_id = job.scope.as_deref()?;
    let job_id = job.job_id.as_str();
    let step = load_execution_intent(store, intent_id)
        .ok()
        .and_then(|intent| match intent.mode {
            ExecutionStepMode::Recovery { step, .. } => serde_json::to_value(step).ok(),
            _ => None,
        })
        .and_then(|step| step.get("kind").cloned())
        .unwrap_or(Value::Null);
    let terminal = record
        .execution_step()
        .recovery_terminal
        .as_ref()
        .filter(|terminal| terminal.intent_id == intent_id);
    let delivered = terminal.is_some();
    let exit_code = terminal
        .and_then(|terminal| terminal.exit_code)
        .or_else(|| step_job::recorded_step_exit_code(job_id));
    let state = match exit_code {
        Some(0) => "succeeded",
        Some(_) => "failed",
        None if terminal.is_some_and(|terminal| {
            terminal.outcome == step_job::StepTerminalOutcome::Succeeded
        }) =>
        {
            "succeeded"
        }
        None if delivered => "failed",
        None => "in_flight",
    };
    let terminal_error = terminal
        .and_then(|terminal| terminal.error.as_ref())
        .unwrap_or(&Value::Null);
    // A later publication of the candidate resolves what the failed step
    // stopped on, so its failure is history rather than a blocker (#19702).
    // A candidate adoption started after the step is newer evidence too: its
    // own verdict, not the step's stale refusal, describes the run (#18812).
    let state = if state == "failed"
        && (record
            .cook_delivery()
            .delivery()
            .is_some_and(|delivery| delivery.published())
            || record.candidate_adoption().is_some_and(|adoption| {
                adoption.superseded_recovery_intent.as_deref() == Some(intent_id)
            })) {
        "superseded"
    } else {
        state
    };
    let failure = (state == "failed").then(|| {
        let cause = if delivered {
            diagnostic_root_cause(terminal_error)
        } else {
            step_job::recorded_step_failure_cause(job_id)
        };
        let message = cause.unwrap_or_else(|| {
            format!(
                "recovery step ended without success (outcome {}, exit {})",
                terminal
                    .and_then(|terminal| serde_json::to_value(terminal.outcome).ok())
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                exit_code.map_or("unknown".to_string(), |code| code.to_string())
            )
        });
        let mut details = json!({"job_id": job_id});
        if let Some(path) = step_job::recorded_step_log_path(job_id) {
            details["evidence_path"] = json!(path.display().to_string());
        }
        // The step's own typed way forward (an interrupted gate's `--reason`
        // rerun, a base-red regate) outranks a generic next action (#20291).
        if let Some(command) = terminal_error["details"]["next_command"]
            .as_str()
            .filter(|_| delivered)
            .map(str::to_string)
            .or_else(|| step_job::recorded_step_failure_next_command(job_id))
        {
            details["next_command"] = json!(command);
        }
        json!({"code": "agent_task.recovery_step_failed", "message": message, "details": details})
    });
    // A long regate is not hung: its own log names the gate run in flight
    // and the verdicts of the runs it finished (#19576).
    let progress = (state == "in_flight")
        .then(|| recovery_step_progress(job_id))
        .flatten();
    // An in-flight step still queued in daemon admission is blocked there,
    // not running: it projects as `queued` with its recorded wait (#20206).
    let blocker = (state == "in_flight")
        .then(|| super::step_admission_wait(intent_id))
        .flatten();
    let state = if blocker.is_some() { "queued" } else { state };
    Some(json!({
        "step": step,
        "intent_id": intent_id,
        "job_id": job_id,
        "state": state,
        "exit_code": exit_code,
        "failure": failure,
        "progress": progress,
        "blocker": blocker,
        "status_command": format!("homeboy agent-task status {} --watch", record.run_id),
    }))
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static RECOVERY_SUBMIT: std::cell::RefCell<Option<Box<dyn Fn(&ExecutionStepIntent) -> Result<String>>>> = std::cell::RefCell::new(None);
}

/// Exercise the public admission adapter against an owned step-job harness.
#[cfg(any(test, feature = "test-support"))]
pub fn with_recovery_step_submit_for_test<R>(
    submit: impl Fn(&ExecutionStepIntent) -> Result<String> + 'static,
    body: impl FnOnce() -> R,
) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            RECOVERY_SUBMIT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    RECOVERY_SUBMIT.with(|slot| *slot.borrow_mut() = Some(Box::new(submit)));
    let _reset = Reset;
    body()
}

/// Lines kept from the end of a live step's log.
const RECOVERY_STEP_PROGRESS_LINES: usize = 12;
/// Bytes read from the end of a live step's log.
const RECOVERY_STEP_PROGRESS_BYTES: u64 = 64 * 1024;

/// The latest lines a live step wrote to its log, with the log's path.
fn recovery_step_progress(job_id: &str) -> Option<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let path = step_job::recorded_step_log_path(job_id)?;
    let mut file = std::fs::File::open(&path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(RECOVERY_STEP_PROGRESS_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text
        .lines()
        // A tail that starts mid-file starts mid-line.
        .skip(usize::from(start > 0))
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    let keep = lines.len().saturating_sub(RECOVERY_STEP_PROGRESS_LINES);
    lines.drain(..keep);
    Some(json!({
        "log_path": path.display().to_string(),
        "latest": lines.last(),
        "recent_lines": lines,
    }))
}

pub fn recovery_step_exit_code(run_id: &str) -> Result<Option<i32>> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let record = store.read_record(run_id)?;
    if let Some(terminal) = record
        .execution_step()
        .recovery_terminal
        .as_ref()
        .filter(|terminal| record.current_execution_intent_id() == Some(&terminal.intent_id))
    {
        if let Some(code) = terminal.exit_code {
            return Ok(Some(code));
        }
        if terminal.outcome == step_job::StepTerminalOutcome::Succeeded {
            return Ok(Some(0));
        }
    }
    let Some(job) = recovery_step_owner(&record) else {
        return Ok(None);
    };
    Ok((job.controller_liveness()? == OwnerLiveness::Dead)
        .then(|| step_job::recorded_step_exit_code(&job.job_id).unwrap_or(1)))
}

/// Whether the terminal of recovery step `intent_id` has been delivered.
fn recovery_step_delivered(record: &AgentTaskRunRecord, intent_id: &str) -> bool {
    record
        .execution_step()
        .recovery_terminal
        .as_ref()
        .is_some_and(|terminal| terminal.intent_id == intent_id)
}

pub(crate) fn recovery_step_owner(
    record: &AgentTaskRunRecord,
) -> Option<&crate::agent_task_lifecycle::DaemonJobOwner> {
    let job = record.daemon_run_owner(crate::agent_task_lifecycle::RunOwnerRole::RecoveryStep)?;
    (job.scope.as_deref()? == record.current_execution_intent_id()?).then_some(job)
}

fn bind_recovery_step_job(
    store: &AgentTaskLifecycleStore,
    intent: &ExecutionStepIntent,
    job_id: &str,
) -> Result<()> {
    use crate::agent_task_lifecycle::{
        AgentTaskAdvance, DaemonJobOwner, RunOwnerRole, StoredRunOwner,
    };
    store.advance_when(
        &intent.subject_id,
        AgentTaskAdvance::RecordDaemonOwner,
        |record, write| {
            if record.current_execution_intent_id() != Some(intent.intent_id.as_str())
                || recovery_step_owner(record).is_some_and(|job| job.job_id == job_id)
            {
                return false;
            }
            record.hand_run_owner(
                write,
                StoredRunOwner::job(
                    RunOwnerRole::RecoveryStep,
                    DaemonJobOwner {
                        scope: Some(intent.intent_id.clone()),
                        ..DaemonJobOwner::new(job_id)
                    },
                ),
            );
            true
        },
    )?;
    Ok(())
}

fn recovery_job_id(intent: &ExecutionStepIntent) -> Result<String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(result) =
        RECOVERY_SUBMIT.with(|slot| slot.borrow().as_ref().map(|submit| submit(intent)))
    {
        return result;
    }
    // Submission is idempotent by step key, including before the outbox drains.
    let client = homeboy_core::daemon::LocalControllerJobClient::connect_current_build()?;
    Ok(client.submit(intent.step.submission()?)?.id.to_string())
}

pub fn register_execution_step_hooks() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        step_job::register_step_job_driver();
        step_job::register_step_terminal_consumer(
            EXECUTION_STEP_CONSUMER,
            Arc::new(consume_execution_terminal),
        );
        homeboy_core::daemon::orchestration::register_work_intent_scheduler(
            EXECUTION_STEP_KIND,
            1,
            Arc::new(|payload| {
                let client =
                    homeboy_core::daemon::LocalControllerJobClient::connect_current_build()?;
                schedule_execution_intent_with_cleanup(
                    payload,
                    |submission| Ok(client.submit(submission)?.id.to_string()),
                    // A predecessor that already finished is inert; only a
                    // live one needs cancelling.
                    |id| {
                        if client.status(id)?.status.is_terminal() {
                            return Ok(());
                        }
                        client.cancel(id, "execution intent superseded").map(|_| ())
                    },
                )
            }),
        )
        .expect("register agents execution intent scheduler");
    });
}

/// The delivery key, not the child exit code, is the lifecycle authority. Every
/// decision is re-evaluated under the lifecycle lock and the successor is part
/// of the same SQLite write as the recovery fence.
fn consume_execution_terminal(delivery: &step_job::StepTerminalDelivery) -> Result<Value> {
    let Some(store) = store_from_step_env(&delivery.request) else {
        return Ok(
            json!({"acknowledged": true, "diagnostic": "execution step has no rooted environment"}),
        );
    };
    consume_execution_terminal_in_store(&store, delivery)
}

pub(super) fn consume_execution_terminal_in_store(
    store: &AgentTaskLifecycleStore,
    delivery: &step_job::StepTerminalDelivery,
) -> Result<Value> {
    use crate::agent_task_lifecycle::{AgentTaskAdvance, AgentTaskTransition};
    use step_job::StepTerminalOutcome;
    let Some(subject) = delivery.linked_durable_run_id.as_deref() else {
        return Ok(json!({"acknowledged": true, "diagnostic": "missing execution subject"}));
    };
    if !store.record_exists(subject)? {
        return Ok(json!({"acknowledged": true, "disposition": "missing_subject"}));
    }
    if store.read_record(subject)?.current_execution_intent_id() != Some(delivery.key.as_str()) {
        return Ok(json!({"acknowledged": true, "disposition": "stale"}));
    }
    if let Ok(intent) = load_execution_intent(store, &delivery.key) {
        if matches!(intent.mode, ExecutionStepMode::Recovery { .. }) {
            let error = if delivery.exit_code.is_some_and(|code| code != 0) {
                step_job::step_failure_cause_from_log(&delivery.log_path)
                    .map(|message| json!({"message": message}))
                    .or_else(|| delivery.error.clone())
            } else {
                delivery.error.clone()
            };
            let kind = AgentTaskAdvance::ProviderExecution;
            let settled = store.advance_when(subject, kind, |record, write| {
                if record.current_execution_intent_id() != Some(delivery.key.as_str())
                    || recovery_step_delivered(record, &delivery.key)
                {
                    return false;
                }
                record.execution_step_mut(write).recovery_terminal =
                    Some(crate::agent_task_lifecycle::RecoveryStepTerminal {
                        intent_id: delivery.key.clone(),
                        job_id: delivery.job_id.clone(),
                        exit_code: delivery.exit_code,
                        outcome: delivery.outcome,
                        error: error.clone(),
                    });
                true
            })?;
            if settled.is_some() {
                crate::agent_task_lifecycle::run_processes::release(subject);
            }
            return Ok(json!({"acknowledged": true, "disposition": "recovery_completed"}));
        }
    }
    let Some(_subject_lock) = try_execution_subject_lock_in_store(store, subject)? else {
        // A terminal job is not authority to supersede another live exact
        // child. Its crash-released lock still owns the side-effect boundary.
        return Ok(json!({"acknowledged": true, "disposition": "active_owner"}));
    };
    // The execution child has exited. The attempt can have recorded its
    // outcome before leaving execution custody, or be requeued below.
    if delivery.child.is_some() {
        crate::agent_task_lifecycle::run_processes::release(subject);
    }
    // A diagnostic emitted by the parsing adapter is deterministic unless it
    // explicitly reports a retryable pre-execution failure. Missing output is
    // never proof of zero execution; that proof comes from the durable records.
    let command = super::cook_step::last_failed_command_result(&delivery.log_path);
    let diagnostic = command
        .as_ref()
        .and_then(|value| {
            value
                .get("diagnostics")
                .or_else(|| value.get("error"))
                .or_else(|| value.pointer("/data/failure_context/diagnostic"))
        })
        .cloned()
        .or_else(|| {
            // A signal exit has no numeric status. The supervisor's generic
            // refusal is not a child diagnostic: retain the execution identity
            // and missing-publication context, just as for a recovered child
            // whose exit status could not be observed. Parsed command failures
            // above remain authoritative.
            delivery.error.clone().filter(|error| {
                error["data"]["step_outcome"] != step_job::STEP_OUTCOME_SIGNALED
                    && error["details"]["step_outcome"] != step_job::STEP_OUTCOME_SIGNALED
            })
        });
    let reason = diagnostic
        .as_ref()
        .and_then(diagnostic_root_cause)
        .unwrap_or_else(|| {
            format!(
                "execution step {} ended before publication ({:?}, exit {:?})",
                delivery.key, delivery.outcome, delivery.exit_code
            )
        });
    let runner_availability = diagnostic
        .as_ref()
        .and_then(|value| {
            [&value["details"], &value["data"]]
                .into_iter()
                .map(|details| &details["runner_availability"])
                .find(|availability| availability.is_object())
        })
        .cloned()
        .unwrap_or(Value::Null);
    let runner_ineligible = diagnostic.as_ref().is_some_and(|value| {
        value["details"]["execution_step_disposition"] == "runner_ineligible"
            || value["data"]["execution_step_disposition"] == "runner_ineligible"
    });
    let driver_contention = diagnostic.as_ref().is_some_and(|value| {
        [&value["details"], &value["data"]]
            .into_iter()
            .any(super::is_cook_driver_contention)
    });
    // A connected runner whose readiness is unobserved waits through the same
    // `runner_wait` requeue, bounded by consecutive failed observations.
    let readiness_unobserved = diagnostic
        .as_ref()
        .is_some_and(homeboy_core::parsed_command_preflight::readiness_unobserved_refusal);
    let readiness = diagnostic
        .as_ref()
        .and_then(|value| {
            [&value["details"], &value["data"]]
                .into_iter()
                .map(|details| &details["lab_readiness"])
                .find(|readiness| readiness.is_object())
        })
        .cloned()
        .unwrap_or(Value::Null);
    // The recorded failure keeps the structured Lab refusal, not just its
    // headline, so the reasons survive after the step terminalizes.
    let failure_record = |mut record: Value| {
        if !runner_availability.is_null() {
            record["runner_availability"] = runner_availability.clone();
        }
        if !readiness.is_null() {
            record["readiness"] = readiness.clone();
        }
        homeboy_core::redaction::redact_json(&record)
    };
    let recoverable = driver_contention
        || runner_ineligible
        || readiness_unobserved
        || delivery.outcome == StepTerminalOutcome::SpawnInterrupted
        || (delivery.outcome == StepTerminalOutcome::Exited && command.is_none())
        || (delivery.child.is_some() && command.is_none())
        || diagnostic.as_ref().is_none_or(|value| {
            value["retryable"] == true
                || value["data"]["retryable"] == true
                || value["details"]["classification"] == "retryable"
        });
    let transient_transport = diagnostic.as_ref().is_some_and(|value| {
        value["code"] == homeboy_core::ErrorCode::GitTransientTransport.as_str()
            && value["retryable"] == true
    });
    let mut failure = None;
    let mut disposition = "stale";
    let mut reconcile = None;
    let mut cancel_target = None;
    let interrupted = !delivery.cancelled
        && command.is_none()
        && (delivery.outcome == StepTerminalOutcome::SpawnInterrupted
            || (delivery.exit_code.is_none()
                && (delivery.child.is_some()
                    || delivery.outcome == StepTerminalOutcome::Exited
                    || delivery.error.as_ref().is_some_and(|error| {
                        error["data"]["step_outcome"] == step_job::STEP_OUTCOME_SIGNALED
                            || error["details"]["step_outcome"] == step_job::STEP_OUTCOME_SIGNALED
                    }))));
    let mut interrupted_attempt = None;
    let committed = store.transition_when(subject, |stored, write| {
        if stored.current_execution_intent_id() != Some(delivery.key.as_str())
            || (stored.state().is_terminal()
                && stored.detached_admission() != Some(&DetachedAdmission::Materialized))
        {
            return None;
        }
        // Published admissions have transferred ownership to the reserved
        // attempt. Inspect it before permitting any pre-publication replay.
        let mut execution_record = stored.clone();
        if let Some(child) = stored.detached_handoff().and_then(|handoff| {
            handoff
                .materializing_attempt_run_id
                .as_deref()
                .or(handoff.attempt_run_id.as_deref())
        }) {
            match store.record_exists(child).and_then(|exists| {
                if exists {
                    store.read_record(child).map(Some)
                } else {
                    Ok(None)
                }
            }) {
                Ok(Some(record)) => execution_record = record,
                Ok(None) => {}
                Err(error) => {
                    failure = Some(error);
                    return None;
                }
            }
        }
        if delivery.cancelled
            && stored.detached_admission() == Some(&DetachedAdmission::Materialized)
            && execution_record.run_id != stored.run_id
        {
            disposition = "cancelled";
            cancel_target = Some(execution_record.run_id.clone());
            return None;
        }
        if !delivery.cancelled
            && execution_record.run_id != stored.run_id
            && execution_record.current_execution_intent_id().is_some()
        {
            disposition = "published";
            return None;
        }
        let zero = super::cook_recipe::has_unambiguous_zero_execution(&execution_record);
        if !delivery.cancelled && !zero {
            disposition = "execution_owned";
            // Interrupted-owner recovery leaves remotely owned attempts alone.
            reconcile = Some(execution_record.run_id.clone());
            return None;
        }
        if !delivery.cancelled
            && stored.detached_admission() == Some(&DetachedAdmission::Materialized)
        {
            // A published attempt already owns a deferral or its durable
            // terminal result. Never manufacture another initial admission.
            disposition = "published";
            if !execution_record.state().is_terminal()
                && !(execution_record.state() == RunExecutionState::Queued
                    && execution_record.current_execution_intent_id().is_some())
            {
                if interrupted {
                    interrupted_attempt = Some((
                        execution_record.run_id.clone(),
                        stored
                            .execution_scheduling()
                            .map_or(0, |scheduling| scheduling.recovery_failures),
                    ));
                } else {
                    reconcile = Some(execution_record.run_id.clone());
                }
            }
            return None;
        }
        let stored_scheduling = stored.execution_scheduling().cloned().unwrap_or_default();
        let failures = stored_scheduling.recovery_failures;
        let unobserved = if readiness_unobserved {
            stored_scheduling.readiness_unobserved_observations + 1
        } else {
            0
        };
        let readiness_exhausted = unobserved >= EXECUTION_RECOVERY_LIMIT;
        let runner_ineligible = runner_ineligible || (readiness_unobserved && !readiness_exhausted);
        let deferred = runner_ineligible || driver_contention;
        let transport_retry = transient_transport.then(|| transport_retry_after_failure(stored));
        if delivery.cancelled
            || !recoverable
            || readiness_exhausted
            || transport_retry.as_ref().is_some_and(|retry| retry.attempts >= TRANSPORT_ATTEMPT_LIMIT)
            || (transport_retry.is_none() && !deferred && failures + 1 >= EXECUTION_RECOVERY_LIMIT)
        {
            disposition = if delivery.cancelled {
                "cancelled"
            } else if recoverable {
                "exhausted"
            } else {
                "failed"
            };
            let mut scheduling = stored_scheduling.clone();
            if recoverable && !delivery.cancelled && !readiness_exhausted && !transient_transport {
                scheduling.recovery_failures = failures + 1;
            }
            if readiness_unobserved {
                scheduling.readiness_unobserved_observations = unobserved;
            }
            let mut diagnostic = diagnostic.clone();
            let mut reason = reason.clone();
            if let Some(retry) = transport_retry.filter(|_| !delivery.cancelled) {
                reason = transport_exhausted_message(&reason, retry.attempts);
                if let Some(diagnostic) = &mut diagnostic {
                    diagnostic["message"] = json!(reason);
                    diagnostic["details"]["attempts"] = json!(retry.attempts);
                }
            }
            return Some(AgentTaskTransition::TerminateExecutionStep {
                outcome: if delivery.cancelled {
                    RunExecutionState::Cancelled
                } else {
                    RunExecutionState::Failed
                },
                scheduling: Some(Box::new(scheduling)),
                failure: failure_record(json!({
                    "message": reason, "diagnostic": diagnostic, "job_id": delivery.job_id,
                    "step_key": delivery.key, "classification": if transient_transport && !delivery.cancelled { "transient" } else { disposition },
                })),
            });
        }
        let intent = match load_execution_intent(store, &delivery.key) {
            Ok(intent) => intent,
            Err(error) => {
                failure = Some(error);
                return None;
            }
        };
        let mut next = intent.clone();
        if runner_ineligible && next.runner.is_none() {
            // An unpinned Cook refused by a busy Lab waits on the runner the
            // refusal names, so the daemon probes its eligibility (#18058).
            next.runner = diagnostic.as_ref().and_then(|value| {
                [&value["details"], &value["data"]]
                    .into_iter()
                    .find_map(|details| details["runner_eligible"].as_str())
                    .map(str::to_string)
            });
            next.step.wait.runner_eligible = next.runner.clone();
        }
        if deferred {
            let Some(epoch) = next.epoch.checked_add(1) else {
                failure = Some(invalid("execution scheduling epoch exhausted"));
                return None;
            };
            next.epoch = epoch;
            next.recovery_attempt = 0;
        } else {
            next.recovery_attempt += 1;
        }
        next.intent_id = intent_id(&next.subject_id, next.epoch, next.recovery_attempt);
        next.not_before = Some(
            (chrono::Utc::now()
                + chrono::Duration::seconds(if driver_contention {
                    // A live driver can hold the Cook through a whole gate run.
                    10
                } else if deferred {
                    2
                } else {
                    recovery_backoff_secs() * (1i64 << failures.min(5))
                }))
            .to_rfc3339(),
        );
        next.step.key = next.intent_id.clone();
        // A requeue spawns the installed binary, never a recorded
        // `<path> (deleted)` from before an upgrade (#18844).
        next.step.program = step_job::launchable_step_program(&next.step.program);
        next.step.args[3] = next.intent_id.clone();
        if transport_retry.is_some() {
            next.not_before = None;
        }
        next.step.wait.not_before = next.not_before.clone();
        let work = match next.work_intent().map(|mut work| {
            work.retry = transport_retry.clone();
            work
        }) {
            Ok(work) => work,
            Err(error) => {
                failure = Some(error);
                return None;
            }
        };
        let mut prepared = stored.clone();
        prepared.updated_at = Some(chrono::Utc::now().to_rfc3339());
        crate::agent_task_lifecycle::reset_for_requeue(&mut prepared, write);
        let step = prepared.execution_step_mut(write);
        step.pending_intent = Some(work);
        let scheduling = step.scheduling.get_or_insert_with(Default::default);
        scheduling.current_intent_id = Some(next.intent_id.clone());
        scheduling.epoch = next.epoch;
        scheduling.recovery_failures =
            failures + u64::from(!deferred && !transient_transport);
        if let Some(retry) = transport_retry {
            scheduling.transport_attempts = Some(retry.attempts);
        }
        // Consecutive: any other requeue resets the unobserved-readiness count.
        if readiness_unobserved {
            scheduling.readiness_unobserved_observations = unobserved;
            scheduling.admission_wait = Some(
                homeboy_core::pending_admission::PendingAdmission::held(Some(
                    homeboy_core::parsed_command_preflight::READINESS_UNOBSERVED,
                ))
                .record(json!({
                    "consecutive_observations": unobserved,
                    "limit": EXECUTION_RECOVERY_LIMIT,
                })),
            );
        } else {
            scheduling.admission_wait = None;
            scheduling.readiness_unobserved_observations = 0;
        }
        step.failure = Some(failure_record(
            json!({"message": reason, "diagnostic": diagnostic, "step_key": delivery.key}),
        ));
        disposition = if runner_ineligible {
            "runner_wait"
        } else if driver_contention {
            "driver_wait"
        } else {
            "recovered"
        };
        Some(AgentTaskTransition::Advance {
            kind: AgentTaskAdvance::Requeue,
            prepared: Box::new(prepared),
        })
    });
    if let Some(error) = committed.err().or(failure) {
        if !deterministic_store_error(&error) {
            return Err(error);
        }
        store.transition_when(subject, |record, _| {
            (record.current_execution_intent_id() == Some(delivery.key.as_str())
                && !record.state().is_terminal())
            .then(|| deterministic_failure(&error, delivery))
        })?;
        disposition = "failed";
    }
    if let Some((run_id, recovery_failures)) = interrupted_attempt {
        if crate::agent_task_lifecycle::defer_cook_runtime_admission_in_store(
            store,
            &run_id,
            Some((delivery, recovery_failures, EXECUTION_RECOVERY_LIMIT)),
        )? {
            disposition = "recovered";
        } else {
            reconcile = Some(run_id);
        }
    }
    if let Some(run_id) = reconcile {
        if let Err(error) = crate::agent_task_lifecycle::record_interrupted_local_owner_in_store(
            store,
            &run_id,
            Some(delivery),
        ) {
            if !deterministic_store_error(&error) {
                return Err(error);
            }
            // Broken immutable provenance is a terminal diagnostic, not a
            // poison delivery to retry forever. A new step owner still wins.
            store.transition_when(&run_id, |record, _| {
                let key = record.current_execution_intent_id();
                (!record.state().is_terminal() && key.is_none_or(|key| key == delivery.key))
                    .then(|| deterministic_failure(&error, delivery))
            })?;
        }
    }
    if disposition == "cancelled" {
        crate::agent_task_lifecycle::cancel_reserved_detached_cook_handoff_attempt_if_cancelled_in_store(store, subject)?;
    }
    if let Some(run_id) = cancel_target {
        crate::agent_task_lifecycle::cancel_run_in_store(
            store,
            &run_id,
            Some("execution step cancelled"),
        )?;
    }
    // A failed admission/staging child can be the last owner of a Cook:
    // no provider or Cook driver remains to publish its terminal verdict.
    // Settlement checks for live owners and claims notification durably, so
    // replayed terminal deliveries cannot announce the same Cook twice.
    let record = store.read_record(subject)?;
    let cook_id = record
        .cook_id()
        .or_else(|| record.detached_handoff().map(|_| record.run_id.as_str()));
    if let Some(cook_id) = cook_id {
        if let Err(error) = super::cook_driver::finish_cook_terminal(store, cook_id) {
            homeboy_core::log_status!(
                "agent-task",
                "Cook {} settlement after execution step failed: {}",
                cook_id,
                error
            );
        }
    }
    Ok(json!({"acknowledged": true, "job_id": delivery.job_id, "disposition": disposition}))
}

/// Bound on consecutive failed execution-step recoveries, shared by
/// unobserved-readiness admission waits.
const EXECUTION_RECOVERY_LIMIT: u64 = 20;

/// Delay before the first retry of a failed step; it doubles per failure.
fn recovery_backoff_secs() -> i64 {
    #[cfg(feature = "test-support")]
    if let Ok(secs) = std::env::var("HOMEBOY_TEST_EXECUTION_RECOVERY_BACKOFF_SECS") {
        return secs.parse().expect("fixture recovery backoff");
    }
    15
}

pub(crate) const TRANSPORT_ATTEMPT_LIMIT: u32 = 5;

pub(crate) fn transport_retry_after_failure(record: &AgentTaskRunRecord) -> WorkIntentRetry {
    // Count completed Cook attempts, not outbox delivery failures. Four
    // backoffs (10s, 20s, 40s, 60s) separate the five Cook attempts.
    let attempts = record
        .execution_scheduling()
        .and_then(|scheduling| scheduling.transport_attempts)
        .unwrap_or(0)
        .min(TRANSPORT_ATTEMPT_LIMIT);
    WorkIntentRetry::after_failure(attempts, homeboy_engine_primitives::now_ms(), 10_000)
}

pub(crate) fn transport_exhausted_message(message: &str, attempts: u32) -> String {
    format!("{message} (after {attempts} Cook admission attempts)")
}

#[cfg(test)]
pub(crate) fn schedule_execution_intent_with(
    payload: &Value,
    submit: impl FnOnce(Value) -> Result<String>,
) -> Result<WorkIntentReceipt> {
    let intent = ExecutionStepIntent::parse(payload)?;
    WorkIntentReceipt::scheduled(submit(intent.step.submission()?)?)
}

/// Replacement admission and predecessor cancellation share outbox custody:
/// if cancellation loses its response, the source stays pending and redelivery
/// reuses both immutable submission keys. Epoch authorization already makes a
/// racing predecessor inert before this cross-store cleanup can run.
pub(super) fn schedule_execution_intent_with_cleanup(
    payload: &Value,
    mut submit: impl FnMut(Value) -> Result<String>,
    mut cancel: impl FnMut(&str) -> Result<()>,
) -> Result<WorkIntentReceipt> {
    let intent = ExecutionStepIntent::parse(payload)?;
    let job_id = submit(intent.step.submission()?)?;
    if matches!(intent.mode, ExecutionStepMode::Recovery { .. }) {
        let store = store_from_step_env(&intent.step)
            .ok_or_else(|| invalid("recovery execution intent has no rooted environment"))?;
        bind_recovery_step_job(&store, &intent, &job_id)?;
    }
    if let Some(previous) = &intent.superseded_intent_id {
        let store = store_from_step_env(&intent.step)
            .ok_or_else(|| invalid("replacement execution intent has no rooted environment"))?;
        let previous = load_execution_intent(&store, previous)?;
        if previous.subject_id != intent.subject_id || previous.epoch >= intent.epoch {
            return Err(invalid(
                "replacement does not supersede an earlier subject epoch",
            ));
        }
        let job = submit(previous.step.submission()?)?;
        cancel(&job)?;
    }
    WorkIntentReceipt::scheduled(job_id)
}

/// The intent currently authorized by a record's scheduling fence, if any.
pub fn current_execution_intent(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Result<Option<ExecutionStepIntent>> {
    record
        .current_execution_intent_id()
        .map(|id| load_execution_intent(store, id))
        .transpose()
}

/// Exact lookup is rooted in the lifecycle store and works after source ACK.
pub fn load_execution_intent(
    store: &AgentTaskLifecycleStore,
    id: &str,
) -> Result<ExecutionStepIntent> {
    let work = store
        .open_observation_readonly()?
        .work_intent_by_id(id)?
        .ok_or_else(|| invalid("execution intent is unavailable"))?;
    if work.kind != EXECUTION_STEP_KIND || work.version != 1 {
        return Err(invalid("unsupported execution intent kind/version"));
    }
    let intent = ExecutionStepIntent::parse(&work.payload)?;
    if work.id != intent.intent_id || work.run_id != intent.run_id {
        return Err(invalid("execution intent identity mismatch"));
    }
    Ok(intent)
}

/// Run one execution step and return the report its mode produced with the
/// exit code. Recovery and admission steps return a report (`Value::Null`
/// otherwise): its declared failure is the cause the execution-step child must
/// publish instead of a bare nonzero exit.
pub fn execute_execution_step_reported(
    id: &str,
    executor: crate::agent_task_scheduler::SharedAgentTaskExecutor,
    dispatcher: impl Fn(&Value) -> Result<Option<Arc<dyn super::AgentTaskCookAttemptDispatcher>>>,
    transport: &impl ExecutionStepTransport,
) -> Result<(Value, i32)> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let intent = load_execution_intent(&store, id)?;
    if !intent.authorizes(&store.read_record(&intent.subject_id)?) {
        return Ok((Value::Null, 0));
    }
    let Some(_subject_lock) = try_execution_subject_lock_in_store(&store, &intent.subject_id)?
    else {
        return Ok((Value::Null, 0));
    };
    let record = store.read_record(&intent.subject_id)?;
    if !intent.authorizes(&record) {
        return Ok((Value::Null, 0));
    }
    #[cfg(feature = "test-support")]
    homeboy_core::test_support::wait_at_file_gate("HOMEBOY_TEST_EXECUTION_STEP_GATE")?;
    let Some(_generation) = pin_execution_generation_or_defer(&store, &intent.subject_id)? else {
        return Ok((Value::Null, 75));
    };
    let (report, code) = match &intent.mode {
        ExecutionStepMode::Recovery {
            step,
            overrides,
            regate,
        } => return transport.recovery(&intent.subject_id, step, overrides, regate),
        ExecutionStepMode::Admission { admission_request } => {
            let observations = store
                .open_observation_initialized()
                .map_err(|error| {
                    homeboy_core::log_status!(
                        "observe",
                        "phase timing persistence failed: {}",
                        error
                    );
                })
                .ok();
            // Match the controller step's linked run, even if transport never
            // reaches the first provider attempt.
            let _timing = observations.as_ref().map(|observations| {
                homeboy_core::observation::phase_context::for_run(observations, &intent.run_id)
            });
            let admission = homeboy_engine_primitives::phase_timing::PhaseTimer::current().time(
                "cook.startup.admission_claim",
                || -> Result<_> {
                    let record = crate::agent_task_lifecycle::recover_unmaterialized_cook_input_publication_in_store(&store, &intent.subject_id)?;
                    if !intent.authorizes(&record) {
                        return Ok(None);
                    }
                    let argv = prepare_admission_arguments(admission_request, &intent.subject_id)?;
                    if !store.claim_execution_admission(&intent)? {
                        return Ok(None);
                    }
                    Ok(Some((record, argv)))
                },
            )?;
            let Some((record, argv)) = admission else {
                return Ok((Value::Null, 0));
            };
            // The internal adapter runs the parsed Cook in-process, without
            // the normal CLI notification binding. Use the admitted route so
            // failures and attempts created during replay reach the requester.
            let route = record.notification_route();
            homeboy_core::notification_route::with_current(route, || {
                transport.admission_reported(argv, intent.runner.clone())
            })?
        }
        ExecutionStepMode::QueuedRun { retry_preparation } => {
            // Don't claim or prepare the intent until we own its Cook. The
            // terminal delivery can then defer contention without unwinding
            // any provider execution or spending a recovery attempt.
            let recipes = super::CookRecipeStore::for_lifecycle_store(&store);
            let _driver = if let Some(cook_id) = record.cook_id() {
                let Some(driver) = recipes.try_acquire_cook_driver(cook_id)? else {
                    return Err(recipes.cook_driver_contention(cook_id)?);
                };
                Some(driver)
            } else {
                None
            };
            if let Some(preparation) = retry_preparation {
                super::execution::prepare_reserved_cook_retry(
                    &store,
                    &intent.subject_id,
                    preparation,
                )?;
            }
            (
                Value::Null,
                super::execution::execute_exact_queued_intent(
                    &store, &intent, executor, dispatcher, transport,
                )?,
            )
        }
    };
    Ok((report, code))
}

/// Pin before either adapter can provision transport/workspace/provider input.
/// Holding this guard through execution makes the lock authoritative rather
/// than a readiness probe followed by an unprotected provisioning window.
pub(super) fn pin_execution_generation_or_defer(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<homeboy_core::runtime_promotion::RuntimeGenerationPinGuard>> {
    match homeboy_core::runtime_promotion::try_pin_cook_generation(run_id) {
        Ok(pin) => Ok(Some(pin)),
        Err(error)
            if error.code == homeboy_core::ErrorCode::RuntimePromotionWaitTimeout
                && error.details["wait_stage"] == "os_lock" =>
        {
            if crate::agent_task_lifecycle::defer_cook_runtime_admission_in_store(
                store, run_id, None,
            )? {
                Ok(None)
            } else {
                // Provider execution already happened, so the attempt cannot be
                // requeued. A promotion (for example a controller upgrade) is
                // never a reason to fail it: wait for as long as the owner is
                // live, stopping only if the run itself is cancelled.
                homeboy_core::runtime_promotion::pin_cook_generation_while_owner_live(
                    run_id,
                    || {
                        store
                            .read_record(run_id)
                            .ok()
                            .is_some_and(|record| record.state() == RunExecutionState::Cancelled)
                    },
                    |_| {},
                )
                .map(Some)
            }
        }
        Err(error) => Err(error),
    }
}

/// Held execution-subject ownership. Dropping it unlocks explicitly: a child
/// another thread is spawning holds a copy of the descriptor until it execs, so
/// closing ours alone would leave the subject owned by nobody.
#[derive(Debug)]
pub(crate) struct ExecutionSubjectLock(pub(super) std::fs::File);

impl Drop for ExecutionSubjectLock {
    fn drop(&mut self) {
        let _ = fs4::fs_std::FileExt::unlock(&self.0);
    }
}

/// Crash-released subject ownership, shared with explicit rearm/placement.
/// A live child is never superseded by a timeout or a blocking writer.
pub(crate) fn try_execution_subject_lock_in_store(
    store: &AgentTaskLifecycleStore,
    subject: &str,
) -> Result<Option<ExecutionSubjectLock>> {
    use fs4::fs_std::FileExt;
    let root = store.data_root().join("agent-task-execution-locks");
    std::fs::create_dir_all(&root)
        .map_err(|error| Error::internal_io(error.to_string(), Some(root.display().to_string())))?;
    let path = root.join(format!(
        "{}.lock",
        crate::agent_task_lifecycle::sanitize_run_id(subject)
    ));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))?;
    match lock.try_lock_exclusive() {
        Ok(true) => Ok(Some(ExecutionSubjectLock(lock))),
        Ok(false) => Ok(None),
        Err(error) => Err(Error::internal_io(
            error.to_string(),
            Some(path.display().to_string()),
        )),
    }
}

/// Validate immutable input hashes/manifest and expand recorded content tokens
/// before the parsing/transport adapter sees a Cook request.
pub fn prepare_admission_arguments(binding: &Value, cook_id: &str) -> Result<Vec<String>> {
    use sha2::{Digest, Sha256};
    #[derive(Deserialize, Serialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct InputRef {
        kind: String,
        path: String,
        sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        argv_token: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Inputs {
        schema: String,
        cook_id: String,
        argv: Vec<String>,
        input_refs: Vec<InputRef>,
        input_manifest: InputRef,
    }
    let inputs: Inputs = serde_json::from_value(binding["admission_inputs"].clone())
        .map_err(|error| invalid(format!("invalid admission inputs: {error}")))?;
    if inputs.schema != "homeboy/cook-admission-inputs/v1" || inputs.cook_id != cook_id {
        return Err(invalid("admission inputs do not match their subject"));
    }
    let mut verified = Vec::new();
    for reference in inputs
        .input_refs
        .iter()
        .chain(std::iter::once(&inputs.input_manifest))
    {
        if !Path::new(&reference.path).is_absolute() {
            return Err(invalid("admission input path must be absolute"));
        }
        let bytes = std::fs::read(&reference.path)
            .map_err(|error| invalid(format!("admission input unavailable: {error}")))?;
        let digest = format!("sha256:{:x}", Sha256::digest(&bytes));
        if digest != reference.sha256 {
            return Err(invalid("admission input changed after acceptance"));
        }
        verified.push(bytes);
    }
    let manifest: Vec<InputRef> =
        serde_json::from_slice(&verified.pop().expect("verified manifest"))
            .map_err(|error| invalid(error.to_string()))?;
    if manifest != inputs.input_refs {
        return Err(invalid("admission manifest does not match frozen inputs"));
    }
    let mut argv = inputs.argv;
    for (reference, bytes) in inputs.input_refs.into_iter().zip(verified) {
        if let Some(token) = reference.argv_token {
            let content = String::from_utf8(bytes).map_err(|error| invalid(error.to_string()))?;
            for argument in &mut argv {
                if argument == &token {
                    *argument = content.clone();
                } else if let Some(flag) = argument
                    .strip_suffix(&token)
                    .filter(|flag| flag.ends_with('='))
                {
                    *argument = format!("{flag}{content}");
                }
            }
        }
    }
    let run_ids = argv
        .iter()
        .enumerate()
        .filter_map(|(index, argument)| {
            argument.strip_prefix("--run-id=").or_else(|| {
                (argument == "--run-id")
                    .then(|| argv.get(index + 1).map(String::as_str))
                    .flatten()
            })
        })
        .collect::<Vec<_>>();
    if run_ids.as_slice() != [cook_id] {
        return Err(invalid(
            "admission argv must select its exact Cook subject once",
        ));
    }
    Ok(argv)
}

#[cfg(test)]
pub(crate) mod execution_step_fixtures {
    use super::*;
    use homeboy_core::test_support::ControllerJobHarness;
    use std::time::{Duration, Instant};

    /// Queued-run transport with the default preflight and local dispatch.
    pub(crate) struct QueuedRunTransport;
    impl ExecutionStepTransport for QueuedRunTransport {
        fn admission(&self, _: Vec<String>, _: Option<String>) -> Result<i32> {
            panic!("queued run is not an admission")
        }
    }

    pub(crate) fn current_intent(
        store: &AgentTaskLifecycleStore,
        run_id: &str,
    ) -> ExecutionStepIntent {
        let record = store.read_record(run_id).unwrap();
        assert!(
            record.execution_step().pending_intent.is_none(),
            "draft must not enter the lifecycle snapshot"
        );
        current_execution_intent(store, &record)
            .unwrap()
            .expect("current execution intent")
    }

    /// A retryable interrupted spawn of `intent`'s exact step.
    pub(crate) fn terminal_delivery(
        intent: &ExecutionStepIntent,
    ) -> step_job::StepTerminalDelivery {
        step_job::StepTerminalDelivery {
            job_id: "stage-b-terminal".into(),
            key: intent.intent_id.clone(),
            request: intent.step.clone(),
            checkpoint: None,
            linked_durable_run_id: Some(intent.subject_id.clone()),
            child: None,
            outcome: step_job::StepTerminalOutcome::SpawnInterrupted,
            error: Some(
                json!({"message": "spawn interrupted before PID checkpoint", "retryable": true}),
            ),
            exit_code: None,
            cancelled: false,
            log_path: Default::default(),
            daemon_scope: None,
        }
    }

    /// Durable daemon job store whose lease holder never shares `intent`'s key.
    pub(crate) fn step_harness(
        intent: &ExecutionStepIntent,
        path: &Path,
        lease: &str,
    ) -> ControllerJobHarness {
        let mut holder = intent.step.clone();
        holder.key = format!("{lease}-holder");
        ControllerJobHarness::durable_queued(
            Arc::new(step_job::StepJobDriver),
            serde_json::to_value(holder).unwrap(),
            path,
            lease,
        )
        .unwrap()
    }

    /// Frozen local admission whose inputs live under `root`. A `prompt` adds
    /// one verified argv-token input.
    pub(crate) fn admission_binding(root: &Path, subject: &str, prompt: Option<&str>) -> Value {
        use sha2::{Digest, Sha256};
        let digest = |bytes: &[u8]| format!("sha256:{:x}", Sha256::digest(bytes));
        std::fs::create_dir_all(root).unwrap();
        let mut argv = json!(["homeboy", "agent-task", "cook", "--run-id", subject]);
        let refs = match prompt {
            Some(prompt) => {
                let path = root.join("prompt");
                std::fs::write(&path, prompt).unwrap();
                argv.as_array_mut()
                    .unwrap()
                    .push(json!("--prompt=homeboy-admission-ref:0"));
                json!([{"kind": "prompt", "path": path, "sha256": digest(prompt.as_bytes()),
                    "argv_token": "homeboy-admission-ref:0"}])
            }
            None => json!([]),
        };
        let manifest = serde_json::to_vec(&refs).unwrap();
        std::fs::write(root.join("manifest.json"), &manifest).unwrap();
        json!({
            "placement": {"requested": "local"},
            "admission_inputs": {
                "schema": "homeboy/cook-admission-inputs/v1", "cook_id": subject,
                "argv": argv, "input_refs": refs,
                "input_manifest": {"kind": "manifest", "path": root.join("manifest.json"),
                    "sha256": digest(&manifest)}
            }
        })
    }

    /// Run one `--exact` test of this binary until it writes `marker`, then
    /// kill it at that durable boundary.
    pub(crate) fn kill_test_child_at_marker(
        test: &str,
        env: &[(&str, &std::ffi::OsStr)],
        marker: &Path,
    ) {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .envs(env.iter().copied())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !marker.exists() {
            if Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{test} did not reach its boundary");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[cfg(test)]
mod input_tests {
    use super::execution_step_fixtures::admission_binding;
    use super::*;

    /// #18844: diagnose and summary name the spawn context and OS error, not
    /// only the `IO error` class.
    #[test]
    fn step_failure_reason_surfaces_the_diagnostic_context() {
        let error = Error::internal_io(
            "No such file or directory (os error 2)",
            Some("spawn step program /home/u/.local/bin/homeboy (deleted)".to_string()),
        );
        let diagnostic = json!({"message": error.message, "details": error.details});
        assert_eq!(
            diagnostic_root_cause(&diagnostic).unwrap(),
            "IO error: spawn step program /home/u/.local/bin/homeboy (deleted): No such file or directory (os error 2)"
        );
        assert_eq!(
            diagnostic_root_cause(&json!({"message": "specific cause"})).unwrap(),
            "specific cause"
        );
    }

    /// #19702: a recovery step that failed before a later publication of the
    /// candidate is superseded history, not a blocker beside the PR.
    #[test]
    fn publication_supersedes_a_failed_recovery_step() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let mut record: AgentTaskRunRecord = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-run/v1", "run_id": "run", "plan_id": "plan",
            "state": "succeeded", "submitted_at": "2026-01-01T00:00:00Z", "plan_path": "/plan",
        }))
        .unwrap();
        *record.metadata_for_test() = json!({});
        let step = record.execution_step_for_test();
        step.scheduling = Some(crate::agent_task_lifecycle::ExecutionScheduling {
            current_intent_id: Some("intent-1".into()),
            ..Default::default()
        });
        step.recovery_terminal = Some(crate::agent_task_lifecycle::RecoveryStepTerminal {
            intent_id: "intent-1".into(),
            job_id: "test-job".into(),
            exit_code: Some(1),
            outcome: step_job::StepTerminalOutcome::Exited,
            error: Some(json!({"message": "requested head does not match the checked-out branch"})),
        });
        use crate::agent_task_lifecycle::{DaemonJobOwner, RunOwnerRole, StoredRunOwner};
        record.set_run_owner_for_test(StoredRunOwner::job(
            RunOwnerRole::RecoveryStep,
            DaemonJobOwner {
                scope: Some("intent-1".into()),
                ..DaemonJobOwner::new("test-job")
            },
        ));
        let failed = homeboy_core::test_support::with_isolated_home(|_| {
            recovery_step_projection(&store, &record).unwrap()
        });
        assert_eq!(failed["state"], "failed");
        assert!(failed["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("requested head"));

        super::super::set_cook_delivery_artifact_for_test(
            record.cook_delivery_for_test(),
            "/finalization",
            json!({
                "status": "succeeded_partial",
                "pr_number": 19686,
                "pr_url": "https://github.com/Extra-Chill/homeboy/pull/19686",
            }),
        );
        let superseded = recovery_step_projection(&store, &record).unwrap();
        assert_eq!(superseded["state"], "superseded");
        assert!(superseded["failure"].is_null());
    }

    #[test]
    fn execution_step_inputs_reject_manifest_and_subject_substitution() {
        let root = tempfile::tempdir().unwrap();
        let mut binding = admission_binding(root.path(), "subject", Some("frozen mission"));
        assert!(prepare_admission_arguments(&binding, "another-subject").is_err());
        binding["admission_inputs"]["argv"][4] = json!("another-subject");
        assert!(prepare_admission_arguments(&binding, "subject")
            .unwrap_err()
            .message
            .contains("exact Cook subject"));
        binding["admission_inputs"]["argv"][4] = json!("subject");
        binding["admission_inputs"]["input_refs"][0]["argv_token"] = json!("substituted-token");
        assert!(prepare_admission_arguments(&binding, "subject")
            .unwrap_err()
            .message
            .contains("manifest does not match"));
    }

    #[test]
    fn execution_step_inputs_expand_only_verified_frozen_content() {
        let root = tempfile::tempdir().unwrap();
        let binding = admission_binding(root.path(), "subject", Some("frozen mission"));
        let argv = prepare_admission_arguments(&binding, "subject").unwrap();
        assert_eq!(argv.last().unwrap(), "--prompt=frozen mission");
        std::fs::write(root.path().join("prompt"), "changed mission").unwrap();
        assert!(prepare_admission_arguments(&binding, "subject")
            .unwrap_err()
            .message
            .contains("changed after acceptance"));
    }
}
