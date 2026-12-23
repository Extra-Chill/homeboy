//! The pure workflow state machine.
//!
//! `advance(definition, state, event, now) -> (state', commands)` is the only
//! place a workflow decides anything. It reads no clock, store, or process:
//! time arrives as `now_ms` and every fact about a step arrives as an event.
//! The driver commits the new state and the commands' effects in one store
//! transaction, so a crash either loses a whole decision or none of it, and
//! replaying the same events against a committed state is a no-op.
//!
//! Step submissions carry deterministic keys,
//! `<instance>/<step>/<iteration>/<attempt>` for runs and
//! `<instance>/<step>/<iteration>/item-<n>/<attempt>` for `foreach` items, so
//! a replayed submission converges on the same job. A step's outcome and
//! output are the result of its run in this instance; a definition that wants
//! another pass makes its final step re-admit the definition (see the
//! `workflow` command docs).
//!
//! A `foreach` step expands its items once its `needs` and `when` pass, runs
//! at most `max_parallel` of them at a time, and settles when every item has
//! settled: `succeeded` when its `join` passes, otherwise `partial_failure`
//! (some items succeeded) or `failed` (none did). Items are independent work,
//! so one item's failure neither cancels nor skips its siblings. A step whose
//! join failed only on items that reported a `recovery` command settles
//! `recoverable` instead: the instance ends `recoverable`, not `failed`, and
//! each such item keeps the command that recovers it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::definition::{Join, Retry, RetryRepeat, StepDefinition, StepKind, WorkflowDefinition};
use super::gate::GateFacts;
use super::template::{self, TemplateValues};
use super::timing::{phase_id, AttemptEnd};

pub const WORKFLOW_STATE_SCHEMA: &str = "homeboy/workflow-state/v1";

/// The outcome of a `foreach` item the instance ended before submitting.
pub const NEVER_STARTED: &str = "never_started";

/// Step outcomes that fail the instance.
pub const FAILURE_OUTCOMES: &[&str] = &["failed", "timed_out", "cancelled", "partial_failure"];

/// The outcome of a `foreach` step whose join failed only on recoverable
/// items: none failed terminally, and each unsuccessful item carries the
/// command that recovers it.
pub const RECOVERABLE: &str = "recoverable";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceStatus {
    Running,
    Succeeded,
    Failed,
    /// Every step settled and none failed, but at least one is `recoverable`.
    Recoverable,
    Cancelled,
    BudgetExhausted,
}

impl InstanceStatus {
    pub fn is_terminal(self) -> bool {
        self != Self::Running
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Recoverable => RECOVERABLE,
            Self::Cancelled => "cancelled",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepPhase {
    Pending,
    AwaitingApproval,
    Running,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryStop {
    RepeatedFailure,
}

/// The child exit code and its first recognizable error line, normalized by the driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureFingerprint {
    pub exit_code: i32,
    pub error_line: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepState {
    #[serde(default)]
    pub reused: bool,
    pub phase: StepPhase,
    /// Attempts submitted for the step.
    #[serde(default)]
    pub attempt: u32,
    /// The current (or last) submitted step key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// When the current attempt may start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// When the current attempt's child spawned; its timeout counts from here,
    /// so time queued for capacity is not execution time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// The outcome of the step's run in this instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    /// Fingerprint of the last finished attempt, including while a retry runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_fingerprint: Option<FailureFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_stopped: Option<RetryStop>,
    /// What the step's last finished attempt consumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<homeboy_engine_primitives::resource_usage::ResourceUsage>,
    /// A `foreach` step's items, once expanded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ItemState>,
}

/// One item of a `foreach` step: its own attempts, key, and outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemState {
    pub item: Value,
    pub phase: StepPhase,
    #[serde(default)]
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_code: Option<String>,
    /// The command that recovers this item's unsuccessful result, when its
    /// step reported one: the item is recoverable, not terminally failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_fingerprint: Option<FailureFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_stopped: Option<RetryStop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<homeboy_engine_primitives::resource_usage::ResourceUsage>,
}

impl ItemState {
    fn pending(item: Value) -> Self {
        Self {
            item,
            phase: StepPhase::Pending,
            attempt: 0,
            key: None,
            started_at_ms: None,
            spawned_at_ms: None,
            timed_out: false,
            outcome: None,
            output: None,
            run_id: None,
            error: None,
            blocker_code: None,
            recovery: None,
            failure_fingerprint: None,
            retry_stopped: None,
            usage: None,
        }
    }

    fn succeeded(&self) -> bool {
        self.outcome.as_deref() == Some("succeeded")
    }

    /// Settled without succeeding, but with a command that recovers it.
    fn recoverable(&self) -> bool {
        !self.succeeded() && self.recovery.is_some()
    }
}

impl StepState {
    pub fn pending() -> Self {
        Self {
            reused: false,
            phase: StepPhase::Pending,
            attempt: 0,
            key: None,
            started_at_ms: None,
            spawned_at_ms: None,
            timed_out: false,
            outcome: None,
            output: None,
            run_id: None,
            prompt: None,
            error: None,
            blocker_code: None,
            recovery: None,
            failure_fingerprint: None,
            retry_stopped: None,
            usage: None,
            items: Vec::new(),
        }
    }

    pub(crate) fn settled(&self) -> bool {
        self.phase == StepPhase::Done
    }

    pub(crate) fn succeeded(&self) -> bool {
        self.settled() && self.outcome.as_deref() == Some("succeeded")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceState {
    pub schema: String,
    #[serde(default)]
    pub timing: super::timing::WorkflowTiming,
    pub instance: String,
    pub inputs: BTreeMap<String, Value>,
    pub status: InstanceStatus,
    /// The pass of the step graph this instance runs. One instance runs one
    /// pass; a definition that wants another pass re-admits itself, which
    /// chains a new instance.
    pub iteration: u32,
    /// Step jobs submitted so far.
    pub step_runs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    pub steps: BTreeMap<String, StepState>,
    /// A step failed: no new step starts unless it is `always`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl InstanceState {
    pub fn new(
        definition: &WorkflowDefinition,
        instance: impl Into<String>,
        inputs: BTreeMap<String, Value>,
    ) -> Self {
        let iteration = if definition.next_pass.is_some() {
            inputs
                .get("iteration")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1)
        } else {
            1
        };
        Self {
            schema: WORKFLOW_STATE_SCHEMA.to_string(),
            timing: Default::default(),
            instance: instance.into(),
            inputs,
            status: InstanceStatus::Running,
            iteration,
            step_runs: 0,
            started_at_ms: None,
            steps: definition
                .steps
                .iter()
                .map(|step| (step.id.clone(), StepState::pending()))
                .collect(),
            failing: false,
            reason: None,
        }
    }

    /// Keys of submitted step jobs whose result this state still waits for.
    pub fn awaited_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        for step in self.steps.values() {
            if step.phase == StepPhase::Running {
                keys.extend(step.key.clone());
            }
            keys.extend(
                step.items
                    .iter()
                    .filter(|item| item.phase == StepPhase::Running)
                    .filter_map(|item| item.key.clone()),
            );
        }
        keys
    }

    /// Whether the awaited attempt with this key has a recorded spawn.
    pub fn spawn_observed(&self, key: &str) -> bool {
        match self.owner_of(key) {
            Some((id, None)) => self.steps[id].spawned_at_ms.is_some(),
            Some((id, Some(index))) => self.steps[id].items[index].spawned_at_ms.is_some(),
            None => true,
        }
    }

    /// The step (and `foreach` item index) a submitted step job belongs to.
    pub fn owner_of(&self, key: &str) -> Option<(&str, Option<usize>)> {
        self.steps.iter().find_map(|(id, step)| {
            if step.key.as_deref() == Some(key) {
                return Some((id.as_str(), None));
            }
            step.items
                .iter()
                .position(|item| item.key.as_deref() == Some(key))
                .map(|index| (id.as_str(), Some(index)))
        })
    }
}

/// How a step job ended, as the job ledger reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishedStatus {
    Succeeded,
    Failed,
    Cancelled,
}

impl FinishedStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepResult {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub status: FinishedStatus,
    /// A domain outcome that overrides `status` (a Cook's run state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Stable classification of a Cook's blocker, separate from its display text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_code: Option<String>,
    /// The command that recovers an unsuccessful result. A result that
    /// carries one is recoverable rather than terminally failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_fingerprint: Option<FailureFingerprint>,
    /// What the step's job consumed, recorded when it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<homeboy_engine_primitives::resource_usage::ResourceUsage>,
    /// When the step's child started, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// When the step's job ended; the driver may observe it later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
}

impl StepResult {
    /// How the attempt this result settles ended.
    fn attempt_end(
        &self,
        now_ms: u64,
        spawned_at_ms: Option<u64>,
        run_id: Option<String>,
    ) -> AttemptEnd {
        AttemptEnd {
            at_ms: self.finished_at_ms.unwrap_or(now_ms),
            started_at_ms: self.started_at_ms.or(spawned_at_ms),
            outcome: Some(self.recorded_outcome()),
            usage: self.usage.clone(),
            child_run_id: run_id,
        }
    }

    fn recorded_outcome(&self) -> String {
        self.outcome
            .clone()
            .unwrap_or_else(|| self.status.as_str().to_string())
    }
}

enum RetryDecision {
    Finish,
    Stop(RetryStop),
    RetryAfter(Option<u64>),
}

fn retry_decision(
    retry: Option<&Retry>,
    attempt: u32,
    outcome: &str,
    previous: &mut Option<FailureFingerprint>,
    result: &StepResult,
) -> RetryDecision {
    let current = result
        .failure_fingerprint
        .as_ref()
        .filter(|_| outcome == "failed");
    let repeated = current.is_some() && current == previous.as_ref();
    *previous = current.cloned();
    let Some(retry) = retry.filter(|retry| {
        outcome != "cancelled" && attempt <= retry.max && retry.on.iter().any(|on| on == outcome)
    }) else {
        return RetryDecision::Finish;
    };
    if repeated && retry.repeat == RetryRepeat::Stop {
        return RetryDecision::Stop(RetryStop::RepeatedFailure);
    }
    RetryDecision::RetryAfter(
        retry
            .backoff
            .as_deref()
            .and_then(|raw| crate::duration::parse_duration_parts(raw).ok())
            .map(|duration| duration.as_millis() as u64),
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The instance's first advance.
    Start,
    /// Time passed.
    Tick,
    StepFinished(StepResult),
    /// An awaited step job spawned its child.
    StepSpawned {
        key: String,
        at_ms: u64,
    },
    Approved {
        step: String,
        iteration: u32,
    },
    ApprovalDecided {
        step: String,
        iteration: u32,
        rejected: bool,
        output: Value,
    },
    /// The operator cancelled the instance: stop every step job it awaits.
    Cancel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubmissionKind {
    Exec {
        program: String,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    Homeboy {
        args: Vec<String>,
    },
    Cook {
        args: Vec<String>,
        cook_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_content: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepSubmission {
    pub key: String,
    pub step: String,
    pub iteration: u32,
    pub attempt: u32,
    #[serde(flatten)]
    pub kind: SubmissionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before_ms: Option<u64>,
    /// The step declared `capacity: none`: spawn without a Lab capacity slot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncapped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    SubmitStep(StepSubmission),
    CancelStep {
        key: String,
        reason: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        timed_out: bool,
    },
    Complete {
        status: InstanceStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// Decide the next state and the effects that must commit with it.
pub fn advance(
    definition: &WorkflowDefinition,
    state: &InstanceState,
    event: &Event,
    now_ms: u64,
) -> (InstanceState, Vec<Command>) {
    let mut machine = Machine {
        definition,
        state: state.clone(),
        commands: Vec::new(),
        now_ms,
    };
    if machine.state.status.is_terminal() {
        return (machine.state, Vec::new());
    }
    match event {
        Event::Start => {
            machine.state.started_at_ms.get_or_insert(now_ms);
        }
        Event::Tick => {}
        Event::StepFinished(result) => machine.finish(result),
        Event::StepSpawned { key, at_ms } => machine.spawned(key, *at_ms),
        Event::Approved { step, iteration } => machine.decide_approval(
            step,
            *iteration,
            false,
            serde_json::json!({"decision": "approved"}),
        ),
        Event::ApprovalDecided {
            step,
            iteration,
            rejected,
            output,
        } => {
            machine.decide_approval(step, *iteration, *rejected, output.clone());
        }
        Event::Cancel { reason } => {
            machine.cancel(reason.as_deref().unwrap_or("the workflow was cancelled"));
        }
    }
    if machine.state.started_at_ms.is_some() && !machine.state.status.is_terminal() {
        machine.enforce_deadline();
        machine.enforce_timeouts();
        machine.progress();
    }
    super::timing::capture(&mut machine.state, now_ms);
    (machine.state, machine.commands)
}

struct Machine<'a> {
    definition: &'a WorkflowDefinition,
    state: InstanceState,
    commands: Vec<Command>,
    now_ms: u64,
}

impl GateFacts for InstanceState {
    fn outcome(&self, step: &str) -> Option<&str> {
        self.steps.get(step)?.outcome.as_deref()
    }

    fn output(&self, step: &str) -> Option<&Value> {
        self.steps.get(step)?.output.as_ref()
    }
}

impl TemplateValues for InstanceState {
    fn input(&self, name: &str) -> Option<&Value> {
        self.inputs.get(name)
    }

    fn step_output(&self, step: &str) -> Option<&Value> {
        self.steps.get(step)?.output.as_ref()
    }

    fn step_run_id(&self, step: &str) -> Option<&str> {
        self.steps.get(step)?.run_id.as_deref()
    }

    fn instance(&self) -> &str {
        &self.instance
    }
}

/// The Cook id of one `foreach` item attempt.
fn foreach_item_cook_id(
    instance: &str,
    step: &str,
    iteration: u32,
    index: usize,
    attempt: u32,
) -> String {
    format!("{instance}-{step}-i{iteration}-n{index}-a{attempt}")
}

/// The workflow instance a Cook step belongs to, read back from its assigned id.
pub fn cook_step_instance(cook_id: &str) -> Option<&str> {
    let numbered = |segment: &str, prefix: char| {
        segment
            .strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let (rest, attempt) = cook_id.rsplit_once('-')?;
    let (rest, index_or_iteration) = rest.rsplit_once('-')?;
    let (scoped, iteration) = if numbered(index_or_iteration, 'n') {
        rest.rsplit_once('-')?
    } else {
        (rest, index_or_iteration)
    };
    if !(numbered(attempt, 'a') && numbered(iteration, 'i')) {
        return None;
    }
    // `scoped` is `<instance>-<step>`; an instance id ends in its 12-hex hash.
    scoped
        .match_indices('-')
        .map(|(at, _)| &scoped[..at])
        .rev()
        .find(|instance| {
            instance.starts_with("wf-")
                && instance.rsplit('-').next().is_some_and(|hash| {
                    hash.len() == 12
                        && hash
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
        })
}

/// The item record used both for admission and for the unchanged join output.
fn item_output(item: &ItemState) -> Value {
    let mut output = serde_json::json!({
        "item": item.item,
        "outcome": item.outcome,
        "run_id": item.run_id,
        "output": item.output,
        "error": item.error,
    });
    if let Some(recovery) = &item.recovery {
        output["recovery"] = Value::String(recovery.clone());
    }
    output
}

impl Machine<'_> {
    fn step_definition(&self, id: &str) -> &StepDefinition {
        self.definition
            .steps
            .iter()
            .find(|step| step.id == id)
            .expect("state steps match the pinned definition")
    }

    fn step(&mut self, id: &str) -> &mut StepState {
        self.state
            .steps
            .get_mut(id)
            .expect("state steps match the pinned definition")
    }

    fn finish(&mut self, result: &StepResult) {
        if let Some((id, index)) = self.state.steps.iter().find_map(|(id, step)| {
            step.items
                .iter()
                .position(|item| {
                    item.phase == StepPhase::Running
                        && item.key.as_deref() == Some(result.key.as_str())
                })
                .map(|index| (id.clone(), index))
        }) {
            self.finish_item(&id, index, result);
            return;
        }
        let Some(id) = self
            .state
            .steps
            .iter()
            .find(|(_, step)| {
                step.phase == StepPhase::Running && step.key.as_deref() == Some(result.key.as_str())
            })
            .map(|(id, _)| id.clone())
        else {
            // Not awaited: a replayed or superseded result.
            return;
        };
        let retry = self.step_definition(&id).retry.clone();
        let step = &self.state.steps[&id];
        let end = result.attempt_end(self.now_ms, step.spawned_at_ms, step.run_id.clone());
        self.state
            .timing
            .close(&phase_id(&id, None), step.attempt, end);
        let step = self.step(&id);
        let outcome = result.recorded_outcome();
        step.error = (outcome != "succeeded")
            .then(|| result.error.clone())
            .flatten();
        step.blocker_code = result.blocker_code.clone();
        step.recovery = result.recovery.clone();
        step.output = result.output.clone();
        step.run_id = result.run_id.clone();
        step.usage = result.usage.clone();
        match retry_decision(
            retry.as_ref(),
            step.attempt,
            &outcome,
            &mut step.failure_fingerprint,
            result,
        ) {
            RetryDecision::RetryAfter(backoff) => {
                // The finished attempt is no longer awaited, even if the
                // budget refuses the retry.
                step.phase = StepPhase::Pending;
                step.outcome = Some(outcome);
                self.launch(&id, backoff.map(|backoff| self.now_ms + backoff));
                return;
            }
            RetryDecision::Stop(reason) => step.retry_stopped = Some(reason),
            RetryDecision::Finish => {}
        }
        self.settle(&id, outcome);
    }

    /// Record when an awaited attempt's child spawned (first observation wins).
    fn spawned(&mut self, key: &str, at_ms: u64) {
        for step in self.state.steps.values_mut() {
            if step.phase == StepPhase::Running && step.key.as_deref() == Some(key) {
                step.spawned_at_ms.get_or_insert(at_ms);
                return;
            }
            if let Some(item) = step
                .items
                .iter_mut()
                .find(|item| item.phase == StepPhase::Running && item.key.as_deref() == Some(key))
            {
                item.spawned_at_ms.get_or_insert(at_ms);
                return;
            }
        }
    }

    fn decide_approval(&mut self, id: &str, iteration: u32, rejected: bool, output: Value) {
        if iteration != self.state.iteration {
            return;
        }
        if self
            .state
            .steps
            .get(id)
            .is_some_and(|step| step.phase == StepPhase::AwaitingApproval)
        {
            self.step(id).output = Some(output);
            self.settle(
                id,
                if rejected { "rejected" } else { "succeeded" }.to_string(),
            );
        }
    }

    fn finish_item(&mut self, id: &str, index: usize, result: &StepResult) {
        let retry = self.step_definition(id).retry.clone();
        let item = &self.state.steps[id].items[index];
        let end = result.attempt_end(self.now_ms, item.spawned_at_ms, item.run_id.clone());
        self.state
            .timing
            .close(&phase_id(id, Some(index)), item.attempt, end);
        let item = &mut self.step(id).items[index];
        let outcome = result.recorded_outcome();
        item.error = (outcome != "succeeded")
            .then(|| result.error.clone())
            .flatten();
        item.blocker_code = result.blocker_code.clone();
        item.recovery = (outcome != "succeeded")
            .then(|| result.recovery.clone())
            .flatten();
        item.output = result.output.clone();
        item.run_id = result.run_id.clone();
        item.usage = result.usage.clone();
        item.outcome = Some(outcome.clone());
        match retry_decision(
            retry.as_ref(),
            item.attempt,
            &outcome,
            &mut item.failure_fingerprint,
            result,
        ) {
            RetryDecision::RetryAfter(backoff) => {
                item.phase = StepPhase::Pending;
                self.launch_item(id, index, backoff.map(|backoff| self.now_ms + backoff));
                return;
            }
            RetryDecision::Stop(reason) => item.retry_stopped = Some(reason),
            RetryDecision::Finish => {}
        }
        item.phase = StepPhase::Done;
    }

    /// Cancel every awaited step job and end the instance as cancelled.
    fn cancel(&mut self, reason: &str) {
        for key in self.state.awaited_keys() {
            self.commands.push(Command::CancelStep {
                key,
                reason: reason.to_string(),
                timed_out: false,
            });
        }
        self.complete(InstanceStatus::Cancelled, Some(reason.to_string()));
    }

    /// Expand a `foreach` step into its items and start the first wave.
    fn expand(&mut self, id: &str) {
        let definition = self.step_definition(id).clone();
        let items = if let Some(source) = definition.per_item_source() {
            // Reserve stable indices now; the pump fills each value only after
            // the corresponding source item has finished all its attempts.
            Ok(vec![Value::Null; self.state.steps[&source].items.len()])
        } else {
            self.resolve_foreach(&definition)
        };
        match items {
            Err(error) => {
                self.step(id).error = Some(error);
                self.settle(id, "failed".to_string());
            }
            Ok(items) => {
                let step = self.step(id);
                step.phase = StepPhase::Running;
                step.attempt = 0;
                step.key = None;
                step.output = None;
                step.run_id = None;
                step.items = items.into_iter().map(ItemState::pending).collect();
                self.pump(id);
            }
        }
    }

    fn resolve_foreach(&self, definition: &StepDefinition) -> Result<Vec<Value>, String> {
        match definition.foreach.as_ref().expect("foreach step") {
            Value::Array(items) => Ok(items.clone()),
            Value::String(text) => template::resolve_value(text, &self.state).and_then(|value| {
                match value {
                    Value::Array(items) => Ok(items),
                    // A template that rendered JSON text is still an array.
                    Value::String(text) => match serde_json::from_str(&text) {
                        Ok(Value::Array(items)) => Ok(items),
                        _ => Err(format!("`foreach` resolved to `{text}`, not an array")),
                    },
                    other => Err(format!("`foreach` resolved to `{other}`, not an array")),
                }
            }),
            other => Err(format!("`foreach` is `{other}`, not an array")),
        }
    }

    /// Start pending items of a running `foreach` step up to `max_parallel`,
    /// then settle the step through its `join` once every item has settled.
    fn pump(&mut self, id: &str) {
        let definition = self.step_definition(id).clone();
        let limit = definition
            .max_parallel
            .map_or(usize::MAX, |max| max as usize);
        loop {
            if self.state.status.is_terminal() {
                return;
            }
            let step = &self.state.steps[id];
            let running = step
                .items
                .iter()
                .filter(|item| item.phase == StepPhase::Running)
                .count();
            let next = step
                .items
                .iter()
                .enumerate()
                .find(|(index, item)| {
                    item.phase == StepPhase::Pending
                        && item.attempt == 0
                        && definition.per_item_source().is_none_or(|source| {
                            self.state.steps[&source].items[*index].phase == StepPhase::Done
                        })
                })
                .map(|(index, _)| index);
            match next {
                Some(index) if running < limit => {
                    if let Some(source) = definition.per_item_source() {
                        self.step(id).items[index].item =
                            item_output(&self.state.steps[&source].items[index]);
                    }
                    self.launch_item(id, index, None);
                }
                _ => break,
            }
        }
        let step = &self.state.steps[id];
        if !step.items.iter().all(|item| item.phase == StepPhase::Done) {
            return;
        }
        let total = step.items.len();
        let succeeded = step.items.iter().filter(|item| item.succeeded()).count();
        let join = definition.join.unwrap_or(Join::All);
        let outcome = if join.passes(succeeded, total) {
            "succeeded"
        } else if step
            .items
            .iter()
            .all(|item| item.succeeded() || item.recoverable())
        {
            RECOVERABLE
        } else if succeeded == 0 {
            "failed"
        } else {
            "partial_failure"
        };
        let output = serde_json::json!({
            "total": total,
            "succeeded": succeeded,
            "join": join,
            "items": step.items.iter().map(item_output).collect::<Vec<_>>(),
        });
        self.step(id).output = Some(output);
        self.settle(id, outcome.to_string());
    }

    /// Submit the next attempt of one `foreach` item.
    fn launch_item(&mut self, id: &str, index: usize, not_before_ms: Option<u64>) {
        let definition = self.step_definition(id).clone();
        let uncapped = definition.capacity == super::definition::StepCapacity::None;
        let cpus = definition.cpus;
        let scope = ItemScope {
            state: &self.state,
            item: &self.state.steps[id].items[index].item,
        };
        let kind = match compile(&definition, &scope) {
            Ok(kind) => kind,
            Err(error) => {
                let item = &mut self.step(id).items[index];
                item.error = Some(error);
                item.outcome = Some("failed".to_string());
                item.phase = StepPhase::Done;
                return;
            }
        };
        if !self.reserve_run() {
            return;
        }
        let iteration = self.state.iteration;
        let instance = self.state.instance.clone();
        let now_ms = self.now_ms;
        let item = &mut self.step(id).items[index];
        item.attempt += 1;
        item.timed_out = false;
        item.spawned_at_ms = None;
        item.phase = StepPhase::Running;
        item.started_at_ms = Some(not_before_ms.unwrap_or(now_ms).max(now_ms));
        let attempt = item.attempt;
        let key = format!("{instance}/{id}/{iteration}/item-{index}/{attempt}");
        item.key = Some(key.clone());
        let kind = match kind {
            SubmissionKind::Cook {
                args,
                prompt_content,
                ..
            } => {
                let cook_id = foreach_item_cook_id(&instance, id, iteration, index, attempt);
                item.run_id = Some(cook_id.clone());
                SubmissionKind::Cook {
                    args,
                    cook_id,
                    prompt_content,
                }
            }
            other => other,
        };
        self.commands.push(Command::SubmitStep(StepSubmission {
            key,
            step: id.to_string(),
            iteration,
            attempt,
            kind,
            not_before_ms,
            uncapped,
            cpus,
        }));
    }

    fn settle(&mut self, id: &str, outcome: String) {
        let failure = FAILURE_OUTCOMES.contains(&outcome.as_str());
        let step = self.step(id);
        step.phase = StepPhase::Done;
        step.outcome = Some(outcome);
        if failure {
            let error = step.error.clone().or_else(|| {
                step.items
                    .iter()
                    .find(|item| {
                        item.outcome
                            .as_deref()
                            .is_some_and(|outcome| FAILURE_OUTCOMES.contains(&outcome))
                    })
                    .and_then(|item| item.error.clone())
            });
            self.state.failing = true;
            self.state.reason.get_or_insert_with(|| match error {
                Some(error) => format!("step `{id}` did not succeed: {error}"),
                None => format!("step `{id}` did not succeed"),
            });
        }
    }

    fn skip(&mut self, id: &str) {
        let step = self.step(id);
        step.phase = StepPhase::Done;
        step.outcome = Some("skipped".to_string());
        step.output = None;
        step.run_id = None;
        step.items.clear();
    }

    fn enforce_deadline(&mut self) {
        let Some(deadline) = self
            .definition
            .budget
            .as_ref()
            .and_then(|budget| budget.deadline.as_deref())
            .and_then(|raw| crate::duration::parse_duration_parts(raw).ok())
        else {
            return;
        };
        let started = self.state.started_at_ms.expect("started instance");
        if self.now_ms >= started + deadline.as_millis() as u64 {
            self.exhaust("the workflow deadline passed");
        }
    }

    fn enforce_timeouts(&mut self) {
        if self.state.status.is_terminal() {
            return;
        }
        let mut cancels = Vec::new();
        for step_definition in &self.definition.steps {
            let Some(timeout) = step_definition.timeout() else {
                continue;
            };
            let step = &self.state.steps[&step_definition.id];
            // An attempt still queued for its child has not started executing.
            let limit_ms = timeout.as_millis();
            let timeout_reason = |spawned: Option<u64>| {
                let elapsed_ms = u128::from(self.now_ms.saturating_sub(spawned?));
                (elapsed_ms >= limit_ms).then(|| {
                    format!("wall-clock limit of {limit_ms} ms exceeded; timed out after {elapsed_ms} ms")
                })
            };
            for (index, item) in step.items.iter().enumerate() {
                if item.phase == StepPhase::Running && !item.timed_out {
                    if let Some(reason) = timeout_reason(item.spawned_at_ms) {
                        cancels.push((
                            step_definition.id.clone(),
                            Some(index),
                            item.key.clone(),
                            reason,
                        ));
                    }
                }
            }
            if step.phase != StepPhase::Running || step.timed_out || !step.items.is_empty() {
                continue;
            }
            if let Some(reason) = timeout_reason(step.spawned_at_ms) {
                cancels.push((step_definition.id.clone(), None, step.key.clone(), reason));
            }
        }
        for (id, index, key, reason) in cancels {
            match index {
                Some(index) => self.step(&id).items[index].timed_out = true,
                None => self.step(&id).timed_out = true,
            }
            if let Some(key) = key {
                self.commands.push(Command::CancelStep {
                    key,
                    reason,
                    timed_out: true,
                });
            }
        }
    }

    fn exhaust(&mut self, reason: &str) {
        for key in self.state.awaited_keys() {
            self.commands.push(Command::CancelStep {
                key,
                reason: format!("workflow budget exhausted: {reason}"),
                timed_out: false,
            });
        }
        self.complete(InstanceStatus::BudgetExhausted, Some(reason.to_string()));
    }

    fn complete(&mut self, status: InstanceStatus, reason: Option<String>) {
        self.state.status = status;
        if reason.is_some() {
            self.state.reason = reason.clone();
        }
        self.close_open_work(status);
        self.commands.push(Command::Complete {
            status,
            reason: self.state.reason.clone(),
        });
    }

    /// A terminal instance starts nothing more and hears no more results: an
    /// event arriving after the terminal is ignored. So the same decision
    /// settles all open work. Every `foreach` item still waiting for its first
    /// submission settles as `never_started`, and every running attempt (whose
    /// child the terminal cancels) settles as `cancelled`, both naming why. The
    /// result lists every declared item, and none stays `running`.
    fn close_open_work(&mut self, status: InstanceStatus) {
        let cause = self
            .state
            .reason
            .clone()
            .unwrap_or_else(|| format!("the workflow ended {}", status.as_str()));
        let reason = match status {
            InstanceStatus::Cancelled => format!("cancelled before admission: {cause}"),
            InstanceStatus::BudgetExhausted => {
                format!("budget exhausted before admission: {cause}")
            }
            _ => format!("batch ended before admission: {cause}"),
        };
        let cancelled = format!("cancelled: {cause}");
        for step in self.state.steps.values_mut() {
            for item in &mut step.items {
                if item.phase == StepPhase::Pending && item.attempt == 0 {
                    item.phase = StepPhase::Done;
                    item.outcome = Some(NEVER_STARTED.to_string());
                    item.error = Some(reason.clone());
                } else if item.phase != StepPhase::Done {
                    item.phase = StepPhase::Done;
                    item.outcome = Some("cancelled".to_string());
                    item.error.get_or_insert_with(|| cancelled.clone());
                }
            }
            if matches!(step.phase, StepPhase::Running | StepPhase::AwaitingApproval) {
                step.phase = StepPhase::Done;
                step.outcome = Some("cancelled".to_string());
                step.error.get_or_insert_with(|| cancelled.clone());
            }
        }
    }

    /// Reserve one step run, or exhaust the budget. Returns whether to submit.
    fn reserve_run(&mut self) -> bool {
        let limit = self
            .definition
            .budget
            .as_ref()
            .and_then(|budget| budget.max_step_runs);
        if limit.is_some_and(|limit| self.state.step_runs >= limit) {
            self.exhaust("max_step_runs reached");
            return false;
        }
        self.state.step_runs += 1;
        true
    }

    /// Submit the next attempt of a step.
    fn launch(&mut self, id: &str, not_before_ms: Option<u64>) {
        let definition = self.step_definition(id).clone();
        let uncapped = definition.capacity == super::definition::StepCapacity::None;
        let cpus = definition.cpus;
        if definition.foreach.is_some() {
            self.expand(id);
            return;
        }
        let compiled = compile(&definition, &self.state);
        let kind = match compiled {
            Ok(kind) => kind,
            Err(error) => {
                self.step(id).error = Some(error);
                self.settle(id, "failed".to_string());
                return;
            }
        };
        if !self.reserve_run() {
            return;
        }
        let iteration = self.state.iteration;
        let instance = self.state.instance.clone();
        let now_ms = self.now_ms;
        let step = self.step(id);
        step.attempt += 1;
        step.timed_out = false;
        step.spawned_at_ms = None;
        step.phase = StepPhase::Running;
        step.started_at_ms = Some(not_before_ms.unwrap_or(now_ms).max(now_ms));
        let attempt = step.attempt;
        let key = format!("{instance}/{id}/{iteration}/{attempt}");
        step.key = Some(key.clone());
        let kind = match kind {
            SubmissionKind::Cook {
                args,
                prompt_content,
                ..
            } => {
                let cook_id = format!("{instance}-{id}-i{iteration}-a{attempt}");
                step.run_id = Some(cook_id.clone());
                SubmissionKind::Cook {
                    args,
                    cook_id,
                    prompt_content,
                }
            }
            other => other,
        };
        self.commands.push(Command::SubmitStep(StepSubmission {
            key,
            step: id.to_string(),
            iteration,
            attempt,
            kind,
            not_before_ms,
            uncapped,
            cpus,
        }));
    }

    fn progress(&mut self) {
        let fanning_out = self
            .state
            .steps
            .iter()
            .filter(|(_, step)| step.phase == StepPhase::Running && !step.items.is_empty())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in fanning_out {
            self.pump(&id);
        }
        self.schedule_ready_steps();
        if self.state.status.is_terminal() || !self.state.steps.values().all(StepState::settled) {
            return;
        }
        let recoverable = self
            .state
            .steps
            .iter()
            .find(|(_, step)| step.outcome.as_deref() == Some(RECOVERABLE))
            .map(|(id, step)| {
                let count = step.items.iter().filter(|item| item.recoverable()).count();
                format!(
                    "step `{id}` is recoverable: {count} of {} items need recovery",
                    step.items.len()
                )
            });
        if self.state.failing {
            self.complete(InstanceStatus::Failed, None);
        } else if let Some(reason) = recoverable {
            self.complete(InstanceStatus::Recoverable, Some(reason));
        } else {
            self.complete(InstanceStatus::Succeeded, None);
        }
    }

    /// Settle or start every pending step whose `needs` have settled, until
    /// nothing more changes.
    fn schedule_ready_steps(&mut self) {
        loop {
            let mut changed = false;
            for definition in &self.definition.steps {
                if self.state.status.is_terminal() {
                    return;
                }
                let id = definition.id.as_str();
                if self.state.steps[id].phase != StepPhase::Pending {
                    continue;
                }
                let source = definition.per_item_source();
                if let Some(source) = &source {
                    let upstream = &self.state.steps[source];
                    if upstream.phase == StepPhase::Pending {
                        continue;
                    }
                }
                let needs = definition
                    .needs
                    .iter()
                    .filter(|need| source.as_ref() != Some(*need))
                    .map(|need| &self.state.steps[need])
                    .collect::<Vec<_>>();
                if !needs.iter().all(|need| need.settled()) {
                    continue;
                }
                // Rejection is not an instance failure. An explicit passing gate
                // that reads the rejected dependency can route its feedback.
                let needs_succeeded = needs
                    .iter()
                    .zip(
                        definition
                            .needs
                            .iter()
                            .filter(|need| source.as_ref() != Some(*need)),
                    )
                    .all(|(need, name)| {
                        need.succeeded()
                            || (need.outcome.as_deref() == Some("rejected")
                                && definition
                                    .when
                                    .as_ref()
                                    .is_some_and(|gate| gate.matches_rejection(name, &self.state)))
                    });
                // A per-item dependency is an admission gate, not a success
                // gate: failed source items are records too. A source that
                // never expanded (skipped or failed to resolve) still blocks
                // its dependents under the usual dependency rules.
                let source_unavailable = source.as_ref().is_some_and(|source| {
                    let step = &self.state.steps[source];
                    step.settled() && !step.succeeded() && step.items.is_empty()
                });
                if (!needs_succeeded
                    || source_unavailable
                    || (self.state.failing && source.is_none()))
                    && !definition.always
                {
                    self.skip(id);
                    changed = true;
                    continue;
                }
                if let Some(when) = &definition.when {
                    if !when.evaluate(&self.state) {
                        self.skip(id);
                        changed = true;
                        continue;
                    }
                }
                if let StepKind::Approval(approval) = definition.kind() {
                    let prompt = template::render(&approval.prompt, &self.state)
                        .unwrap_or_else(|_| approval.prompt.clone());
                    let step = self.step(id);
                    step.phase = StepPhase::AwaitingApproval;
                    step.prompt = Some(prompt);
                } else {
                    self.launch(id, None);
                }
                changed = true;
            }
            if !changed {
                return;
            }
        }
    }
}

/// Template values inside one `foreach` item: the instance plus `{{item}}`.
struct ItemScope<'a> {
    state: &'a InstanceState,
    item: &'a Value,
}

impl TemplateValues for ItemScope<'_> {
    fn input(&self, name: &str) -> Option<&Value> {
        self.state.input(name)
    }

    fn step_output(&self, step: &str) -> Option<&Value> {
        self.state.step_output(step)
    }

    fn step_run_id(&self, step: &str) -> Option<&str> {
        self.state.step_run_id(step)
    }

    fn instance(&self) -> &str {
        &self.state.instance
    }

    fn item(&self) -> Option<&Value> {
        Some(self.item)
    }
}

/// Render a step into the work it submits.
fn compile(
    definition: &StepDefinition,
    values: &dyn TemplateValues,
) -> Result<SubmissionKind, String> {
    let render = |text: &str| template::render(text, values);
    Ok(match definition.kind() {
        StepKind::Exec(exec) => SubmissionKind::Exec {
            program: exec.program.clone(),
            args: exec
                .args
                .iter()
                .map(|arg| render(arg))
                .collect::<Result<_, _>>()?,
            cwd: exec.cwd.as_deref().map(render).transpose()?,
        },
        StepKind::Homeboy(argv) => SubmissionKind::Homeboy {
            args: argv
                .iter()
                .map(|arg| render(arg))
                .collect::<Result<_, _>>()?,
        },
        StepKind::Cook(cook) => {
            let mut args = Vec::new();
            let mut prompt_content = None;
            for (key, value) in cook {
                if definition.literal_prompt && key == "prompt" {
                    let text = value
                        .as_str()
                        .ok_or("literal Cook prompt must be a string")?;
                    prompt_content = Some(render(text)?);
                    continue;
                }
                let flag = format!("--{key}");
                match value {
                    Value::Bool(true) => args.push(flag),
                    Value::Bool(false) | Value::Null => {}
                    // A whole-value template that resolves to an array
                    // repeats the flag, exactly like a literal array.
                    Value::String(text) => match template::resolve_value(text, values)? {
                        Value::Null => {}
                        Value::Array(items) => {
                            for item in items {
                                args.push(flag.clone());
                                args.push(match item {
                                    Value::String(text) => text,
                                    other => other.to_string(),
                                });
                            }
                        }
                        _ => {
                            args.push(flag);
                            args.push(render(text)?);
                        }
                    },
                    Value::Number(number) => {
                        args.push(flag);
                        args.push(number.to_string());
                    }
                    Value::Array(values) => {
                        for value in values {
                            args.push(flag.clone());
                            args.push(render(value.as_str().unwrap_or_default())?);
                        }
                    }
                    Value::Object(_) => return Err(format!("cook `{key}` cannot be an object")),
                }
            }
            SubmissionKind::Cook {
                args,
                cook_id: String::new(),
                prompt_content,
            }
        }
        StepKind::Approval(_) => unreachable!("approval steps never submit work"),
    })
}

#[cfg(test)]
#[path = "advance_tests.rs"]
mod tests;
