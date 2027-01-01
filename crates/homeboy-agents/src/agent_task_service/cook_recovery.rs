//! The one Cook recovery decision and its executor (#16049 slice 4, #15925).
//!
//! A stopped Cook used to leave its operator choosing between overlapping
//! verbs (`resume`, the retired `cook-continue [--rearm] [--artifact-id]`,
//! `retry --run`, the retired `retry --backend/--selector/--model` Cook route
//! rearm, `reconcile`, ...). [`cook_recovery_step`] is the single typed
//! decision over
//! the same inputs the legal-action classifier reads, and the classifier
//! derives its mutating action from it, so `status` "Next:" and
//! `agent-task recover` can never disagree.
//!
//! [`recover_cook`] resolves a Cook, attempt or batch-child ID to its Cook,
//! computes the step, and either reports it (`preflight`) or performs it by
//! calling the handler the step names through a [`CookRecoveryPerformer`]. It
//! adds no delivery logic of its own: continuation re-enters the Cook spine
//! through the CLI's Cook continuation handler.

use homeboy_core::cook_status::{CookStatus, GateVerdict};
use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ops::ControlFlow;

use crate::agent_task_lifecycle;

/// Schema of the report [`recover_cook`] returns.
pub const COOK_RECOVERY_SCHEMA: &str = "homeboy/agent-task-cook-recovery/v1";

/// The single correct next recovery step for a stopped Cook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CookRecoveryStep {
    /// Continue the Cook from its durable recipe. This also
    /// materializes a recipe-only attempt whose lifecycle record is absent.
    /// `rearm` first rearms the attempt's failed terminal continuation.
    Continue { rearm: bool },
    /// Re-run the recorded gates on the existing candidate, then publish.
    Regate,
    /// A fresh regate reproduced the previous gate environment failure.
    RepairGateEnvironment { reason: String, remediation: String },
    /// Retry publication verification on the current target, keeping the
    /// original candidate's green gate receipt intact.
    Reverify,
    /// Submit retained candidate-code gate evidence through Cook feedback.
    Repair,
    /// Recover a missing aggregate from the exact job-owning daemon.
    ReplayRunnerResult {
        runner_id: String,
        runner_job_id: String,
    },
    /// Submit the replay conflict or red target verdict as Cook feedback.
    RepairTarget,
    /// Reserve and run a fresh successor attempt (`retry --run`).
    /// `replaces_checkpoint`: the exact checkpoint no longer matches its
    /// destination, so the successor replaces it while preserving the
    /// evidence, and continuation overrides are refused.
    Retry { replaces_checkpoint: bool },
    /// A promotion claim is still held; reconcile it before anything else
    /// (`reconcile --apply`).
    Reconcile,
    /// The verified candidate is unpublished; publish it from the durable Cook
    /// record.
    Publish,
    /// The Cook produced no candidate patch, but the destination worktree's
    /// branch holds commits ahead of its recorded base: the operator's verified
    /// work is the candidate. Adopt that exact revision into the Cook
    /// (`agent-task recover <cook> --candidate-ref <head-sha>`) instead of
    /// replaying provider work that would end `no_changes` again (#16181).
    Adopt { candidate_ref: String },
    /// The Cook failed before materializing, so it has no recipe or attempt
    /// to continue. Admit the same Cook request again from its recorded
    /// admission inputs under a fresh run id, linking the two runs.
    Relaunch,
    /// The previous `recover` already performed `repeated` from this exact
    /// durable state and left it unchanged. Performing it again would loop, so
    /// recovery names the `blocker` instead (#17650). `attempts` names the
    /// attempts whose recovery reproduced the identical deterministic blocker
    /// on the identical candidate (#19788).
    Blocked {
        repeated: String,
        blocker: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attempts: Vec<String>,
        /// The command that changes the Cook's input, when the blocked step
        /// named one; otherwise the Cook can only be cancelled (#20316).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_command: Option<String>,
    },
    /// The attempt budget is spent; the operator must start a new Cook.
    FeedbackHandoff { command: String },
    /// Nothing `recover` can perform; `reason` names what is required.
    None { reason: String },
    /// Every gate that rejected the candidate also fails on the immutable
    /// The Cook failed on an input error (unresolvable base, merged or closed
    /// PR, duplicate Cook) that `recover` would replay unchanged. `reason`
    /// says why; `operator_step` is the command that changes the input
    /// (#20075).
    NotRecoverable {
        reason: String,
        operator_step: String,
    },
    /// A deterministic dependency install stopped the Cook before the agent
    /// ran. Replaying the recorded recipe repeats it, so `recover` performs
    /// nothing; `reason` names the step, its component and where it ran,
    /// `reproduce` re-runs the install there, and `rerun` starts a fresh Cook
    /// that skips dependency hydration (#20634).
    DependencyHydrationFailed {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reproduce: Option<String>,
        rerun: String,
    },
}

/// A rendered next command; `show` marks a read-only status action.
pub struct CookRecoveryNextAction {
    pub label: String,
    pub command: String,
    pub show: bool,
}

/// The regate flags decided from the recipe and candidate record already read.
#[derive(Debug, Clone, Default)]
pub struct CookRegateHint {
    placement_flag: Option<&'static str>,
    needs_reason: bool,
}

impl CookRegateHint {
    pub(super) fn from_evidence(
        recipe: Option<&super::cook_recipe::AgentTaskCookRecipe>,
        record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
    ) -> Self {
        let placement = recipe.and_then(|recipe| {
            gate_placement_from_recipe(recipe, &CookRegateInputs::default()).ok()
        });
        use homeboy_control_plane_contract::ControlPlaneGatePlacement;
        let placement_flag = match placement {
            Some(ControlPlaneGatePlacement::Lab { .. }) => Some(""),
            _ if homeboy_core::placement_policy::local_denial().is_none() => Some(""),
            Some(ControlPlaneGatePlacement::Local) => homeboy_core::server::list()
                .is_ok_and(|servers| servers.iter().any(|server| server.runner.is_some()))
                .then_some(" --placement lab"),
            None => None,
        };
        Self {
            placement_flag,
            needs_reason: record
                .is_some_and(super::cook_promotion::replacement_gate_rerun_needs_reason),
        }
    }

    pub(crate) fn for_record(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Self {
        let recipe = super::load_recipe_for_attempt(&record.run_id, Some(record))
            .ok()
            .flatten();
        Self::from_evidence(recipe.as_ref(), Some(record))
    }

    fn resolve(id: &str) -> Self {
        let recipe = regate_recipe(id).ok().flatten();
        let record = regate_hint_record(id, recipe.as_ref());
        Self::from_evidence(recipe.as_ref(), record.as_ref())
    }

    pub fn actions(&self, id: &str) -> (Option<String>, String) {
        let regate = self.placement_flag.map(|placement| {
            format!(
                "{}{placement}{}",
                candidate_regate_command(id),
                regate_reason_flag(self.needs_reason)
            )
        });
        (regate, external_gate_proof_command(id))
    }

    pub(crate) fn recovery_command(&self, id: &str) -> String {
        let (regate, external) = self.actions(id);
        regate.map_or(external, |regate| {
            format!("{regate} [--verify '<COMMAND>'] [--gate-timeout-seconds <SECONDS>] [--gate-no-progress-timeout-seconds <SECONDS>]")
        })
    }
}

impl CookRecoveryStep {
    /// A policy-allowed gate rerun, if possible, and the external proof alternative.
    pub fn candidate_regate_actions(id: &str) -> (Option<String>, String) {
        CookRegateHint::resolve(id).actions(id)
    }

    /// When the explicitly requested Lab is unavailable, suggest a deliberate
    /// move to the controller if allowed, or external proof otherwise.
    pub fn unavailable_lab_regate_action(id: &str) -> String {
        explicit_local_regate_action(id, || {
            let recipe = regate_recipe(id).ok().flatten();
            regate_hint_record(id, recipe.as_ref())
                .as_ref()
                .is_some_and(super::cook_promotion::replacement_gate_rerun_needs_reason)
        })
        .unwrap_or_else(|| external_gate_proof_command(id))
    }

    /// Every operator action for this step, primary first. Only a dependency
    /// hydration stop offers more than [`Self::next_action`].
    fn next_actions(
        &self,
        prefix: &str,
        run_id: &str,
        hint: Option<&CookRegateHint>,
    ) -> Vec<CookRecoveryNextAction> {
        if *self == Self::Reverify {
            let id = homeboy_core::error::posix_quote_arg(run_id);
            return vec![
                self.render_next_action(prefix, run_id, hint),
                CookRecoveryNextAction {
                    label: "publish a clean replay with operator evidence".into(),
                    command: format!(
                        "{prefix} agent-task recover {id} --publish --evidence '<EVIDENCE>'"
                    ),
                    show: false,
                },
                CookRecoveryNextAction {
                    label:
                        "publish a clean replay and leave verification to the pull request's checks"
                            .into(),
                    command: format!("{prefix} agent-task recover {id} --publish --verify-ci"),
                    show: false,
                },
            ];
        }
        let Self::DependencyHydrationFailed {
            reason,
            reproduce,
            rerun,
        } = self
        else {
            return vec![self.render_next_action(prefix, run_id, hint)];
        };
        let action = |label: String, command: &String| CookRecoveryNextAction {
            label,
            command: command.clone(),
            show: false,
        };
        reproduce
            .iter()
            .map(|command| {
                action(
                    format!("{reason} Reproduce the install in its cwd."),
                    command,
                )
            })
            .chain(std::iter::once(action(
                "start a fresh Cook with the original arguments that skips dependency hydration"
                    .to_string(),
                rerun,
            )))
            .collect()
    }

    /// Render the next command with the runner-aware `prefix`.
    pub fn next_action(&self, prefix: &str, run_id: &str) -> CookRecoveryNextAction {
        self.render_next_action(prefix, run_id, None)
    }

    fn render_next_action(
        &self,
        prefix: &str,
        run_id: &str,
        hint: Option<&CookRegateHint>,
    ) -> CookRecoveryNextAction {
        if matches!(self, Self::DependencyHydrationFailed { .. }) {
            return self
                .next_actions(prefix, run_id, hint)
                .into_iter()
                .next()
                .expect("a hydration stop always names a rerun");
        }
        let command = |args: &[&str]| super::cook_recovery_command_with_prefix(prefix, args);
        let (label, command) = match self {
            Self::Blocked {
                blocker,
                next_command: Some(next),
                ..
            } => (format!("recovery made no progress: {blocker}"), next.clone()),
            Self::Blocked { blocker, .. } => (
                format!("recovery made no progress: {blocker}; cancel this Cook"),
                command(&["cancel", run_id]),
            ),
            Self::None { reason } if reason.contains("--publish-partial") => (
                reason.clone(),
                command(&["recover", run_id, "--publish-partial"]),
            ),
            Self::None { reason } => (
                reason.clone(),
                super::cook_timeout::explicit_timeout_command(reason)
                    .map(str::to_owned)
                    .unwrap_or_else(|| command(&["status", run_id])),
            ),
            Self::NotRecoverable {
                reason,
                operator_step,
            } => (reason.clone(), operator_step.clone()),
            Self::FeedbackHandoff { command } => (
                "the feedback attempt budget is spent; apply the feedback in a new Cook".to_string(),
                command.clone(),
            ),
            Self::Adopt { candidate_ref } => (
                "adopt the preserved candidate".to_string(),
                command(&["recover", run_id, "--candidate-ref", candidate_ref]),
            ),
            Self::Relaunch => (
                "requeue the Cook from its recorded admission inputs (same task and notification route, fresh run id)".to_string(),
                command(&["recover", run_id]),
            ),
            Self::RepairTarget => (
                "repair the retained candidate against the current target".to_string(),
                command(&["recover", run_id]),
            ),
            Self::Reverify => (
                "retry verification on the current target; the candidate's original gates passed".to_string(),
                command(&["recover", run_id, "--regate"]),
            ),
            Self::RepairGateEnvironment { reason, remediation } => (
                format!("Repair the gate environment first: {reason}\n{remediation}"),
                match hint.map(|hint| hint.actions(run_id)) {
                    Some((regate, external)) => regate.unwrap_or(external),
                    None => command(&["recover", run_id, "--regate"]),
                },
            ),
            Self::Repair | Self::Regate => {
                let (regate, external) = match hint {
                    Some(hint) => hint.actions(run_id),
                    None => Self::candidate_regate_actions(run_id),
                };
                match regate {
                    Some(regate) => (format!("re-verify the existing candidate, or record candidate-bound proof with `{external}`"), regate),
                    None => ("record candidate-bound proof for the existing candidate".to_string(), external),
                }
            }
            Self::ReplayRunnerResult { .. } => (
                "replay_runner_result: recover the aggregate from the daemon job log".to_string(),
                command(&["recover", run_id]),
            ),
            Self::Retry {
                replaces_checkpoint: true,
            } => (
                "the exact checkpoint no longer matches its destination; retry with a replacement attempt that preserves the evidence".to_string(),
                command(&["recover", run_id]),
            ),
            _ => (
                "perform the Cook's next recovery step".to_string(),
                command(&["recover", run_id]),
            ),
        };
        CookRecoveryNextAction {
            label,
            command,
            show: (matches!(self, Self::None { .. }) && self.explicit_timeout_command().is_none())
                || matches!(self, Self::NotRecoverable { operator_step, .. }
                    if operator_step.starts_with("gh pr view ")
                        || operator_step.starts_with("homeboy agent-task status ")),
        }
    }

    /// The legal-action name status and notifications advertise for this
    /// step. `None` advertises no mutating action.
    pub fn action_name(&self) -> Option<&'static str> {
        Some(match self {
            Self::Continue { .. } => "resume",
            Self::Regate | Self::Reverify => "regate",
            Self::Repair | Self::RepairTarget => "repair",
            Self::ReplayRunnerResult { .. } => "replay_runner_result",
            Self::Retry { .. } => "retry",
            Self::Reconcile => "reconcile",
            Self::Publish => "publish",
            Self::Adopt { .. } => "adopt",
            Self::Relaunch => "relaunch",
            Self::FeedbackHandoff { .. } => "feedback_handoff",
            // Only an explicit `--regate` with new gates (or `--reason`)
            // acts; a bare `recover` refuses.
            Self::Blocked { .. }
            | Self::None { .. }
            | Self::NotRecoverable { .. }
            | Self::DependencyHydrationFailed { .. }
            | Self::RepairGateEnvironment { .. } => return None,
        })
    }

    /// No mutating step: nothing is legal, or the only one is blocked.
    pub fn is_none(&self) -> bool {
        matches!(
            self,
            Self::None { .. }
                | Self::Blocked { .. }
                | Self::NotRecoverable { .. }
                | Self::DependencyHydrationFailed { .. }
                | Self::RepairGateEnvironment { .. }
        )
    }

    pub(crate) fn none(reason: impl Into<String>) -> Self {
        Self::None {
            reason: reason.into(),
        }
    }

    /// The step for a Cook whose recorded failure is an input error.
    pub(crate) fn not_recoverable(error: &super::cook_input_error::CookInputError) -> Self {
        Self::NotRecoverable {
            reason: error.reason(),
            operator_step: error.operator_step(),
        }
    }

    pub(crate) fn explicit_timeout_command(&self) -> Option<&str> {
        match self {
            Self::None { reason } => super::cook_timeout::explicit_timeout_command(reason),
            _ => None,
        }
    }

    /// The legal action for this step, including an admitted explicit retry.
    pub(crate) fn recovery_actions(
        &self,
        prefix: &str,
        run_id: &str,
        hint: Option<&CookRegateHint>,
    ) -> Vec<super::AgentTaskCookRecoveryAction> {
        let command = self.render_next_action(prefix, run_id, hint).command;
        self.action_name()
            .or_else(|| self.explicit_timeout_command().map(|_| "resume"))
            .map(|action| super::AgentTaskCookRecoveryAction {
                action: action.to_string(),
                command,
            })
            .into_iter()
            .collect()
    }
}

/// Everything the step decision reads. These are exactly the facts the
/// legal-action classifier has always used, so both share one answer.
#[derive(Debug, Clone, Default)]
pub(crate) struct CookRecoveryInputs<'a> {
    /// The attempt's one classified run state: its status, whether recovery
    /// may act at all and whether the candidate is recoverable. Only a
    /// recipe-only attempt, which has no legal recovery, lacks one.
    pub run_state: Option<agent_task_lifecycle::CookRunState>,
    /// A durable lifecycle record exists for the attempt.
    pub recovery_legal: bool,
    pub input_error: Option<super::cook_input_error::CookInputError>,
    pub disconnected_runner: bool,
    /// Another controller holds the Cook's kernel driver lock right now.
    pub live_driver: bool,
    /// A live owner still holds the attempt's running promotion claim.
    pub blocking_claim: bool,
    /// Retry (or continuation) admission accepted this attempt.
    pub retry_admitted: bool,
    /// Operator findings waiting for a fresh provider attempt.
    pub pending_operator_feedback: bool,
    pub feedback_handoff: Option<&'a str>,
    /// Why retry admission refused this attempt, when it did.
    pub retry_refusal: Option<&'a str>,
    /// The attempt was cancelled without an operator request (a runner-side
    /// cancel, a wait budget) and retry admission accepts a
    /// fresh attempt from its plan. Continuation admission does not apply:
    /// the cancelled attempt has no terminal result to continue from.
    pub involuntary_cancellation_retry_admitted: bool,
    /// The checkpoint's typed recovery action is `replace_checkpoint`.
    pub exact_checkpoint_candidate_mismatch: bool,
    /// The attempt's terminal continuation failed and must be rearmed.
    pub continuation_rearm_required: bool,
    /// A completed terminal continuation cannot be claimed again.
    pub continuation_completed: bool,
    /// Why continuation's candidate admission refuses this attempt; recovery
    /// then has no continuation to perform.
    pub continuation_refusal: Option<&'a str>,
    /// Authoritative observation has no provider outcome to continue.
    pub provider_outcome_missing: bool,
    /// The selected outcome and delivery have no candidate to publish.
    pub candidate_missing: bool,
    /// A wall-clock provider timeout without a candidate requires an explicit override.
    pub provider_timeout_retry: Option<&'a str>,
    /// A dispatch or continuation error recorded after the agent ran.
    pub post_agent_failure: Option<&'a str>,
    /// The attempt whose recorded review form is consulted below.
    pub run_id: &'a str,
    /// `run_id`'s lifecycle record, as the caller already read it.
    pub record: Option<&'a agent_task_lifecycle::AgentTaskRunRecord>,
    /// `incomplete_reason` of a recorded review form that declares the task
    /// incomplete. Continuation re-reads that same terminal verdict, so it
    /// can never publish the candidate.
    pub agent_incomplete_reason: Option<&'a str>,
    /// The attempt's applied candidate failed (or never completed) its
    /// deterministic gates and holds no replacement proof yet.
    pub applied_gate_failure: bool,
    pub regate_ready: bool,
    pub candidate_code_gate_failure: bool,
    /// Why the applied candidate's only blocking gates also fail on the
    /// immutable base, when they do (#20291).
    /// The durable blocker recorded by harvest or delivery.
    pub delivery_blocker: Option<&'a super::CookDeliveryBlocker>,
    /// Applied, verified candidate with no publication receipt. Gates are
    /// never replayed for it (#16441).
    pub verified_unpublished: bool,
    /// HEAD of the destination worktree when its branch holds commits ahead
    /// of the recorded base (#16181). A terminal `no_changes` attempt in that
    /// state is adoptable: the operator's committed work is the candidate the
    /// provider could not produce.
    pub adoptable_candidate_ref: Option<&'a str>,
    /// The previous `recover` performed a step from this exact attempt and
    /// status without changing either (#17650).
    pub no_progress: Option<&'a CookRecoveryNoProgress>,
}

impl CookRecoveryInputs<'_> {
    fn cook_status(&self) -> Option<CookStatus> {
        self.run_state.as_ref()?.status.cook_status()
    }
}

/// The complete operator override for an agent-declared incomplete candidate.
pub(crate) fn incomplete_review_recovery_command(id: &str) -> String {
    format!(
        "homeboy agent-task recover {} --publish-partial",
        homeboy_core::error::posix_quote_arg(id)
    )
}

/// The command that re-gates the existing candidate, optionally replacing its
/// declared verify commands (#17802).
/// Decide the single next recovery step from durable Cook evidence. This is
/// the one planner: `status` "Next:", `diagnose`, `recover --preflight` and
/// `recover` all read their step from it, so none can name a step another
/// would not perform.
pub(crate) fn cook_recovery_step(inputs: &CookRecoveryInputs<'_>) -> CookRecoveryStep {
    let step = decide_cook_recovery_step(inputs);
    if step == CookRecoveryStep::Regate {
        if let Some(repair) = inputs.record.and_then(repeated_gate_environment_failure) {
            return repair;
        }
    }
    // Newly submitted feedback changes the next attempt's input even when
    // the preserved candidate fingerprint has not changed.
    if inputs.pending_operator_feedback
        && inputs.verified_unpublished
        && matches!(step, CookRecoveryStep::Retry { .. })
    {
        return step;
    }
    // Target re-verification can retry after the environment changes, even
    // when the candidate and target tips are unchanged.
    if step == CookRecoveryStep::Reverify {
        return step;
    }
    // The operator can change this environment without changing candidate
    // identity. An unsuccessful probe must not fence the next recovery.
    if inputs.cook_status() == Some(CookStatus::BlockedEnvironment)
        && !inputs
            .delivery_blocker
            .is_some_and(|blocker| blocker.recovery_step().is_some())
    {
        return step;
    }
    block_repeated_step(step, inputs.no_progress)
}

fn repeated_gate_environment_failure(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<CookRecoveryStep> {
    if record.cook_continuation_cancellation().is_some() {
        return None;
    }
    let history = super::recorded_promotion_history(record.cook_delivery()).ok()??;
    let [.., previous, latest] = history.as_slice() else {
        return None;
    };
    repeated_regate_repair(previous, latest)
}

fn repeated_regate_repair(previous: &Value, latest: &Value) -> Option<CookRecoveryStep> {
    if !latest["provenance"]["regate_gate_run"].is_object() {
        return None;
    }
    let (_, gate) = super::first_rejecting_gate(latest)?;
    let (_, prior_gate) = super::first_rejecting_gate(previous)?;
    let evidence = &gate["failure_evidence"];
    let prior = &prior_gate["failure_evidence"];
    let message = evidence["summary"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    if evidence["classification"] != "environment"
        || prior["classification"] != evidence["classification"]
        || prior["summary"].as_str() != Some(message)
        || super::gate_failure_projection(latest, None)?["reason"] != "gate_environment_unavailable"
        || super::gate_failure_projection(previous, None)?["reason"]
            != "gate_environment_unavailable"
    {
        return None;
    }
    let remediation = evidence["agent_feedback"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or("Repair the reported failure where the gates ran before retrying verification.");
    let revealed = gate["visibility"] != "private"
        || gate["reveal_policy"].as_str().unwrap_or("full_evidence") == "full_evidence";
    Some(CookRecoveryStep::RepairGateEnvironment {
        reason: homeboy_core::redaction::redact_string(if revealed {
            message
        } else {
            "A private gate reported the same environment failure again."
        }),
        remediation: homeboy_core::redaction::redact_string(if revealed {
            remediation
        } else {
            "Ask the private gate owner to repair its environment."
        }),
    })
}

fn block_repeated_step(
    step: CookRecoveryStep,
    no_progress: Option<&CookRecoveryNoProgress>,
) -> CookRecoveryStep {
    match (no_progress, step.action_name()) {
        // A reproduced deterministic blocker blocks every step that would act
        // on the same candidate again; only reconciling a held claim is not a
        // repeat of the recovery (#19788).
        (Some(previous), Some(action))
            if previous.step == action
                || (previous.fingerprint.is_some() && action != "reconcile") =>
        {
            CookRecoveryStep::Blocked {
                repeated: previous.step.clone(),
                blocker: previous.blocker.clone(),
                attempts: previous.attempts.clone(),
                next_command: previous.next_command.clone(),
            }
        }
        _ => step,
    }
}

fn decide_cook_recovery_step(inputs: &CookRecoveryInputs<'_>) -> CookRecoveryStep {
    if !inputs.recovery_legal {
        return CookRecoveryStep::none(
            "No recovery command is legal because the durable recipe has no lifecycle record. Start a fresh Cook after preserving the recipe reference for investigation.",
        );
    }
    // A live driver owns every transition of its Cook; any step recovery
    // took would race it, and `diagnose` reports the same Cook as running.
    if inputs.live_driver {
        return CookRecoveryStep::none(live_driver_reason(inputs.run_id));
    }
    if inputs.record.is_some_and(removed_runner_attempt) {
        return CookRecoveryStep::Reconcile;
    }
    // The daemon running this attempt's controller job is gone, so nothing
    // will advance it: settle the orphan, then recover the settled attempt.
    // Continuing it in place would resume the dead generation's staging job.
    if inputs
        .run_state
        .as_ref()
        .is_some_and(|state| state.orphaned_owner.is_some())
    {
        return CookRecoveryStep::Reconcile;
    }
    if inputs.disconnected_runner && !inputs.pending_operator_feedback {
        return CookRecoveryStep::Continue { rearm: false };
    }
    let status = inputs.cook_status();
    if inputs.run_state.as_ref().is_some_and(|state| {
        !state.allows(homeboy_control_plane_contract::ControlPlaneAction::Recover)
    }) {
        return CookRecoveryStep::none(
format!(
            "The Cook is still in flight; watch it with `homeboy agent-task status {} --watch` instead.",
            inputs.run_id
        ));
    }
    if inputs.blocking_claim {
        return CookRecoveryStep::Reconcile;
    }
    // An input error fails identically on every replay; no feedback, retry
    // or continuation changes the input (#20075).
    if let Some(error) = &inputs.input_error {
        return CookRecoveryStep::not_recoverable(error);
    }
    if let Some(reason) = inputs
        .provider_timeout_retry
        .filter(|_| !inputs.pending_operator_feedback)
    {
        return CookRecoveryStep::none(reason);
    }
    if inputs.provider_outcome_missing && !inputs.pending_operator_feedback {
        if let Some(record) = inputs
            .record
            .filter(|record| record.run_id == inputs.run_id)
        {
            if let Some(step) = replay_runner_result_step(record) {
                return step;
            }
            if runner_result_replay_failed(record) {
                return if inputs.retry_admitted {
                    CookRecoveryStep::Retry {
                        replaces_checkpoint: false,
                    }
                } else {
                    CookRecoveryStep::none(format!(
                        "{}; retry admission refused: {}",
                        record
                            .controller_record()
                            .result_projection
                            .as_ref()
                            .and_then(|projection| projection.message.as_deref())
                            .unwrap_or("Runner result replay failed"),
                        inputs.retry_refusal.unwrap_or("retry is not admitted"),
                    ))
                };
            }
        }
    }
    let delivery_step = inputs
        .delivery_blocker
        .and_then(super::CookDeliveryBlocker::recovery_step);
    let needs_delivery_repair = delivery_step == Some(CookRecoveryStep::RepairTarget);
    if status == Some(CookStatus::BlockedEnvironment) && delivery_step.is_none() {
        if inputs.applied_gate_failure || inputs.regate_ready {
            return CookRecoveryStep::Regate;
        }
        if inputs.verified_unpublished {
            return CookRecoveryStep::Publish;
        }
        if inputs.retry_admitted {
            return CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            };
        }
    }
    if inputs.pending_operator_feedback
        && !matches!(
            status,
            Some(CookStatus::DraftPublished | CookStatus::SucceededPartial)
        )
        && (status != Some(CookStatus::Cancelled) || inputs.involuntary_cancellation_retry_admitted)
    {
        // A green candidate cannot see feedback that arrived after its prompt
        // froze. Reserve a new attempt rather than replaying its continuation.
        return if inputs.retry_admitted {
            CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            }
        } else if let Some(command) = inputs.feedback_handoff {
            CookRecoveryStep::FeedbackHandoff {
                command: command.to_string(),
            }
        } else if !inputs.verified_unpublished
            && !needs_delivery_repair
            && inputs.continuation_refusal.is_none()
            && !inputs.provider_outcome_missing
        {
            CookRecoveryStep::Continue {
                rearm: inputs.continuation_rearm_required,
            }
        } else {
            CookRecoveryStep::none(format!(
                "Pending operator feedback requires a revision, but retry admission refused this attempt: {}.",
                inputs.retry_refusal.unwrap_or("retry is not admitted")
            ))
        };
    }
    if needs_delivery_repair && !status.as_ref().is_some_and(status_is_settled) {
        return CookRecoveryStep::RepairTarget;
    }
    if inputs.candidate_code_gate_failure && !status.as_ref().is_some_and(status_is_settled) {
        return CookRecoveryStep::Repair;
    }
    // A publishable candidate whose agent declared the task incomplete stops
    // here whatever the gate status: rearming would replay provider work only
    // to re-read the same verdict (#16772).
    let publishable = (inputs.verified_unpublished
        || delivery_step == Some(CookRecoveryStep::Publish))
        && !needs_delivery_repair
        && !status.as_ref().is_some_and(status_is_settled);
    let recoverable = inputs
        .run_state
        .as_ref()
        .is_some_and(|state| state.recoverable);
    if recoverable || publishable {
        // An incomplete verdict on a candidate whose gates never passed is not
        // the last word: the candidate was never judged (or failed a gate the
        // operator may correct), so re-gating it is the step that makes
        // progress. The operator can still publish with a complete review
        // form once the gates pass (#17802).
        if inputs.agent_incomplete_reason.is_some()
            && inputs.applied_gate_failure
            && !publishable
            && !status.as_ref().is_some_and(status_is_settled)
        {
            return CookRecoveryStep::Regate;
        }
        if let Some(step) = agent_incomplete_stop(inputs) {
            return step;
        }
    }
    if inputs.verified_unpublished
        && delivery_step == Some(CookRecoveryStep::Reverify)
        && !status.as_ref().is_some_and(status_is_settled)
    {
        return CookRecoveryStep::Reverify;
    }
    // A gate-green candidate publishes; without a usable review form it
    // publishes as a draft (#17671).
    if publishable {
        return CookRecoveryStep::Publish;
    }
    if inputs.regate_ready && !status.as_ref().is_some_and(status_is_settled) {
        return CookRecoveryStep::Regate;
    }
    // The applied candidate failed its gates. When no continuation can re-verify
    // it, re-gating that exact candidate is the step `recover` performs on its
    // own; the operator can change the gate budgets or commands on that regate
    // (#18556). Replacement proof stays an explicit operator input.
    let regate_failed_candidate =
        inputs.applied_gate_failure && !status.as_ref().is_some_and(status_is_settled);
    // A stale destination checkpoint cannot authorize replacing a verified
    // candidate. Publication validates and uses its immutable candidate commit.
    if inputs.exact_checkpoint_candidate_mismatch && inputs.retry_admitted {
        return CookRecoveryStep::Retry {
            replaces_checkpoint: true,
        };
    }
    if let Some(blocker) = inputs.post_agent_failure {
        if regate_failed_candidate {
            return CookRecoveryStep::Regate;
        }
        if !status.as_ref().is_some_and(status_is_settled)
            && (inputs.provider_outcome_missing || inputs.continuation_refusal.is_some())
        {
            return CookRecoveryStep::none(format!(
                "The agent ran, but recovery cannot continue its candidate: {}. Original blocker: {blocker}. Inspect the retained work with `homeboy agent-task diagnose {}`.",
                inputs.continuation_refusal.unwrap_or("no durable provider outcome is available"),
                inputs.run_id
            ));
        }
    }
    if recoverable && inputs.continuation_completed {
        if regate_failed_candidate {
            return CookRecoveryStep::Regate;
        }
        return CookRecoveryStep::none(
format!(
            "The candidate's terminal continuation is already completed; inspect it with `homeboy agent-task diagnose {run}`, then publish it with `homeboy agent-task recover {run} --review-form @FORM.json` (include tool, model, and author in the document).",
            run = inputs.run_id
        ));
    }
    if status == Some(CookStatus::Gate(GateVerdict::NoChanges)) {
        if let Some(candidate_ref) = inputs.adoptable_candidate_ref {
            return CookRecoveryStep::Adopt {
                candidate_ref: candidate_ref.to_string(),
            };
        }
    }
    if status == Some(CookStatus::PreExecutionFailure)
        && inputs.continuation_rearm_required
        && inputs.continuation_refusal.is_none()
    {
        // Older Lab reports could label a successful provider result as a
        // pre-execution failure. Candidate admission, not that stale label,
        // authorizes replaying the failed terminal continuation.
        return continuation_step(inputs);
    }
    if status == Some(CookStatus::PreExecutionFailure) && inputs.applied_gate_failure {
        // Gate infrastructure can fail before a gate executes, after the
        // provider candidate was applied. Continue that candidate, not provider
        // execution; the recipe retains its admitted gate runner.
        return continuation_step(inputs);
    }
    if status == Some(CookStatus::PreExecutionFailure) {
        if inputs.retry_admitted {
            return CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            };
        }
        if let Some(refusal) = inputs.retry_refusal {
            return CookRecoveryStep::none(format!(
                "Retry admission refused this `pre_execution_failure` attempt: {refusal}. Inspect it with `homeboy agent-task diagnose {}`.",
                inputs.run_id
            ));
        }
    }
    // Only an operator's `agent-task cancel` settles a Cook. Any other cancel
    // left it without a result, and `agent-task retry` already admits a fresh
    // attempt, so `recover` performs that retry instead of reporting no step.
    if status == Some(CookStatus::Cancelled) && inputs.involuntary_cancellation_retry_admitted {
        return CookRecoveryStep::Retry {
            replaces_checkpoint: false,
        };
    }
    if status == Some(CookStatus::NoCandidate)
        && inputs.candidate_missing
        && inputs.agent_incomplete_reason.is_some()
    {
        return continuation_step(inputs);
    }
    let continuation_eligible = match status {
        Some(CookStatus::ReviewReady)
        | Some(CookStatus::GreenNoFinalize)
        | Some(CookStatus::IntentionalNoChange)
        | Some(CookStatus::NoCandidate)
        | Some(CookStatus::Cancelled)
        | Some(CookStatus::ExecutionBudgetExhausted)
        | Some(CookStatus::RetriesExhausted)
        | Some(CookStatus::PreExecutionFailure | CookStatus::DependencyHydrationFailed) => false,
        // Infrastructure deferral consumes neither a provider retry nor budget:
        // continuation re-verifies the already materialized candidate.
        Some(CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable)) => true,
        status if status.is_some_and(|status| status.is_gate_failure()) => inputs.retry_admitted,
        _ => true,
    };
    if status == Some(CookStatus::DependencyHydrationFailed) {
        if let Some(failure) = inputs
            .record
            .and_then(super::cook_hydration_failure::recorded_dependency_hydration_failure)
        {
            return CookRecoveryStep::DependencyHydrationFailed {
                reason: failure.reason(),
                reproduce: failure.reproduce_command(),
                rerun: super::cook_hydration_failure::skip_hydration_rerun_command(),
            };
        }
    }
    if !continuation_eligible {
        if status.is_some_and(|status| status.is_gate_failure()) && regate_failed_candidate {
            return CookRecoveryStep::Regate;
        }
        return CookRecoveryStep::none(format!(
            "Cook status `{}` admits no recovery step; inspect it with `homeboy agent-task diagnose {}`.",
            inputs
                .run_state
                .as_ref()
                .map_or("unknown", |state| state.status.as_str()),
            inputs.run_id
        ));
    }
    if regate_failed_candidate
        && inputs.continuation_refusal.is_some()
        && !inputs.provider_outcome_missing
        && inputs.agent_incomplete_reason.is_none()
    {
        return CookRecoveryStep::Regate;
    }
    continuation_step(inputs)
}

fn replay_runner_result_step(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<CookRecoveryStep> {
    (record.state().is_terminal()
        && super::runner_reported_success(record)
        && !runner_result_replay_failed(record))
    .then_some(())?;
    Some(CookRecoveryStep::ReplayRunnerResult {
        runner_id: record.runner_id()?.to_owned(),
        runner_job_id: record.runner_job_id()?.to_owned(),
    })
}

pub(super) fn runner_result_replay_failed(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    record
        .controller_record()
        .result_projection
        .as_ref()
        .is_some_and(|projection| {
            projection.source == Some(agent_task_lifecycle::RunnerResultSource::DaemonReplay)
        })
}

/// Whether `recover` fences a stalled continuation owner before performing
/// `step`. Continuing races the owner's gates; publishing a gate-green
/// candidate re-verifies it on a moved target, which must not run its gates
/// beside (or queue behind) the stalled owner's own gate work (#20304).
fn takes_over_stalled_continuation(step: &CookRecoveryStep) -> bool {
    matches!(
        step,
        CookRecoveryStep::Continue { rearm: false }
            | CookRecoveryStep::Publish
            | CookRecoveryStep::Reverify
    )
}

/// The attempt's controller job lost its daemon generation.
fn orphaned_attempt(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().is_ok_and(|store| {
        agent_task_lifecycle::CookRunState::of_in_store(record, &store)
            .orphaned_owner
            .is_some()
    })
}

/// Read the existing liveness classification without projecting or settling
/// runner state. Only explicit recovery applies the single-run reconciliation.
fn removed_runner_attempt(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    let Ok(store) = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() else {
        return false;
    };
    !record.state().is_terminal()
        && agent_task_lifecycle::observe_runner_job_in_store(&store, record).is_some_and(
            |evidence| {
                evidence.observation == agent_task_lifecycle::RunnerJobObservation::RunnerRemoved
            },
        )
        && super::discovery::discover_reconcile_run(record.clone())
            .liveness
            .is_some_and(super::discovery::AgentTaskLiveness::is_reconcilable)
}

/// The agent declared the task incomplete: no step that re-reads its verdict
/// can publish the candidate (#16772).
fn agent_incomplete_stop(inputs: &CookRecoveryInputs<'_>) -> Option<CookRecoveryStep> {
    inputs.agent_incomplete_reason.filter(|_| !inputs.candidate_missing).map(|reason| {
        CookRecoveryStep::none(format!(
            "The agent's review form declares the task incomplete: {reason}. Continuing would re-read the same verdict. Publish the green candidate as partial and file its remaining scope with `{command}`.",
            reason = reason.trim_end_matches('.'),
            command = incomplete_review_recovery_command(inputs.run_id)
        ))
    })
}

/// Record a harvest replay conflict as the run's typed delivery blocker.
pub(crate) fn record_base_conflict(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    message: String,
    paths: Vec<String>,
) -> Result<()> {
    lifecycle_store.record_cook_delivery_blocker(
        run_id,
        super::cook_delivery::CookDeliveryBlocker {
            code: super::cook_delivery::CookDeliveryBlockerCode::BaseConflict,
            message,
            paths,
            next_action: Some(format!(
                "homeboy agent-task recover {}",
                homeboy_core::error::posix_quote_arg(run_id)
            )),
            target_move: None,
            cause: Some("agent_task.candidate_replay_conflict".to_string()),
            evidence: super::cook_delivery::RECORDED_BLOCKER_EVIDENCE.to_string(),
            output: None,
        },
    )?;
    Ok(())
}

/// The authoritative delivery blocker, not one inferred from the promotion.
pub(crate) fn recorded_delivery_blocker(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<super::CookDeliveryBlocker> {
    record
        .cook_delivery()
        .delivery()?
        .blocker
        .filter(|blocker| blocker.evidence == super::cook_delivery::RECORDED_BLOCKER_EVIDENCE)
}

/// Continue the Cook, rearming its failed terminal continuation first.
fn continuation_step(inputs: &CookRecoveryInputs<'_>) -> CookRecoveryStep {
    if (inputs.candidate_missing || inputs.provider_outcome_missing)
        && (inputs.continuation_refusal.is_some() || inputs.agent_incomplete_reason.is_some())
    {
        return if inputs.retry_admitted {
            CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            }
        } else {
            CookRecoveryStep::none(format!(
                "{}; retry admission refused this attempt: {}. Inspect it with `homeboy agent-task diagnose {}`.",
                inputs.continuation_refusal.unwrap_or("No provider candidate exists"),
                inputs.retry_refusal.unwrap_or("retry is not admitted"),
                inputs.run_id
            ))
        };
    }
    // Continuation re-reads the same verdict when there is a candidate.
    if let Some(step) = agent_incomplete_stop(inputs) {
        return step;
    }
    if let Some(refusal) = inputs.continuation_refusal {
        return CookRecoveryStep::none(format!(
            "Continuation cannot admit this attempt's candidate: {refusal}. Inspect it with `homeboy agent-task diagnose {}`.",
            inputs.run_id
        ));
    }
    CookRecoveryStep::Continue {
        rearm: inputs.continuation_rearm_required,
    }
}

/// Statuses whose candidate is already delivered or deliberately left
/// unpublished; a green candidate there is never republished by `recover`.
fn status_is_settled(status: &CookStatus) -> bool {
    matches!(
        status,
        CookStatus::ReviewReady
            | CookStatus::DraftPublished
            | CookStatus::SucceededPartial
            | CookStatus::GreenNoFinalize
            | CookStatus::IntentionalNoChange
            | CookStatus::NoCandidate
            | CookStatus::Cancelled
    )
}

/// A resolved Cook and the step [`recover_cook`] would perform for it.
#[derive(Debug, Clone, Serialize)]
pub struct CookRecoveryPlan {
    pub cook_id: String,
    pub run_id: String,
    pub status: String,
    pub step: CookRecoveryStep,
    #[serde(skip)]
    pub regate_hint: CookRegateHint,
}

impl CookRecoveryPlan {
    pub fn next_action(&self, prefix: &str, id: &str) -> CookRecoveryNextAction {
        self.step
            .render_next_action(prefix, id, Some(&self.regate_hint))
    }

    pub fn next_actions(&self, prefix: &str, id: &str) -> Vec<CookRecoveryNextAction> {
        self.step.next_actions(prefix, id, Some(&self.regate_hint))
    }

    pub fn timed_out_regate_command(
        &self,
        record: &agent_task_lifecycle::AgentTaskRunRecord,
        id: &str,
    ) -> Option<String> {
        (record.run_id == self.run_id)
            .then(|| self.regate_hint.timed_out_command(&self.step, record, id))
            .flatten()
    }
}

/// Explicit operator inputs `recover` accepts in addition to the step. Each
/// reserves a fresh provider attempt with a changed parameter, so `recover`
/// never applies one on its own: the operator names it, and the continuation
/// handler validates it against the attempt's terminal state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookRecoveryOverrides {
    /// Larger provider timeout for the successor attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Provider route for the successor attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub acknowledge_model_override: bool,
}

impl CookRecoveryOverrides {
    pub fn is_empty(&self) -> bool {
        self.timeout_ms.is_none() && !self.has_route_override()
    }

    /// A provider route override is a rearm of the terminal attempt.
    pub fn has_route_override(&self) -> bool {
        self.backend.is_some() || self.selector.is_some() || self.model.is_some()
    }
}

/// Local account label for operator-authored recovery evidence.
pub fn local_operator() -> String {
    std::env::var("USER")
        .ok()
        .filter(|user| !user.trim().is_empty())
        .unwrap_or_else(|| "local-operator".into())
}

/// An externally produced, candidate-bound promotion report a regate records
/// instead of executing gates (`recover --regate --promotion`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CookExternalProof {
    pub promotion: Box<crate::agent_task_promotion::AgentTaskPromotionReport>,
    /// Explicit operator authorization (`--reason`).
    pub authorization: String,
    /// Invoking operator, captured before daemon admission.
    #[serde(default)]
    pub operator: String,
    /// SHA-256 of the supplied report bytes.
    #[serde(default)]
    pub report_sha256: String,
}

/// Operator inputs for `recover --regate` (#17802). Empty inputs re-run the
/// recorded gates unchanged. Replacement commands replace only the recorded
/// deterministic commands; the recorded gate environment, runner placement
/// and supervision are kept. They apply whether the candidate's original
/// gates failed, deferred or timed out: supplying them is the operator
/// authorization, recorded with the candidate's replacement gate proof so the
/// published evidence names the commands that passed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CookRegateInputs {
    /// Replacement verification commands (`--verify`, `--verify-file`,
    /// `--private-verify`, `--private-verify-file`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gates: Option<crate::agent_task_gate::VerifyGateOptions>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_component_lint_gate: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_component_test_gate: bool,
    /// Replacement wall-clock limit for each gate (`--gate-timeout-seconds`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_timeout_seconds: Option<u64>,
    /// Replacement no-progress window for each gate
    /// (`--gate-no-progress-timeout-seconds`); `0` disables it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_no_progress_timeout_seconds: Option<u64>,
    /// Operator-selected gate placement (`--placement local|lab`). It replaces
    /// the recorded placement, including the Lab runner a Lab Cook's gates
    /// follow (#19701).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<homeboy_control_plane_contract::ControlPlaneGatePlacement>,
    /// Record this external candidate-bound proof instead of executing gates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_proof: Option<CookExternalProof>,
    /// Operator authorization recorded when the regate reruns gates after an
    /// interrupted execution (`--reason`). A live owner
    /// still vetoes the rerun.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupted_rerun_authorization: Option<String>,
    /// Admission wait budget for a daemon-owned regate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_timeout: Option<std::time::Duration>,
}

impl CookRegateInputs {
    /// Refuse a forbidden placement before admitting work or replacing a queued gate.
    pub fn validate_placement(&self) -> Result<()> {
        if self.placement == Some(homeboy_control_plane_contract::ControlPlaneGatePlacement::Local)
        {
            if let Some(policy) = homeboy_core::placement_policy::local_denial() {
                return Err(homeboy_core::placement_policy::local_denied_by_host_error(
                    &policy,
                    "regate --placement local refused",
                    None,
                    None,
                ));
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        !self.changes_gate_policy()
            && self.interrupted_rerun_authorization.is_none()
            && self.admission_timeout.is_none()
    }

    fn changes_gate_policy(&self) -> bool {
        self.gates.is_some()
            || self.no_component_lint_gate
            || self.no_component_test_gate
            || self.gate_timeout_seconds.is_some()
            || self.gate_no_progress_timeout_seconds.is_some()
            || self.placement.is_some()
            || self.external_proof.is_some()
    }

    /// The gates a regate of `recipe` executes: the recorded gate policy with
    /// its placement default (the Lab runner a Lab attempt ran on), then these
    /// operator replacements. Every regate path and its recovery report read
    /// this one answer, so the reported placement is the one the gates use.
    pub(crate) fn recipe_gates(
        &self,
        recipe: &super::cook_recipe::AgentTaskCookRecipe,
    ) -> Result<crate::agent_task_gate::VerifyGateOptions> {
        let mut recorded: crate::agent_task_gate::VerifyGateOptions =
            serde_json::from_value(recipe.gate_policy.clone())
                .map_err(|error| Error::internal_json(error.to_string(), None))?;
        super::cook_recipe::default_gate_lab_runner_from_attempt_dispatch(
            &mut recorded,
            &recipe.promotion_transport["attempt_dispatch"],
        );
        let mut gates = self.apply(recorded);
        if self.gates.is_some() {
            super::validate_reviewer_visible_gates(
                gates
                    .verify
                    .iter()
                    .map(|program| ("--verify", program.as_str())),
                Some(&recipe.cook_id),
            )?;
            gates.select_extension_inputs()?;
            gates.validate_extension_inputs()?;
        }
        Ok(gates)
    }

    /// The gates a regate executes: the recorded policy with these operator
    /// replacements applied and plain lint gates scoped to the Cook base.
    pub fn apply(
        &self,
        mut recorded: crate::agent_task_gate::VerifyGateOptions,
    ) -> crate::agent_task_gate::VerifyGateOptions {
        use crate::agent_task_gate::lint_scope::{contains_lint, generated_component_lint};

        if self.no_component_lint_gate || self.no_component_test_gate {
            let drop_source = |source: &crate::agent_task_gate::AgentTaskGateInputSource| {
                match generated_component_gate(source) {
                    Some((_, "--no-component-lint-gate")) => self.no_component_lint_gate,
                    Some((_, "--no-component-test-gate")) => self.no_component_test_gate,
                    _ => false,
                }
            };
            recorded.verify.retain(|program| {
                !recorded
                    .input_sources
                    .iter()
                    .any(|source| drop_source(source) && source.describes_program(program))
            });
            recorded.input_sources.retain(|source| !drop_source(source));
        }
        if let Some(replacement) = &self.gates {
            if !replacement.verify.is_empty() {
                let retained_lint = if replacement
                    .verify
                    .iter()
                    .chain(&replacement.private_verify)
                    .any(|program| contains_lint(program))
                {
                    None
                } else {
                    generated_component_lint(&recorded)
                        .map(|(program, source)| (program.clone(), source.clone()))
                };
                recorded.verify = replacement.verify.clone();
                recorded.repro.clear();
                recorded.test_execution_plan = None;
                recorded.input_sources.retain(|source| {
                    source.visibility != homeboy_core::gate::HomeboyGateVisibility::Visible
                });
                if let Some((program, source)) = retained_lint {
                    recorded.verify.insert(0, program);
                    recorded.input_sources.insert(0, source);
                }
            }
            if !replacement.private_verify.is_empty() {
                recorded.private_verify = replacement.private_verify.clone();
                recorded.private_gate_reveal = replacement.private_gate_reveal;
                recorded.input_sources.retain(|source| {
                    source.visibility != homeboy_core::gate::HomeboyGateVisibility::Private
                });
            }
            recorded
                .input_sources
                .extend(replacement.input_sources.clone());
        }
        if let Some(seconds) = self.gate_timeout_seconds {
            recorded.gate_timeout_seconds = seconds;
            recorded.gate_environment.timeout_source =
                Some(crate::agent_task_gate::GateTimeoutSource::Flag);
        }
        if let Some(seconds) = self.gate_no_progress_timeout_seconds {
            recorded.gate_no_progress_timeout_seconds = seconds;
        }
        match &self.placement {
            Some(homeboy_control_plane_contract::ControlPlaneGatePlacement::Local) => {
                recorded.gate_environment.lab_runner = None;
                recorded.gate_environment.auto_offload = false;
            }
            Some(homeboy_control_plane_contract::ControlPlaneGatePlacement::Lab { runner_id }) => {
                recorded.gate_environment.lab_runner = Some(runner_id.clone());
            }
            None => {}
        }
        // A regate runs a plain lint gate in the same Cook-base differential
        // form admission resolves, whether the gate was replaced here or was
        // recorded before admission scoped it (#20317).
        crate::agent_task_gate::lint_scope::scope_plain_lint_gates(
            &mut recorded.verify,
            &mut recorded.private_verify,
            &recorded.repro,
            &mut recorded.input_sources,
        );
        recorded
    }

    /// The authorization recorded with the replacement gate proof. It names
    /// any replacement so reviewers can see which gates the candidate passed.
    pub fn authorization(&self) -> String {
        let mut authorization = "recover regate recorded deterministic gates".to_string();
        if let Some(gates) = &self.gates {
            authorization = format!(
                "recover --regate replaced the declared verify commands with: {}",
                gates
                    .verify
                    .iter()
                    .map(|command| format!("`{command}`"))
                    .chain(
                        (!gates.private_verify.is_empty())
                            .then(|| format!("{} private command(s)", gates.private_verify.len()))
                    )
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        // Budget overrides are operator authority: the published evidence
        // names the limits the candidate's gates ran under (#18556).
        let budgets = [
            self.gate_timeout_seconds
                .map(|seconds| format!("gate timeout {seconds}s")),
            self.gate_no_progress_timeout_seconds
                .map(|seconds| match seconds {
                    0 => "gate no-progress limit disabled".to_string(),
                    seconds => format!("gate no-progress limit {seconds}s"),
                }),
        ];
        let budgets = budgets.into_iter().flatten().collect::<Vec<_>>();
        if !budgets.is_empty() {
            authorization.push_str(&format!(" (operator-authorized {})", budgets.join(", ")));
        }
        authorization
    }
}

/// Identify Cook-generated component verification by provenance, not command text.
fn generated_component_gate(
    source: &crate::agent_task_gate::AgentTaskGateInputSource,
) -> Option<(&str, &'static str)> {
    use homeboy_core::gate::HomeboyGateVisibility::Visible;
    let label = source.label.as_deref();
    match (source.visibility, source.source_kind.as_str(), label) {
        (Visible, "homeboy-injected", Some(label))
            if label.starts_with("changed-component lint (") =>
        {
            Some((label, "--no-component-lint-gate"))
        }
        (Visible, "homeboy-injected" | "extension-inferred", Some(label))
            if label.starts_with("changed-component tests (") =>
        {
            Some((label, "--no-component-test-gate"))
        }
        (Visible, "extension-inferred", None) => Some((
            "extension-inferred component tests",
            "--no-component-test-gate",
        )),
        _ => None,
    }
}

fn replacement_component_gate_summary(gates: &crate::agent_task_gate::VerifyGateOptions) -> String {
    let retained = gates
        .input_sources
        .iter()
        .filter_map(generated_component_gate)
        .map(|(label, flag)| format!("{label} (drop with {flag})"))
        .collect::<Vec<_>>();
    format!(
        "Generated component gates kept: {}. Opt out with --no-component-lint-gate or --no-component-test-gate.",
        if retained.is_empty() { "none".to_string() } else { retained.join(", ") },
    )
}

fn gate_placement_from_recipe(
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    inputs: &CookRegateInputs,
) -> Result<homeboy_control_plane_contract::ControlPlaneGatePlacement> {
    use homeboy_control_plane_contract::ControlPlaneGatePlacement;
    Ok(
        match inputs.recipe_gates(recipe)?.gate_environment.lab_runner {
            Some(runner_id) => ControlPlaneGatePlacement::Lab { runner_id },
            None => ControlPlaneGatePlacement::Local,
        },
    )
}

fn regate_recipe(id: &str) -> Result<Option<super::cook_recipe::AgentTaskCookRecipe>> {
    if super::recipe_exists(id)? {
        super::load_recipe(id).map(Some)
    } else {
        super::load_recipe_for_attempt(id, None)
    }
}

fn regate_candidate_record(
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    id: &str,
    mut read: impl FnMut(&str) -> Option<agent_task_lifecycle::AgentTaskRunRecord>,
) -> Option<agent_task_lifecycle::AgentTaskRunRecord> {
    recipe.attempts.iter().rev().find_map(|attempt| {
        if id != recipe.cook_id && id != attempt.run_id {
            return None;
        }
        let record = read(&attempt.run_id)?;
        match super::cook_promotion::persisted_promotion_from_record(&attempt.run_id, &record) {
            Ok(Some(promotion)) => promotion.candidate.is_some(),
            // Gate dispatch may have failed before the promotion was persisted (#19427).
            Ok(None) => record.candidate().is_some(),
            Err(_) => false,
        }
        .then_some(record)
    })
}

fn regate_hint_record(
    id: &str,
    recipe: Option<&super::cook_recipe::AgentTaskCookRecipe>,
) -> Option<agent_task_lifecycle::AgentTaskRunRecord> {
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok()?;
    let subject = super::cook_recipe::read_once(&store, &[], id);
    recipe
        .and_then(|recipe| {
            regate_candidate_record(recipe, id, |run_id| {
                if run_id == id {
                    subject.clone()
                } else {
                    super::cook_recipe::read_once(&store, &[], run_id)
                }
            })
        })
        .or(subject)
}

fn explicit_local_regate_action(id: &str, needs_reason: impl FnOnce() -> bool) -> Option<String> {
    homeboy_core::placement_policy::local_denial()
        .is_none()
        .then(|| {
            format!(
                "{} --placement local{}",
                candidate_regate_command(id),
                regate_reason_flag(needs_reason())
            )
        })
}

fn external_gate_proof_command(id: &str) -> String {
    format!(
        "{} --promotion @FILE{}",
        candidate_regate_command(id),
        regate_reason_flag(true)
    )
}

fn candidate_regate_command(id: &str) -> String {
    let id = homeboy_core::error::posix_quote_arg(id);
    format!("homeboy agent-task recover {id} --regate")
}

fn regate_reason_flag(required: bool) -> &'static str {
    if required {
        " --reason '<TEXT>'"
    } else {
        ""
    }
}

/// Operator inputs that feed [`CookRecoveryStep::Publish`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CookPublishRequest {
    /// Select publication even when no other publication inputs are supplied.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub publish: bool,
    /// Publish the agent's incomplete verdict unchanged and track remaining scope.
    pub partial: bool,
    /// Operator attestation that the incomplete acceptance has been verified.
    pub evidence: Option<String>,
    /// Explicitly defer moved-target verification to the pull request's checks.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub verify_ci: bool,
    /// Complete review form for a candidate whose provider outcome recorded
    /// none (or declared the task incomplete).
    pub review_form: Option<super::AgentTaskSuppliedReviewForm>,
    /// Explicit reviewer overrides applied to the hydrated dossier.
    pub review_overrides: Vec<crate::agent_task_review_dossier::AgentTaskReviewOverride>,
    /// Operator publication title (`recover --title`). It outranks every
    /// recorded title and must satisfy the component's title policy (#19749).
    pub title: Option<String>,
}

impl CookPublishRequest {
    pub fn is_empty(&self) -> bool {
        !self.publish
            && !self.partial
            && self.evidence.is_none()
            && !self.verify_ci
            && self.review_form.is_none()
            && self.review_overrides.is_empty()
            && self.title.is_none()
    }
}

/// Everything one `agent-task recover` invocation supplies beyond its ID.
#[derive(Debug, Clone, Default)]
pub struct CookRecoveryRequest {
    /// Report (and validate read-only) the step instead of performing it.
    pub preflight: bool,
    /// Re-verify the newest candidate-bearing attempt without provider work.
    pub regate: bool,
    /// Replacement commands or gate timeout for `regate`.
    pub regate_inputs: CookRegateInputs,
    /// Perform a step the previous recovery reported `blocked`, after the
    /// operator resolved its named blocker.
    pub unblock: bool,
    /// Explicit successor-attempt overrides.
    pub overrides: CookRecoveryOverrides,
    /// Correct the recipe gates before retrying a pre-provider failure.
    pub corrected_gates: Option<crate::agent_task_gate::VerifyGateOptions>,
    /// Publication inputs. A title alone is recorded for later publication
    /// when recovery must first continue an ungated candidate.
    pub publish: CookPublishRequest,
}

/// The handlers a recovery step performs. Implemented by the control plane
/// with the exact retry and reconcile handlers, so recovery has no
/// orchestration of its own. Regate and publication default to the service
/// handlers.
pub trait CookRecoveryPerformer {
    /// Admit slow step work (continuation, rearm, regate and explicit operator
    /// overrides) as a frozen daemon execution step through the durable
    /// execution outbox; the daemon's execution-step adapter performs it.
    /// Continuation, rearm and overrides have no in-process path: a performer
    /// that admits nothing (`None`) can only perform a regate in-process.
    fn admit_step(
        &self,
        _plan: &CookRecoveryReport,
        _overrides: &CookRecoveryOverrides,
    ) -> Result<Option<Value>> {
        Ok(None)
    }
    /// The provider executor that runs the review-only continuation for a
    /// gate-green candidate whose review is missing (#20482). A performer
    /// without one publishes without the continuation.
    fn review_executor(&self) -> Option<crate::agent_task_scheduler::SharedAgentTaskExecutor> {
        None
    }
    /// Validate continuation admission for `run_id` without dispatching a
    /// provider or mutating lifecycle state.
    fn preflight_continue_cook(&self, run_id: &str, rearm: bool) -> Result<(Value, i32)>;
    /// `retry <run_id> --run`.
    fn retry(&self, run_id: &str) -> Result<(Value, i32)>;
    /// `reconcile <run_id> --apply`.
    fn reconcile(&self, run_id: &str) -> Result<(Value, i32)>;
    /// Adopt the operator's committed candidate revision into the Cook for a
    /// [`CookRecoveryStep::Adopt`] step (#16181).
    fn adopt(&self, run_id: &str, candidate_ref: &str) -> Result<(Value, i32)>;
    /// Re-run the durable deterministic gates without a provider attempt,
    /// with the operator's replacement commands when `inputs` carries them,
    /// or record the operator's external candidate-bound proof. Every regate
    /// executes fresh gate jobs; it never replays a recorded gate receipt
    /// (#18315).
    fn regate(&self, run_id: &str, inputs: &CookRegateInputs) -> Result<(Value, i32)> {
        inputs.validate_placement()?;
        let persisted = super::cook_promotion::persisted_promotion_for_attempt(run_id)?;
        if persisted
            .as_ref()
            .is_some_and(|promotion| promotion.applied_with_passing_verdict())
        {
            validate_green_regate(run_id, inputs)?;
            let value = super::cook_promotion::reverify_cook_candidate(run_id, inputs)?;
            return Ok(publication_outcome(value));
        }
        if inputs.external_proof.is_none() {
            if let Some(promotion) = &persisted {
                validate_regate_timeout(run_id, promotion, inputs)?;
            }
        }
        let recipe = super::load_recipe_for_attempt(run_id, None)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "regate",
                "candidate has no recipe",
                Some(run_id.into()),
                None,
            )
        })?;
        let gates = inputs.recipe_gates(&recipe)?;
        // A stranded candidate has no promotion against which to bind an
        // authorized replacement proof. Establish it with the original policy.
        let stranded = if persisted.is_none() && inputs.external_proof.is_none() {
            let declared = CookRegateInputs {
                gates: None,
                ..inputs.clone()
            };
            Some(super::cook_promotion::regate_stranded_candidate(
                run_id,
                declared.recipe_gates(&recipe)?,
            )?)
        } else {
            None
        };
        if inputs.gates.is_some() {
            super::CookRecipeStore::from_current_data_root()?.amend_gate_policy(
                &recipe.cook_id,
                inputs,
                inputs
                    .interrupted_rerun_authorization
                    .as_deref()
                    .unwrap_or("recover --regate"),
            )?;
        }
        let report = match (stranded, &inputs.external_proof) {
            (_, Some(proof)) => super::cook_promotion::record_external_gate_proof(run_id, proof)?,
            (Some(promoted), None)
                if inputs.gates.is_none() || promoted.applied_with_passing_verdict() =>
            {
                promoted
            }
            _ => {
                // A failing or unavailable regate is persisted as the latest gate run
                // and returned here, so the report names the fresh gates (#18315).
                super::cook_promotion::regate_candidate_gates(
                    run_id,
                    gates,
                    (
                        if inputs.gates.is_some() {
                            super::ReplacementGateProofKind::Replaced
                        } else {
                            super::ReplacementGateProofKind::Declared
                        },
                        inputs.authorization(),
                    ),
                    inputs.interrupted_rerun_authorization.clone(),
                )?
            }
        };
        let mut value = serde_json::to_value(&report)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        if !report.finalization_eligible() {
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "failure".to_string(),
                    serde_json::json!({
                        "code": "agent_task.regate_gates_not_passing",
                        "message": format!(
                            "regate ran fresh gates on the candidate and they did not pass (status: {}); the new gate run is now the latest promotion",
                            serde_json::to_value(report.status)
                                .ok()
                                .and_then(|status| status.as_str().map(str::to_string))
                                .unwrap_or_default()
                        ),
                        // A regate that deferred or timed out again never judged the
                        // candidate; operator-supplied gates are its way forward (#19572).
                        "next_command": if let Some(timeout) = promotion_timeout(&report) {
                            timeout_recovery_command(run_id, &report, &timeout)
                        } else if report.status.gate_deferred() || report.deterministic_gates.iter().any(|gate| crate::agent_task_cook_loop::gate_environment_block(gate).is_some()) {
                            CookRegateHint::resolve(run_id).recovery_command(run_id)
                        } else {
                            format!("homeboy agent-task status {run_id}")
                        },
                    }),
                );
            }
            return Ok((value, 1));
        }
        // The agent declared the task incomplete: green gates cannot overrule
        // that verdict (#16051), so the verified candidate is handed to the
        // operator's review form instead of being published here.
        if let Ok(store) = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() {
            if let Some(reason) =
                super::cook_promotion::attempt_agent_incomplete_reason(&store, run_id)
            {
                if let Some(object) = value.as_object_mut() {
                    object.insert(
                        "handoff".to_string(),
                        serde_json::json!({
                            "reason": format!("The candidate passed its gates, but the agent's review form declares the task incomplete: {reason}"),
                            "next_command": incomplete_review_recovery_command(run_id),
                        }),
                    );
                }
                return Ok((value, 0));
            }
        }
        self.publish(run_id, &CookPublishRequest::default(), false)
    }
    /// Publish (or with `preflight`, validate publication of) the verified
    /// candidate of `run_id`.
    fn publish(
        &self,
        run_id: &str,
        request: &CookPublishRequest,
        preflight: bool,
    ) -> Result<(Value, i32)> {
        use super::cook_promotion::{
            partial_tracker_command, publish_cook_candidate, CookPublication, CookStores,
        };
        let value = publish_cook_candidate(
            run_id,
            CookPublication::Recovery {
                request,
                preflight,
                tracker: &mut partial_tracker_command,
            },
            &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
            CookStores {
                recipe: &super::CookRecipeStore::from_current_data_root()?,
                lifecycle: &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
            },
        )?;
        Ok(publication_outcome(value))
    }
}

fn publication_outcome(value: Value) -> (Value, i32) {
    let success = value
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| {
            matches!(
                status,
                "review_ready" | "draft_published" | "succeeded_partial" | "validated"
            )
        });
    let mut value = value;
    crate::agent_task_finalization::render_finalization_report(&mut value);
    (value, i32::from(!success))
}

fn validate_green_regate(run_id: &str, inputs: &CookRegateInputs) -> Result<()> {
    if inputs.gates.is_some() || inputs.external_proof.is_some() {
        return Err(regate_refusal(
            run_id,
            "the candidate already passed its original gates; target re-verification uses the recorded commands".into(),
            format!("homeboy agent-task recover {} --regate", homeboy_core::error::posix_quote_arg(run_id)),
        ));
    }
    Ok(())
}

/// Refuse before admission (and recheck on the daemon before execution): a
/// replay of the recipe can have a lower budget than the last actual run.
fn validate_regate_timeout(
    run_id: &str,
    promotion: &crate::agent_task_promotion::AgentTaskPromotionReport,
    inputs: &CookRegateInputs,
) -> Result<()> {
    let Some(timeout) = promotion_timeout(promotion) else {
        return Ok(());
    };
    if inputs
        .gate_timeout_seconds
        .is_some_and(|seconds| seconds.max(1) > timeout.limit_seconds)
        && (inputs.gates.is_some() || !timed_out_test_plan(promotion))
    {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        "gate-timeout-seconds",
        format!(
            "Recovery would repeat a timed-out gate without a higher limit. {}",
            timeout.diagnosis()
        ),
        Some(run_id.to_string()),
        Some(vec![timeout_recovery_command(run_id, promotion, &timeout)]),
    ))
}

pub(super) fn promotion_timeout(
    promotion: &crate::agent_task_promotion::AgentTaskPromotionReport,
) -> Option<crate::agent_task_gate::GateTimeoutEvidence> {
    promotion
        .finalization_blocking_gates()
        .filter_map(crate::agent_task_gate::AgentTaskGateReport::timeout_evidence)
        .max_by_key(|timeout| timeout.limit_seconds)
}

impl CookRegateHint {
    /// When the gates timed out, recovery refuses to repeat them without a
    /// larger limit, so the command names one.
    pub(super) fn timed_out_command(
        &self,
        step: &CookRecoveryStep,
        record: &agent_task_lifecycle::AgentTaskRunRecord,
        id: &str,
    ) -> Option<String> {
        if *step != CookRecoveryStep::Regate {
            return None;
        }
        let promotion =
            super::cook_promotion::persisted_promotion_from_record(&record.run_id, record)
                .ok()??;
        let timeout = promotion_timeout(&promotion)?;
        Some(render_timeout_recovery_command(
            self.actions(id),
            &promotion,
            &timeout,
        ))
    }
}

fn timed_out_test_plan(promotion: &crate::agent_task_promotion::AgentTaskPromotionReport) -> bool {
    promotion.finalization_blocking_gates().any(|gate| {
        gate.termination == crate::agent_task_gate::AgentTaskGateTermination::TimedOut
            && matches!(
                gate.invocation(),
                Ok(crate::agent_task_gate::AgentTaskGateInvocation::DeclaredTest { .. })
            )
    })
}

pub(super) fn timeout_recovery_command(
    id: &str,
    promotion: &crate::agent_task_promotion::AgentTaskPromotionReport,
    timeout: &crate::agent_task_gate::GateTimeoutEvidence,
) -> String {
    render_timeout_recovery_command(
        CookRecoveryStep::candidate_regate_actions(id),
        promotion,
        timeout,
    )
}

fn render_timeout_recovery_command(
    (regate, external): (Option<String>, String),
    promotion: &crate::agent_task_promotion::AgentTaskPromotionReport,
    timeout: &crate::agent_task_gate::GateTimeoutEvidence,
) -> String {
    regate.map_or(external, |regate| {
        let replacement = if timed_out_test_plan(promotion) {
            " --verify '<COMMAND>'"
        } else {
            ""
        };
        format!(
            "{regate}{replacement} --gate-timeout-seconds {}",
            timeout.suggested_seconds
        )
    })
}

/// `agent-task recover` output.
#[derive(Debug, Clone, Serialize)]
pub struct CookRecoveryReport {
    pub schema: &'static str,
    pub cook_id: String,
    pub run_id: String,
    pub status: String,
    pub step: CookRecoveryStep,
    pub preflight: bool,
    /// Explicit operator overrides this recovery applied instead of the step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overrides: Option<CookRecoveryOverrides>,
    /// Operator replacements a regate step executes with (#17802).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regate: Option<CookRegateInputs>,
    /// Where a regate step's gates execute: the operator's `--placement`, or
    /// the recorded gate placement (#19701).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_placement: Option<homeboy_control_plane_contract::ControlPlaneGatePlacement>,
    /// Generated component gates in the effective replacement policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_gate_summary: Option<String>,
    /// Continuation admission `--preflight` validated for a continuation step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission: Option<Value>,
    pub result: Option<Value>,
    /// The declared cause of a refused recovery step or a state admitting none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Value>,
}

/// Exit code for a report whose step is [`CookRecoveryStep::None`], declaring
/// the step's reason as the failure cause when the exit is nonzero.
fn finish_without_step(mut report: CookRecoveryReport) -> (CookRecoveryReport, i32) {
    if let CookRecoveryStep::Blocked {
        repeated,
        blocker,
        attempts,
        next_command,
    } = &report.step
    {
        if !attempts.is_empty() {
            let operator_action = format!(
                "fix the blocker (or the gate that reports it), then run `homeboy agent-task recover {cook} --replace --reason '<TEXT>'`; re-gate with corrected gates via `homeboy agent-task recover {cook} --regate --verify '<COMMAND>'`; or cancel the Cook with `homeboy agent-task cancel {cook}`",
                cook = report.cook_id,
            );
            report.failure = Some(serde_json::json!({
                "code": RECOVERY_NO_PROGRESS_CODE,
                "message": format!(
                    "recovery made no progress: `{repeated}` from attempt(s) {attempts} reproduced the identical deterministic blocker on the identical candidate: {blocker}. Recovering again would repeat it; {operator_action}.",
                    attempts = attempts.join(", "),
                    blocker = blocker.trim_end_matches('.'),
                ),
                "details": {
                    "status": report.status,
                    "run_id": report.run_id,
                    "repeated_step": repeated,
                    "blocker": blocker,
                    "attempts": attempts,
                    "operator_action": operator_action,
                },
            }));
            return (report, 1);
        }
        if let Some(next_command) = next_command {
            // The repeat would make no progress either; name the command
            // that changes the Cook's input instead of `recover` (#20316).
            report.failure = Some(serde_json::json!({
                "code": CONTINUE_NO_PROGRESS_CODE,
                "message": blocker,
                "next_command": next_command,
                "details": {
                    "status": report.status,
                    "run_id": report.run_id,
                    "repeated_step": repeated,
                },
            }));
            return (report, 1);
        }
        report.failure = Some(serde_json::json!({
            "code": "agent_task.recover_blocked",
            "message": format!(
                "`recover` already performed `{repeated}` from this exact durable state and environment and it made no progress: {blocker}. Resolve that blocker, then run `homeboy agent-task recover {run} --replace --reason '<TEXT>'`, or supply explicit recovery inputs. Upgrading the controller or refreshing or reconnecting a runner retries it without `--replace`.",
                blocker = blocker.trim_end_matches('.'),
                run = report.cook_id,
            ),
            "details": {
                "status": report.status,
                "run_id": report.run_id,
                "repeated_step": repeated,
                "blocker": blocker,
            },
        }));
        return (report, 1);
    }
    if let CookRecoveryStep::NotRecoverable {
        reason,
        operator_step,
    } = &report.step
    {
        report.failure = Some(serde_json::json!({
            "code": "agent_task.recover_not_recoverable",
            "message": reason,
            "next_command": operator_step,
            "details": {
                "status": report.status,
                "run_id": report.run_id,
            },
        }));
        return (report, 1);
    }
    if matches!(report.step, CookRecoveryStep::RepairGateEnvironment { .. }) {
        let hint = CookRegateHint::resolve(&report.cook_id);
        let action = report
            .step
            .render_next_action("homeboy", &report.cook_id, Some(&hint));
        report.failure = Some(serde_json::json!({
            "code": "agent_task.regate_environment_repair_required",
            "message": format!("{}\nAfter repair: {}", action.label, action.command),
        }));
        return (report, 1);
    }
    if let CookRecoveryStep::DependencyHydrationFailed {
        reason,
        reproduce,
        rerun,
    } = &report.step
    {
        report.failure = Some(serde_json::json!({
            "code": "agent_task.recover_no_step",
            "message": reason,
            "next_command": reproduce.as_ref().unwrap_or(rerun),
            "details": {
                "status": report.status,
                "run_id": report.run_id,
                "reproduce": reproduce,
                "rerun": rerun,
            },
        }));
        return (report, 1);
    }
    let exit_code = i32::from(
        !CookStatus::from_status(&report.status).is_some_and(|status| status.is_success_exit()),
    );
    if let CookRecoveryStep::FeedbackHandoff { command } = &report.step {
        report.failure = Some(serde_json::json!({
            "code": "cook_feedback.attempt_budget_exhausted",
            "message": format!("The Cook has used its attempt budget. Apply the pending feedback with a new Cook: `{command}`. If the candidate already satisfies a finding, retire it with `homeboy agent-task cook-feedback {} --resolve <feedback-id> --candidate <sha>`, then recover again.", homeboy_core::error::posix_quote_arg(&report.cook_id)),
            "next_command": command,
        }));
        return (report, 1);
    }
    if exit_code != 0 {
        if let CookRecoveryStep::None { reason } = &report.step {
            report.failure = Some(serde_json::json!({
                "code": "agent_task.recover_no_step",
                "message": reason,
                "details": {
                    "status": report.status,
                    "run_id": report.run_id,
                },
            }));
        }
    }
    (report, exit_code)
}

/// Failure code for a nonzero `recover` exit whose handler declared no cause.
pub const RECOVER_UNDECLARED_FAILURE_CODE: &str = "agent_task.recover_refused";

/// Enforce the `recover` output contract (#18845): a nonzero exit always
/// carries a structured `failure` that names the run state, why recovery was
/// refused, and the next command. A cause a handler already declared is kept;
/// only missing fields are filled in. A zero exit is returned unchanged.
pub fn ensure_recover_failure_contract(mut report: Value, exit_code: i32, id: &str) -> Value {
    if exit_code == 0 {
        return report;
    }
    if !report.is_object() {
        report = serde_json::json!({ "result": report });
    }
    let run_id = report["run_id"]
        .as_str()
        .filter(|run_id| !run_id.trim().is_empty())
        .unwrap_or(id)
        .to_string();
    if report["run_id"]
        .as_str()
        .is_none_or(|run_id| run_id.trim().is_empty())
    {
        report["run_id"] = Value::String(run_id.clone());
    }
    let run_state = report["status"]
        .as_str()
        .filter(|status| !status.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            agent_task_lifecycle::exact_record(&run_id)
                .ok()
                .map(|record| {
                    agent_task_lifecycle::CookRunState::of(&record)
                        .status
                        .to_string()
                })
        })
        .unwrap_or_else(|| "unknown".to_string());
    if report["status"]
        .as_str()
        .is_none_or(|status| status.trim().is_empty())
    {
        report["status"] = Value::String(run_state.clone());
    }
    let step_reason = report
        .pointer("/step/reason")
        .or_else(|| report.pointer("/step/blocker"))
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
        .map(str::to_string);
    if !report["failure"].is_object() {
        report["failure"] = serde_json::json!({});
    }
    let failure = &mut report["failure"];
    if failure["code"]
        .as_str()
        .is_none_or(|code| code.trim().is_empty())
    {
        failure["code"] = Value::String(RECOVER_UNDECLARED_FAILURE_CODE.to_string());
    }
    if failure["message"]
        .as_str()
        .is_none_or(|message| message.trim().is_empty())
    {
        failure["message"] = Value::String(step_reason.unwrap_or_else(|| {
            format!(
                "`recover` refused Cook run `{run_id}` in state `{run_state}` without performing a step."
            )
        }));
    }
    if failure["run_state"].as_str().is_none() {
        failure["run_state"] = Value::String(run_state);
    }
    if failure["run_id"].as_str().is_none() {
        failure["run_id"] = Value::String(run_id.clone());
    }
    if failure["next_command"]
        .as_str()
        .is_none_or(|command| command.trim().is_empty())
    {
        let declared = failure
            .pointer("/details/next_steps/0")
            .or_else(|| failure.pointer("/details/next_command"))
            .and_then(Value::as_str)
            .filter(|command| !command.trim().is_empty())
            .map(str::to_string);
        failure["next_command"] = Value::String(declared.unwrap_or_else(|| {
            format!(
                "homeboy agent-task diagnose {}",
                homeboy_core::error::posix_quote_arg(&run_id)
            )
        }));
    }
    report
}

/// Status of a Cook attempt whose recipe is durable but whose lifecycle record
/// was never written; the same name `agent-task status` reports.
const RECIPE_ONLY_STATUS: &str = "recipe_only_recovery_required";

/// Whether `recover <id>` resumes `id` as a plain durable run instead of
/// planning a Cook step: a lifecycle record exists and nothing ties it to a
/// Cook (no recipe, no owning attempt recipe, no terminal unmaterialized Cook
/// admission, no delegated Cook plan). An unknown ID stays on the Cook path so
/// the planner reports it.
pub fn recovers_as_run(id: &str) -> Result<bool> {
    if super::recipe_exists(id)? || super::load_recipe_for_attempt(id, None)?.is_some() {
        return Ok(false);
    }
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let Ok(record) = store.read_record(id) else {
        return Ok(false);
    };
    if owning_cook_mission(&record)?.is_some() {
        return Ok(false);
    }
    let terminal_admission = record.state().is_terminal()
        && agent_task_lifecycle::is_unmaterialized_cook_admission(&record);
    Ok(!terminal_admission
        && !capacity_stopped_cook(&record)
        && cook_recovery_delegation(id).is_none())
}

/// The ID `recover <id>` plans from. A Cook attempt its recipe does not
/// declare (a relaunched attempt whose owner died before it was recorded)
/// recovers through its owning mission, the same as `recover <cook-id>`;
/// every other ID is its own target (#20081).
pub fn resolve_recovery_target(id: &str) -> Result<String> {
    if super::recipe_exists(id)? || super::load_recipe_for_attempt(id, None)?.is_some() {
        return Ok(id.to_string());
    }
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let Ok(record) = store.read_record(id) else {
        return Ok(id.to_string());
    };
    Ok(owning_cook_mission(&record)?.unwrap_or_else(|| id.to_string()))
}

/// The durable Cook mission `record` was minted for, when its recipe exists.
fn owning_cook_mission(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<Option<String>> {
    let Some(cook_id) = record.cook_id().filter(|cook_id| *cook_id != record.run_id) else {
        return Ok(None);
    };
    Ok(super::recipe_exists(cook_id)?.then(|| cook_id.to_string()))
}

pub fn plan_cook_recovery(id: &str) -> Result<CookRecoveryPlan> {
    plan_cook_recovery_with_probe_policy(id, true, &[])
}

/// Plan diagnosis from recorded evidence without inspecting live worktrees or capacity.
///
/// `read` holds the lifecycle records the caller already read (a projection
/// passes the record it is projecting); the plan reads each other record it
/// needs at most once (#20473).
pub fn plan_cook_recovery_recorded(
    id: &str,
    read: &[&agent_task_lifecycle::AgentTaskRunRecord],
) -> Result<CookRecoveryPlan> {
    plan_cook_recovery_with_probe_policy(id, false, read)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Recovery plans this thread has built, so tests can bound a read path.
    static RECOVERY_PLANS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Cook recovery plans this thread has built through any planner entry point.
#[cfg(any(test, feature = "test-support"))]
pub fn recovery_plans_built_for_test() -> usize {
    RECOVERY_PLANS_BUILT.with(std::cell::Cell::get)
}

fn plan_cook_recovery_with_probe_policy(
    id: &str,
    live_probes: bool,
    read: &[&agent_task_lifecycle::AgentTaskRunRecord],
) -> Result<CookRecoveryPlan> {
    #[cfg(any(test, feature = "test-support"))]
    RECOVERY_PLANS_BUILT.with(|built| built.set(built.get() + 1));
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    // The subject's record is read once here and handed to every step of the
    // plan that asks about it (#20473).
    let subject = super::cook_recipe::read_once(&store, read, id);
    if let Some(record) = subject.as_ref() {
        if agent_task_lifecycle::cook_cancellation_fence(&store, record).is_some()
            && !preserved_fenced_candidate(record)
        {
            return Ok(fenced_cook_recovery_plan(
                record.cook_id().unwrap_or(id),
                record.run_id.clone(),
            ));
        }
        if let Some(plan) = unmaterialized_cook_recovery_plan(record) {
            return Ok(plan);
        }
        if capacity_stopped_cook(record)
            && !super::recipe_exists(id)?
            && super::cook_recipe::CookRecipeStore::for_lifecycle_store(&store)
                .load_recipe_for_attempt(id, Some(record))?
                .is_none()
        {
            return Ok(CookRecoveryPlan {
                cook_id: record.cook_id().unwrap_or(id).to_string(),
                run_id: record.run_id.clone(),
                status: "pre_execution_failure".into(),
                regate_hint: CookRegateHint::default(),
                step: CookRecoveryStep::none(
                    "Lab runner capacity stopped this Cook before provider dispatch. Its durable Cook recipe is missing, so recovery cannot re-admit it; rerun the original Cook command.",
                ),
            });
        }
    }
    if let Ok(index) = store.read_cook_index(id) {
        if index.cancellation_fence.is_some()
            && !store
                .read_record(&index.latest_run_id)
                .is_ok_and(|record| preserved_fenced_candidate(&record))
        {
            return Ok(fenced_cook_recovery_plan(id, index.latest_run_id));
        }
    }
    let mut read = read.to_vec();
    read.extend(subject.as_ref());
    plan_cook_recovery_for_cook(&store, id, &read, live_probes)
}

fn capacity_stopped_cook(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    record.state() == homeboy_lifecycle_contract::RunExecutionState::Failed
        && record.cook_id().is_some()
        && homeboy_core::admission_verdict::AdmissionVerdict::for_refusal(
            record.runner_phase().failure_code().unwrap_or_default(),
            &record.runner_phase().failure()["details"],
        )
        .is_wait()
}

/// A fenced mission still reaches a candidate it already produced: the
/// fenced run state's own `Recover` verdict decides.
fn preserved_fenced_candidate(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    agent_task_lifecycle::CookRunState::of(record)
        .with_cook_index_fence(true)
        .allows(homeboy_control_plane_contract::ControlPlaneAction::Recover)
}

fn fenced_cook_recovery_plan(cook_id: &str, run_id: String) -> CookRecoveryPlan {
    CookRecoveryPlan {
        cook_id: cook_id.to_string(),
        run_id,
        status: "cancelled".into(),
        regate_hint: CookRegateHint::default(),
        step: CookRecoveryStep::none(
            "The Cook mission was cancelled; it admits no new attempt and holds no recoverable candidate.",
        ),
    }
}

/// A Cook that failed before materializing (its admission failed) has no
/// durable recipe and no execution owner. With recorded admission inputs its
/// step relaunches it from them; once relaunched, the plan describes that
/// relaunch, so replaying `recover` converges on it. Without inputs there is
/// no step, only the guidance to re-run the original `cook` command.
fn unmaterialized_cook_recovery_plan(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<CookRecoveryPlan> {
    if record.state() != homeboy_lifecycle_contract::RunExecutionState::Failed
        || !agent_task_lifecycle::is_unmaterialized_cook_admission(record)
        || super::load_recipe(&record.run_id).is_ok()
    {
        return None;
    }
    // Relaunching replays the same admission inputs, so an input error would
    // fail the relaunch the same way (#20075).
    if let Some(error) = super::cook_input_error::recorded_cook_input_error(record) {
        return Some(CookRecoveryPlan {
            cook_id: record.run_id.clone(),
            run_id: record.run_id.clone(),
            status: agent_task_lifecycle::CookRunState::of(record)
                .status
                .to_string(),
            step: CookRecoveryStep::not_recoverable(&error),
            regate_hint: CookRegateHint::default(),
        });
    }
    if agent_task_lifecycle::unmaterialized_cook_admission_inputs(record).is_none() {
        return Some(CookRecoveryPlan {
            cook_id: record.run_id.clone(),
            run_id: record.run_id.clone(),
            status: agent_task_lifecycle::CookRunState::of(record)
                .status
                .to_string(),
            step: CookRecoveryStep::none(
                agent_task_lifecycle::unmaterialized_cook_relaunch_guidance(record),
            ),
            regate_hint: CookRegateHint::default(),
        });
    }
    let relaunch = record
        .controller_record()
        .recovered_by
        .as_ref()
        .and_then(|relaunch| agent_task_lifecycle::exact_record(&relaunch.run_id).ok());
    let (run_id, status) = relaunch.map_or_else(
        || {
            (
                record.run_id.clone(),
                agent_task_lifecycle::CookRunState::of(record)
                    .status
                    .to_string(),
            )
        },
        |relaunch| {
            (
                relaunch.run_id.clone(),
                agent_task_lifecycle::CookRunState::of(&relaunch)
                    .status
                    .to_string(),
            )
        },
    );
    Some(CookRecoveryPlan {
        cook_id: record.run_id.clone(),
        run_id,
        status,
        step: CookRecoveryStep::Relaunch,
        regate_hint: CookRegateHint::default(),
    })
}

/// Perform a [`CookRecoveryStep::Relaunch`] for the unmaterialized source Cook.
fn relaunch_unmaterialized_cook(source_id: &str) -> Result<(Value, i32)> {
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let (relaunch, replayed) =
        agent_task_lifecycle::relaunch_unmaterialized_cook_in_store(&store, source_id)?;
    let blocker = if replayed {
        None
    } else {
        super::ensure_scheduling_daemon()
    };
    let mut value = serde_json::json!({
        "schema": "homeboy/agent-task-cook-relaunch/v1",
        "run_id": relaunch.run_id,
        "cook_id": relaunch.run_id,
        "status": agent_task_lifecycle::CookRunState::of(&relaunch).status,
        "recovered_from": source_id,
        "replayed": replayed,
        "status_command": format!("homeboy agent-task status {} --watch", relaunch.run_id),
    });
    if let Some(blocker) = blocker {
        value["blocker"] = blocker;
    }
    Ok((value, 0))
}

/// Plan recovery of the Cook `id` names. `read` holds the lifecycle records
/// already read for this plan.
fn plan_cook_recovery_for_cook(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    id: &str,
    read: &[&agent_task_lifecycle::AgentTaskRunRecord],
    live_probes: bool,
) -> Result<CookRecoveryPlan> {
    let recipe_store = super::cook_recipe::CookRecipeStore::for_lifecycle_store(store);
    let key = resolve_cook_key(id, read)?;
    let key_record = read.iter().copied().find(|record| record.run_id == key);
    let recipe = recipe_store.load_recipe(&key).or_else(|cook_error| {
        recipe_store
            .load_recipe_for_attempt(&key, key_record)?
            .ok_or(cook_error)
    })?;
    let super::cook_recipe::CookContinuationSubject { run_id, record } =
        super::cook_recipe::resolve_cook_continuation_in_store(&recipe_store, store, &key, read)?;
    let record = match record {
        Some(record) => record,
        None => {
            if !agent_task_lifecycle::run_record_exists_readonly(&run_id)? {
                // The immutable recipe is durable but its lifecycle record is
                // absent: continuing the exact attempt materializes it before
                // provider work, which is what `agent-task status` names for
                // this state.
                return Ok(CookRecoveryPlan {
                    cook_id: recipe.cook_id,
                    run_id,
                    status: RECIPE_ONLY_STATUS.to_string(),
                    regate_hint: CookRegateHint::default(),
                    step: CookRecoveryStep::Continue { rearm: false },
                });
            }
            agent_task_lifecycle::exact_record(&run_id)?
        }
    };
    // The Cook itself is the subject, and none of its attempts, only when it
    // was cancelled before its attempt was recorded.
    if run_id == recipe.cook_id
        && !recipe
            .attempts
            .iter()
            .any(|attempt| attempt.run_id == run_id)
    {
        return Ok(fenced_cook_recovery_plan(&recipe.cook_id, run_id));
    }
    let status = agent_task_lifecycle::CookRunState::of(&record)
        .status
        .to_string();
    if super::cook_feedback_work::target_repair_queued(store, &record)? {
        return Ok(CookRecoveryPlan {
            cook_id: recipe.cook_id,
            run_id,
            status: homeboy_core::cook_status::CookStatus::InFlight.to_string(),
            step: CookRecoveryStep::none("Target repair is queued; watch the Cook for progress."),
            regate_hint: CookRegateHint::default(),
        });
    }
    let pending_feedback = crate::agent_task_feedback::has_pending(store, &recipe.cook_id);
    let publication = published_pull_request(&record);
    let recipe_plan = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .map(|attempt| &attempt.plan);
    if let Err(error) = agent_task_lifecycle::reject_retired_attempt_evidence(
        store,
        Some(&record),
        recipe_plan,
        &run_id,
    ) {
        let step = retired_attempt_step(store, &recipe.cook_id, &record, pending_feedback, error);
        return Ok(CookRecoveryPlan {
            cook_id: recipe.cook_id,
            run_id,
            status,
            step,
            regate_hint: CookRegateHint::default(),
        });
    }
    let regate_hint = CookRegateHint::from_evidence(Some(&recipe), Some(&record));
    let step = if publication.is_some() && pending_feedback {
        let admission = published_feedback_decision(store, &recipe, live_probes).and_then(|_| {
            if live_probes {
                super::retry_admission(&run_id)
            } else {
                super::execution::retry_admission_for_projection(store, &run_id).map(|_| ())
            }
        });
        match admission {
            Ok(()) => CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            },
            Err(error) if is_review_rework_budget_spent(&error) => {
                feedback_budget_handoff(store, &recipe)
                    .map(|command| CookRecoveryStep::FeedbackHandoff { command })
                    .unwrap_or_else(|| CookRecoveryStep::none(error.message))
            }
            Err(error) => refused_recovery_step(error, live_probes)?,
        }
    } else if let Some(owner) = cook_recovery_owner(&record, true) {
        owner.step(&run_id, &recipe.cook_id)
    } else if super::cook_recipe::abandoned_cook_continuation(&record) {
        CookRecoveryStep::Continue { rearm: false }
    } else {
        super::cook_promotion::cook_failure_context_from_recipe(
            &recipe,
            store,
            Some(&run_id),
            &status,
            live_probes,
            Some(&record),
            Some(&regate_hint),
        )
        .and_then(|context| context.recovery_step)
        .unwrap_or_else(|| {
            CookRecoveryStep::none("The Cook recipe or its recovery context could not be read.")
        })
    };
    let step = match step {
        CookRecoveryStep::None { reason }
            if homeboy_core::admission_verdict::AdmissionVerdict::for_refusal(
                record.runner_phase().failure_code().unwrap_or_default(),
                &record.runner_phase().failure()["details"],
            )
            .is_wait() =>
        {
            CookRecoveryStep::none(format!(
                "Lab runner capacity stopped this Cook before provider dispatch. {reason}"
            ))
        }
        step => step,
    };
    // A failed review-rework successor retries inside the same rework budget
    // and against the same open PR as the feedback that started it.
    let step = if pending_feedback
        && publication.is_none()
        && step
            == (CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            }) {
        match published_feedback_decision(store, &recipe, live_probes) {
            Ok(_) => step,
            Err(error) => refused_recovery_step(error, live_probes)?,
        }
    } else if live_probes && !pending_feedback && matches!(step, CookRecoveryStep::Retry { .. }) {
        if let Some((pr, publication)) = latest_published_attempt(store, &recipe)? {
            let workspace = super::cook_published_workspace::PublishedWorkspace {
                recipe: &recipe,
                pr: &pr,
                publication: &publication,
            };
            let latest = recipe
                .attempts
                .last()
                .expect("validated recipe has an attempt");
            match workspace.check(&latest.plan, true) {
                Ok(()) => step,
                Err(error) => refused_recovery_step(error, live_probes)?,
            }
        } else {
            step
        }
    } else {
        step
    };
    Ok(CookRecoveryPlan {
        cook_id: recipe.cook_id,
        run_id,
        status,
        step,
        regate_hint,
    })
}

/// The step for an attempt whose retired workspace evidence no current step may
/// interpret. Its finished candidate is an immutable commit, so adoption gates
/// and publishes that commit against a base it resolves itself.
fn retired_attempt_step(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    pending_feedback: bool,
    refusal: Error,
) -> CookRecoveryStep {
    if super::cook_recipe::CookRecipeStore::for_lifecycle_store(store)
        .foreign_cook_driver(cook_id)
        .is_ok_and(|driver| driver.is_some())
    {
        return CookRecoveryStep::none(live_driver_reason(&record.run_id));
    }
    if !pending_feedback {
        // Retired evidence cannot be continued, so a stalled continuation is
        // not taken over here and does not hide the publication or gate.
        if let Some(owner) = cook_recovery_owner(record, false) {
            return owner.step(&record.run_id, cook_id);
        }
        if agent_task_lifecycle::CookRunState::of(record)
            .status
            .cook_status()
            .as_ref()
            .is_some_and(status_is_settled)
        {
            return CookRecoveryStep::none("The Cook's candidate is already delivered or settled.");
        }
        if let Some(candidate) =
            agent_task_lifecycle::finished_attempt_candidate(store, &record.run_id)
        {
            return block_repeated_step(
                CookRecoveryStep::Adopt {
                    candidate_ref: candidate.candidate_sha,
                },
                matching_no_progress(store, cook_id, Some(record)).as_ref(),
            );
        }
    }
    CookRecoveryStep::NotRecoverable {
        reason: refusal.message,
        operator_step:
            "Preserve the existing checkout and start a fresh Cook with the current binary.".into(),
    }
}

fn refused_recovery_step(error: Error, live_probes: bool) -> Result<CookRecoveryStep> {
    if error.details["failure"].as_str() == Some(super::cook_published_workspace::BLOCKER) {
        Ok(CookRecoveryStep::none(error.message))
    } else if let Some(input) =
        super::cook_input_error::classify(error.code.as_str(), &error.details)
    {
        Ok(CookRecoveryStep::not_recoverable(&input))
    } else if live_probes {
        Err(error)
    } else {
        Ok(CookRecoveryStep::none(error.message))
    }
}

fn live_driver_reason(run_id: &str) -> String {
    format!(
        "A live Cook driver is running this Cook; watch it with `homeboy agent-task status {run_id} --watch` instead."
    )
}

/// Who already owns an attempt that recovery would otherwise act on.
enum CookRecoveryOwner<'a> {
    /// A terminal continuation: its live claim, and its stall once its owner
    /// stopped making progress and may be taken over.
    Continuation {
        work: Option<&'a agent_task_lifecycle::CookContinuationWork>,
        stall: Option<agent_task_lifecycle::CookContinuationStall>,
    },
    /// The pull request that delivered the Cook.
    Publication(String),
    /// A gate verifying the candidate.
    Gate(agent_task_lifecycle::LiveGateOwner),
}

/// The one owner of `record`, first match winning: continuation, publication,
/// gate. With `takes_over_stall` false a stalled continuation owns nothing.
fn cook_recovery_owner(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    takes_over_stall: bool,
) -> Option<CookRecoveryOwner<'_>> {
    let work = super::live_cook_continuation(record);
    let stall = agent_task_lifecycle::cook_continuation_stall(record);
    let continues = match stall {
        Some(_) => takes_over_stall,
        None => work.is_some(),
    };
    if continues {
        return Some(CookRecoveryOwner::Continuation { work, stall });
    }
    published_pull_request(record)
        .map(CookRecoveryOwner::Publication)
        .or_else(|| agent_task_lifecycle::live_gate_owner(record).map(CookRecoveryOwner::Gate))
}

impl CookRecoveryOwner<'_> {
    /// Take over a stalled continuation; every other owner is left alone.
    fn step(&self, run_id: &str, cook_id: &str) -> CookRecoveryStep {
        CookRecoveryStep::none(match self {
            Self::Continuation { stall: Some(_), .. } => {
                return CookRecoveryStep::Continue { rearm: false }
            }
            Self::Continuation { .. } => {
                let id = homeboy_core::error::posix_quote_arg(run_id);
                format!(
                    "The current attempt has a live terminal continuation. Watch with `homeboy agent-task status {id} --watch` or stop it with `homeboy agent-task recover {id} --cancel-step`."
                )
            }
            // A recorded publication is the Cook's delivery: re-running gates
            // or continuing would only redo delivered work.
            Self::Publication(pr) => {
                format!("The Cook is published as {pr}; review it there.")
            }
            // Nothing is recoverable until the gate reaches a verdict or its
            // owner stops (#19108).
            Self::Gate(gate) => format!(
                "gating: {}; watch it with `homeboy agent-task status {} --watch` instead of recovering",
                gate.describe(),
                homeboy_core::error::posix_quote_arg(cook_id)
            ),
        })
    }
}

/// `recover --regate` never starts a second gate run on top of a live one.
fn refuse_regate_over_live_gate(run_id: &str, cook_id: &str) -> Result<()> {
    let Ok(record) = agent_task_lifecycle::exact_record(run_id) else {
        return Ok(());
    };
    let Some(gate) = agent_task_lifecycle::live_gate_owner(&record) else {
        return Ok(());
    };
    let watch = format!(
        "homeboy agent-task status {} --watch",
        homeboy_core::error::posix_quote_arg(cook_id)
    );
    // A gate still queued on the Lab started nothing: the operator may move
    // it instead of waiting (#20563).
    let replace = agent_task_lifecycle::queued_lab_gate(&record).and_then(|queued| {
        explicit_local_regate_action(cook_id, || {
            super::cook_promotion::replacement_gate_rerun_needs_reason(&record)
        })
        .map(|command| (queued, command))
    });
    let message = match &replace {
        Some((queued, command)) => format!(
            "the candidate's gate on attempt `{run_id}` is queued on the Lab (job `{}` waiting for {}); a regate would start a second gate run. Move the queued gate with `{command}`, or watch it with `{watch}`",
            queued.runner_job_id, queued.waiting_for
        ),
        None => format!(
            "the candidate's gates are still running on attempt `{run_id}` ({}); a regate would start a second gate run. Watch it with `{watch}` instead",
            gate.describe()
        ),
    };
    let mut error = Error::validation_invalid_argument(
        "regate",
        message,
        Some(run_id.to_string()),
        replace.as_ref().map(|(_, command)| vec![command.clone()]),
    );
    error.details["next_command"] = Value::String(watch.clone());
    error.details["live_gate"] = serde_json::json!({
        "run_id": run_id,
        "owner": gate,
        "status_command": watch,
    });
    Err(error)
}

fn regate_refusal(id: &str, reason: String, next: String) -> Error {
    let mut error = Error::invalid_argument_for("regate", format!("{reason} Next: `{next}`."), id);
    error.details["next_command"] = Value::String(next);
    error
}

fn fenced_regate_refusal(id: &str, cook_id: &str, fence: &Value) -> Error {
    let actor = fence["actor"].as_str().unwrap_or("controller");
    let when = fence["cancelled_at"].as_str().unwrap_or("unknown time");
    let reason = fence["reason"].as_str().unwrap_or("no reason recorded");
    let cook = homeboy_core::error::posix_quote_arg(cook_id);
    regate_refusal(
        id,
        format!("Cook `{cook_id}` is fenced by a cancellation from `{actor}` at {when} ({reason}). Inspect its status for any preserved candidates."),
        format!("homeboy agent-task status {cook} --full"),
    )
}

fn attempt_regate_refusal(
    id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    state: &agent_task_lifecycle::CookRunState,
    fence: Option<&Value>,
    cook_id: &str,
) -> Error {
    if let Some(fence) = fence {
        return fenced_regate_refusal(id, cook_id, fence);
    }
    let run_id = &record.run_id;
    let phase = state.phase.as_str();
    let run = homeboy_core::error::posix_quote_arg(run_id);
    let owner = super::live_cook_continuation(record)
        .and_then(|owner| owner.owner_pid())
        .or_else(|| record.owner_pid().filter(|_| state.live_owner))
        .or_else(|| record.current_execution_step_process().map(|step| step.pid))
        .map(|pid| format!("owner pid {pid}"))
        .or_else(|| {
            record
                .runner_id()
                .map(|runner| format!("runner `{runner}`"))
        })
        .unwrap_or_else(|| "no owner recorded".to_string());
    regate_refusal(
        id,
        format!("Cook attempt `{run_id}` is in flight (phase `{phase}`, {owner})."),
        format!("homeboy agent-task status {run} --watch"),
    )
}

fn reconcile_regate_refusal(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    id: &str,
    run_id: &str,
) -> Error {
    let run = homeboy_core::error::posix_quote_arg(run_id);
    let next = format!("homeboy agent-task reconcile {run} --apply");
    if let Some(claim) = store
        .operation_claim(run_id, &format!("promote:{run_id}"))
        .ok()
        .flatten()
        .filter(|claim| claim.is_held())
    {
        let owner = claim.lease_owner.as_deref().unwrap_or("unknown");
        let deadline = claim.lease_deadline.as_deref().unwrap_or("unknown");
        return regate_refusal(
            id,
            format!("Cook attempt `{run_id}` has a held promotion claim (holder `{owner}`, lease expires at {deadline}). Wait for the holder to finish; if it does not, reconcile once the lease expires."),
            next,
        );
    }
    regate_refusal(
        id,
        format!("Cook attempt `{run_id}` has reconciliation pending; reconcile before re-running its gates."),
        next,
    )
}

/// The one admission decision for review feedback on a published Cook.
///
/// `cook --task-url <PR>` uses the live decision before routing an owned PR.
/// `cook-feedback` uses only the recorded checks at submission; its worker
/// performs the live checks when recovery can proceed.
/// `Ok` means the owning Cook can take a review rework (or has no
/// publication, so ordinary recovery decides); an error is the refusal.
pub fn published_feedback_admission(id: &str) -> Result<()> {
    let key = resolve_cook_key(id, &[])?;
    let recipe = super::load_recipe(&key)?;
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    published_feedback_decision(&store, &recipe, true).map(|_| ())
}

/// The one admission decision for `agent-task cook --task-url <PR>` when a
/// Cook already published that PR.
///
/// A new Cook is admitted when the task is not a PR, nobody published it, or
/// the owning Cook can be succeeded (terminal, no live driver): it takes over
/// the destination and publishes to the PR. While the owner is live the
/// rework belongs to it, so the refusal is whatever [`published_feedback_admission`]
/// says: the `cook-feedback` command when it can take the rework, otherwise
/// its own refusal (spent budget, closed PR, GitHub unreachable).
pub fn owned_pr_rework_admission(task_url: &str) -> Result<()> {
    if !super::is_github_pull_request_url(task_url) {
        return Ok(());
    }
    let Some(cook_id) = super::resolve_published_cook_id(task_url)? else {
        return Ok(());
    };
    if crate::agent_task_promotion::cook_can_be_succeeded(&cook_id) {
        return Ok(());
    }
    published_feedback_admission(&cook_id)?;
    let cook = homeboy_core::error::posix_quote_arg(&cook_id);
    let command = format!("homeboy agent-task cook-feedback {cook} --file feedback.md");
    let mut error = Error::validation_invalid_argument(
        "task-url",
        format!("This PR belongs to Cook {cook_id}. Save your rework instructions to feedback.md, then continue the owning Cook with `{command}`."),
        Some(task_url.to_string()),
        Some(vec![command]),
    );
    error.details[super::cook_admission_key::ADMITTED_COOK_DETAIL] =
        serde_json::json!({ "cook_id": cook_id });
    Err(error)
}

/// The legal command that runs a Cook's unconsumed feedback: `recover` while
/// the Cook's review rework has budget, else a new Cook adopting its PR.
pub(super) fn unconsumed_feedback_next_action(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) -> String {
    let recover = format!(
        "homeboy agent-task recover {}",
        homeboy_core::error::posix_quote_arg(cook_id)
    );
    let Ok(recipe) =
        super::cook_recipe::CookRecipeStore::for_lifecycle_store(store).load_recipe(cook_id)
    else {
        return recover;
    };
    feedback_budget_handoff(store, &recipe).unwrap_or(recover)
}

/// Name the existing PR for rework if one is known; before first publication,
/// start from the recipe's original task (or give a standalone Cook command).
pub(super) fn feedback_budget_handoff(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
) -> Option<String> {
    let latest = recipe.attempts.last()?;
    let next = latest.attempt.checked_add(1)?;
    if next <= cook_attempt_limit(store, recipe, next).ok()? {
        return None;
    }
    let pr = latest_published_attempt(store, recipe)
        .ok()
        .flatten()
        .map(|(pr, _)| pr);
    let task_url = pr.as_deref().or_else(|| {
        recipe
            .attempts
            .first()?
            .plan
            .tasks
            .first()?
            .workspace
            .task_url
            .as_deref()
    });
    Some(match task_url {
        Some(url) => format!(
            "homeboy agent-task cook --task-url {} --prompt @feedback.md",
            homeboy_core::error::posix_quote_arg(url)
        ),
        None => "homeboy agent-task cook --prompt @feedback.md".to_string(),
    })
}

/// Whether `error` is the admission decision's refusal because the owning
/// Cook's review rework has spent its attempt budget, so a new Cook may adopt
/// the PR. Any other refusal (closed PR, GitHub unreachable) is not a handoff.
pub fn is_review_rework_budget_spent(error: &Error) -> bool {
    error.details["field"] == REVIEW_REWORK_BUDGET_SPENT
}

const REVIEW_REWORK_BUDGET_SPENT: &str = "cook_feedback.review_rework_budget";

/// The candidate review feedback binds to by default: the head the Cook's
/// latest publication pushed to its PR, never a superseded attempt's
/// candidate. `None` when the Cook has no publication.
pub fn published_feedback_candidate(id: &str) -> Result<Option<String>> {
    let key = resolve_cook_key(id, &[])?;
    let recipe = super::load_recipe(&key)?;
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let Some((_, _, record)) = latest_published_attempt_before(&store, &recipe, u32::MAX)? else {
        return Ok(None);
    };
    Ok(published_head_sha(&record).or_else(|| crate::agent_task_feedback::candidate_sha(&record)))
}

/// The head commit `record`'s publication receipt pushed to its PR.
pub(super) fn published_head_sha(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<String> {
    record
        .cook_delivery()
        .delivery()?
        .publication?
        .head_sha()
        .map(str::to_string)
}

/// `Ok(None)`: no publication. `Ok(Some(pr))`: a review rework of `pr` is
/// admissible. With `live_probes`, the PR must also still be open on GitHub.
pub(super) fn published_feedback_decision(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    live_probes: bool,
) -> Result<Option<String>> {
    let Some((_, pr, record)) = latest_published_attempt_before(store, recipe, u32::MAX)? else {
        return Ok(None);
    };
    let latest = recipe
        .attempts
        .last()
        .expect("validated recipe has an attempt");
    // A zero-execution failure is replaced in place, so it needs no new slot.
    let replaces_latest = latest.run_id != record.run_id
        && store
            .read_record_bounded(&latest.run_id)
            .is_ok_and(|latest| {
                super::cook_pre_execution::can_replace_pre_execution_attempt(&latest)
            });
    let next_attempt = latest.attempt.saturating_add(1);
    if !replaces_latest && next_attempt > cook_attempt_limit(store, recipe, next_attempt)? {
        let url = published_feedback_pr_url(&pr).unwrap_or(&pr);
        let command = format!(
            "homeboy agent-task cook --task-url {}",
            homeboy_core::error::posix_quote_arg(url)
        );
        // A new Cook can take the PR over only once this one can be
        // succeeded; until then, name the wait before the command.
        if crate::agent_task_promotion::cook_can_be_succeeded(&recipe.cook_id) {
            return Err(Error::validation_invalid_argument(
                REVIEW_REWORK_BUDGET_SPENT,
                format!(
                    "The review rework of {url} has used its attempt budget. Rework the PR with a new Cook on its existing head branch: `{command}`."
                ),
                Some(recipe.cook_id.clone()),
                Some(vec![command]),
            ));
        }
        let watch = format!(
            "homeboy agent-task status {} --watch",
            homeboy_core::error::posix_quote_arg(&recipe.cook_id)
        );
        return Err(Error::validation_invalid_argument(
            REVIEW_REWORK_BUDGET_SPENT,
            format!(
                "The review rework of {url} has used its attempt budget, and Cook {} has not finished. Wait for it with `{watch}`, then rework the PR with a new Cook on its existing head branch: `{command}`.",
                recipe.cook_id
            ),
            Some(recipe.cook_id.clone()),
            Some(vec![watch, command]),
        ));
    }
    if live_probes {
        check_published_pr_open(&pr)?;
    } else {
        published_feedback_pr_url(&pr)?;
    }
    super::cook_published_workspace::PublishedWorkspace {
        recipe,
        pr: &pr,
        publication: &record,
    }
    .check(&latest.plan, live_probes)?;
    Ok(Some(pr))
}

pub(super) fn require_cook_attempt_budget(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    attempt: u32,
) -> Result<()> {
    if attempt > cook_attempt_limit(store, recipe, attempt)? {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.retry_budget.max_attempts",
            "manual retry would exceed the durable Cook attempt budget",
            Some(recipe.cook_id.clone()),
            None,
        ));
    }
    Ok(())
}

/// The highest attempt number `attempt` may have.
///
/// A review rework is new work: every attempt after the Cook's latest
/// publication (earlier than `attempt`) gets the Cook's own `--attempts`
/// budget again, and the attempts that produced the publication don't count.
pub(super) fn cook_attempt_limit(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    attempt: u32,
) -> Result<u32> {
    let max_attempts = recipe
        .retry_budget
        .get("max_attempts")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.retry_budget.max_attempts",
                "durable Cook recipe is missing a valid max_attempts budget",
                Some(recipe.cook_id.clone()),
                None,
            )
        })?;
    Ok(max_attempts.saturating_add(review_rework_base(store, recipe, attempt)?))
}

/// The attempt number a review rework's budget counts from: the Cook's latest
/// publication earlier than `attempt`, or 0 before any publication.
pub(super) fn review_rework_base(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    attempt: u32,
) -> Result<u32> {
    Ok(latest_published_attempt_before(store, recipe, attempt)?
        .map_or(0, |(published, _, _)| published))
}

pub(super) fn published_feedback_pr_url(pr: &str) -> Result<&str> {
    let url = pr
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or(pr)
        .trim_end_matches('/');
    if super::is_github_pull_request_url(url) {
        Ok(url)
    } else {
        Err(Error::validation_invalid_argument(
            "cook_feedback",
            "Published Cook feedback requires a GitHub PR URL in the publication receipt",
            Some(pr.to_string()),
            None,
        ))
    }
}

fn check_published_pr_open(pr: &str) -> Result<()> {
    use std::time::{Duration, Instant};

    let pr = published_feedback_pr_url(pr)?;
    let refuse = |reason: String| {
        Error::validation_invalid_argument("cook_feedback", reason, Some(pr.to_string()), None)
    };
    let output = homeboy_core::git::GhClient::for_url(pr)?
        .output_noninteractive_until(
            &["pr", "view", pr, "--json", "state"],
            Instant::now() + Duration::from_secs(5),
            16 * 1024,
        )
        .map_err(|error| {
            if error.message.contains("deadline") {
                refuse(
                    "Timed out inspecting the published PR; check GitHub connectivity and retry"
                        .into(),
                )
            } else {
                refuse(format!("Could not inspect published PR: {error}"))
            }
        })?;
    if !output.status.success() {
        return Err(refuse(format!(
            "Could not inspect published PR: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let state: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| refuse(format!("Invalid published PR response: {error}")))?;
    published_feedback_pr_state(pr, &state)
}

fn published_feedback_pr_state(pr: &str, state: &Value) -> Result<()> {
    match state["state"].as_str() {
        Some("OPEN") => Ok(()),
        observed => Err(
            super::closed_cook_pull_request(pr, observed.unwrap_or_default(), None).unwrap_or_else(
                || {
                    Error::invalid_argument_for(
                        "cook_feedback",
                        format!("Published PR has unrecognized state {}", state["state"]),
                        pr,
                    )
                },
            ),
        ),
    }
}

#[cfg(test)]
mod published_feedback_tests {
    use super::*;

    #[test]
    fn only_open_prs_admit_review_revisions() {
        let pr = "https://github.com/example/repo/pull/7";
        assert!(published_feedback_pr_state(pr, &serde_json::json!({"state": "OPEN"})).is_ok());
        for state in ["MERGED", "CLOSED", "UNKNOWN"] {
            assert!(published_feedback_pr_state(pr, &serde_json::json!({"state": state})).is_err());
        }
        assert!(published_feedback_pr_state(pr, &Value::Null).is_err());
    }
}

/// The newest delivery receipt belongs to the Cook even if a later attempt
/// failed before dispatch. Keep these reads non-initializing for retry projections.
pub(super) fn latest_published_attempt(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
) -> Result<Option<(String, agent_task_lifecycle::AgentTaskRunRecord)>> {
    Ok(latest_published_attempt_before(store, recipe, u32::MAX)?
        .map(|(_, pr, record)| (pr, record)))
}

/// The pull request this Cook last published, `None` when it published none or
/// its records cannot be read.
pub(crate) fn published_cook_pull_request(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
) -> Option<String> {
    latest_published_attempt(store, recipe)
        .ok()
        .flatten()
        .map(|(pr, _)| pr)
}

/// The Cook's latest push that no publication receipt names. A push older than
/// the newest published attempt is superseded. An unreadable push is an error:
/// the owner of the head branch is then unproven.
pub(super) fn unfinished_push(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
) -> Result<Option<crate::agent_task_finalization::PublicationPush>> {
    for attempt in recipe.attempts.iter().rev() {
        if !agent_task_lifecycle::run_record_exists_readonly_in_store(store, &attempt.run_id)? {
            continue;
        }
        let record = agent_task_lifecycle::exact_record_bounded_in_store(store, &attempt.run_id)?;
        if let Some(push) = record.cook_delivery().artifacts().push.clone() {
            return serde_json::from_value(push).map(Some).map_err(|error| {
                homeboy_core::Error::internal_json(
                    error.to_string(),
                    Some(format!("publication push of run {}", attempt.run_id)),
                )
            });
        }
        if published_pull_request(&record).is_some() {
            break;
        }
    }
    Ok(None)
}

/// The newest published attempt numbered below `before`, with its PR.
fn latest_published_attempt_before(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    before: u32,
) -> Result<Option<(u32, String, agent_task_lifecycle::AgentTaskRunRecord)>> {
    for attempt in recipe.attempts.iter().rev() {
        if attempt.attempt >= before
            || !agent_task_lifecycle::run_record_exists_readonly_in_store(store, &attempt.run_id)?
        {
            continue;
        }
        let record = agent_task_lifecycle::exact_record_bounded_in_store(store, &attempt.run_id)?;
        if let Some(pr) = published_pull_request(&record) {
            return Ok(Some((attempt.attempt, pr, record)));
        }
    }
    Ok(None)
}

/// The pull request a publication receipt proves the attempt is published as
/// (ready for review or as a draft).
fn published_pull_request(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Option<String> {
    let delivery = record.cook_delivery().delivery()?;
    let publication = delivery.publication.as_ref().filter(|p| p.published)?;
    publication
        .pr_url
        .clone()
        .or_else(|| publication.pr_identity())
}

/// The recovery plan a verb that also serves non-Cook runs must hand to
/// [`recover_cook`] instead of deciding a Cook's next step itself.
///
/// `Some` only when `id` is a durable Cook ID (the Cook alias, not one exact
/// attempt) whose durable state names a step `recover` performs. `None` keeps
/// the calling verb's own behavior: a non-Cook run, an exact attempt ID, an
/// in-flight Cook (for example a queued admission `resume` re-arms), a Cook
/// whose state admits no step, or a Cook whose recovery plan cannot be read.
pub fn cook_recovery_delegation(id: &str) -> Option<CookRecoveryPlan> {
    if super::load_recipe(id).is_err() {
        return None;
    }
    plan_cook_recovery(id)
        .ok()
        .filter(|plan| !plan.step.is_none())
}

/// Perform (or, with `preflight`, only report) the one next recovery step.
///
/// Operator inputs select a publication decision; it is refused for every
/// other step so it can never redirect recovery. `request.overrides` are
/// explicit operator inputs that reserve a successor attempt with a changed
/// parameter; they are refused where the step forbids a fresh provider attempt
/// (a held claim, an artifact choice, a replacement fork). `request.publish`
/// feeds publication, or records a title for it before resuming an ungated
/// candidate. It never combines with continuation overrides.
/// Operator gates and external proof for an applied candidate are regate
/// inputs (`request.regate_inputs`).
///
/// With `preflight`, a continuation step also runs the continuation admission
/// checks and a publication step validates the hydrated publication, both
/// reported as `admission`; the exit code is the report's.
///
/// Recovery is bounded: observation-store lock contention re-plans and
/// retries with backoff, then reports `observation_store.busy`. A step that
/// left its durable state unchanged is recorded, so the next `recover` from
/// that state reports [`CookRecoveryStep::Blocked`] instead of looping.
pub fn prepare_admitted_recovery_continuation(run_id: &str) -> Result<()> {
    // The admitted step names remaining work, so its continuation must be
    // claimable before the handler runs; otherwise the handler finds nothing
    // to consume and reports a no-op (#17494).
    let plan = plan_cook_recovery(run_id)?;
    super::CookRecipeStore::from_current_data_root()?
        .schedule_recovery_continuation(&plan.cook_id, run_id)
}

/// Failure code of an admitted `continue` step that ran neither a provider
/// attempt nor the gates and left the Cook exactly as it found it (#20316).
pub const CONTINUE_NO_PROGRESS_CODE: &str = "agent_task.recover_continue_no_progress";

/// Why an admitted `continue` step could not make progress (#20316).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CookContinueNoProgressReason {
    /// The Cook's attempt budget is spent, so no provider attempt can run.
    AttemptBudgetExhausted,
    /// Budget remains, but the Cook holds no new input for a provider attempt.
    NoNewInput,
}

/// The durable facts a `continue` step changes when it makes progress: a new
/// attempt, provider outcome, candidate, gate run, status or publication.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ContinuationProgress {
    attempts: Vec<String>,
    state: Option<String>,
    status: Option<String>,
    outcomes: usize,
    candidate: Option<String>,
    promotion: Option<String>,
    published: bool,
}

fn continuation_progress(cook_id: &str, run_id: &str) -> ContinuationProgress {
    let attempts = super::load_recipe(cook_id)
        .map(|recipe| {
            recipe
                .attempts
                .iter()
                .map(|attempt| attempt.run_id.clone())
                .collect()
        })
        .unwrap_or_default();
    let observed = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        .ok()
        .and_then(|store| store.read_record_with_aggregate_bounded(run_id).ok());
    let Some((record, aggregate)) = observed else {
        return ContinuationProgress {
            attempts,
            state: None,
            status: None,
            outcomes: 0,
            candidate: None,
            promotion: None,
            published: false,
        };
    };
    ContinuationProgress {
        attempts,
        state: Some(format!("{:?}", record.state())),
        status: Some(
            agent_task_lifecycle::CookRunState::of(&record)
                .status
                .to_string(),
        ),
        outcomes: aggregate.map_or(0, |aggregate| aggregate.outcomes.len()),
        candidate: record
            .candidate()
            .map(|candidate| candidate.candidate_sha.clone()),
        promotion: super::cook_promotion::persisted_promotion_from_record(run_id, &record)
            .ok()
            .flatten()
            .and_then(|promotion| serde_json::to_string(&promotion).ok())
            .or_else(|| {
                super::recorded_promotion_report(record.cook_delivery())
                    .ok()
                    .flatten()
                    .map(|promotion| promotion.to_string())
            }),
        published: record
            .cook_delivery()
            .delivery()
            .is_some_and(|delivery| delivery.published()),
    }
}

/// Perform an admitted `continue` step through `continuation` and hold it to
/// the progress it reports. A continuation that exits zero but ran neither a
/// provider attempt nor the gates, and changed no candidate, status or
/// publication, is not a success: it is refused with a typed reason and a
/// next command that changes the Cook's input, and the planner stops naming
/// the same `recover` (#20316).
pub fn perform_admitted_continuation(
    run_id: &str,
    rearm: bool,
    continuation: impl FnOnce() -> Result<(Value, i32)>,
) -> Result<(Value, i32)> {
    if !rearm {
        prepare_admitted_recovery_continuation(run_id)?;
    }
    let cook_id = plan_cook_recovery(run_id).ok().map(|plan| plan.cook_id);
    let before = cook_id
        .as_deref()
        .map(|cook_id| continuation_progress(cook_id, run_id));
    let (value, exit_code) = continuation()?;
    let (Some(cook_id), Some(before)) = (cook_id, before) else {
        return Ok((value, exit_code));
    };
    if exit_code != 0 || continuation_progress(&cook_id, run_id) != before {
        return Ok((value, exit_code));
    }
    Ok((continue_no_progress_refusal(&cook_id, run_id, value), 1))
}

/// The typed refusal of a `continue` step that made no progress, recorded as
/// the Cook's no-progress marker so status names its next command.
fn continue_no_progress_refusal(cook_id: &str, run_id: &str, mut value: Value) -> Value {
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok();
    let recipe = super::load_recipe(cook_id).ok();
    let record = agent_task_lifecycle::exact_record(run_id).ok();
    let handoff = store
        .as_ref()
        .zip(recipe.as_ref())
        .and_then(|(store, recipe)| feedback_budget_handoff(store, recipe));
    let quoted = homeboy_core::error::posix_quote_arg(cook_id);
    let (reason, next_command, remedy) = match handoff {
        Some(command) => (
            CookContinueNoProgressReason::AttemptBudgetExhausted,
            command,
            "the attempt budget is spent, so no provider attempt can run; write the fix instructions (including the failing gate output) to feedback.md and start a new Cook with them",
        ),
        None => (
            CookContinueNoProgressReason::NoNewInput,
            match record
                .as_ref()
                .and_then(crate::agent_task_feedback::candidate_sha)
                .or_else(|| {
                    record
                        .as_ref()
                        .and_then(|record| record.candidate())
                        .map(|candidate| candidate.candidate_sha.clone())
                }) {
                Some(candidate) => format!(
                    "homeboy agent-task cook-feedback {quoted} --candidate {} --file feedback.md",
                    homeboy_core::error::posix_quote_arg(&candidate)
                ),
                None => format!("homeboy agent-task diagnose {quoted}"),
            },
            "the Cook holds no new input for a provider attempt; submit feedback (for example the failing gate findings) and the next `recover` runs a provider attempt that consumes it",
        ),
    };
    let message = format!(
        "`continue` ran no provider attempt and no gates, and left the Cook's candidate and status unchanged: {remedy}. Next: `{next_command}`"
    );
    let failure = serde_json::json!({
        "code": CONTINUE_NO_PROGRESS_CODE,
        "message": message,
        "reason": reason,
        "next_command": next_command,
        "details": { "cook_id": cook_id, "run_id": run_id },
    });
    if let Some(record) = record.as_ref() {
        write_no_progress_marker(
            cook_id,
            &CookRecoveryNoProgress {
                run_id: run_id.to_string(),
                status: agent_task_lifecycle::CookRunState::of(record)
                    .status
                    .to_string(),
                step: "resume".to_string(),
                blocker: message,
                environment: recovery_environment(),
                fingerprint: None,
                attempts: Vec::new(),
                next_command: Some(next_command),
            },
        );
    }
    match value.as_object_mut() {
        Some(object) => {
            object.insert("failure".to_string(), failure);
            value
        }
        None => serde_json::json!({ "result": value, "failure": failure }),
    }
}

pub fn recover_cook(
    id: &str,
    request: CookRecoveryRequest,
    performer: &dyn CookRecoveryPerformer,
) -> Result<(CookRecoveryReport, i32)> {
    with_store_contention_backoff(
        "agent-task recover",
        |outcome: &Result<(CookRecoveryReport, i32)>| match outcome {
            Ok((report, _)) => report
                .failure
                .as_ref()
                .is_some_and(|failure| failure["code"] == STORE_BUSY_CODE),
            Err(error) => is_store_contention(error),
        },
        || recover_cook_once(id, request.clone(), performer, None),
    )
    .map(|(mut report, exit_code)| {
        // A nonzero exit always declares its cause and next command (#18845).
        if exit_code != 0 {
            if let Ok(value) = serde_json::to_value(&report) {
                let value = ensure_recover_failure_contract(value, exit_code, id);
                report.failure = value.get("failure").cloned();
            }
        }
        (report, exit_code)
    })
}

fn recover_cook_once(
    id: &str,
    request: CookRecoveryRequest,
    performer: &dyn CookRecoveryPerformer,
    replayed: Option<(&str, bool)>,
) -> Result<(CookRecoveryReport, i32)> {
    // Planning runs in its own stack frame, so its temporaries are not held
    // under the performed step, which can dispatch a whole Cook attempt.
    let PlannedRecoveryStep {
        report,
        regate_inputs,
        publish,
        explicit_inputs,
    } = match plan_recovery_step(id, request.clone(), performer, replayed)? {
        ControlFlow::Break(outcome) => return Ok(outcome),
        ControlFlow::Continue(planned) => *planned,
    };
    let run_id = report.run_id.clone();
    let run_id = run_id.as_str();
    if let CookRecoveryStep::ReplayRunnerResult {
        runner_id,
        runner_job_id,
    } = &report.step
    {
        let replay = (|| {
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
            let recipes = super::CookRecipeStore::for_lifecycle_store(&store);
            let _driver = recipes
                .try_acquire_cook_driver(&report.cook_id)?
                .ok_or_else(|| {
                    Error::internal_unexpected(
                        "another controller is driving this Cook; replay did not start",
                    )
                })?;
            if super::resolve_cook_continuation_run_id(&report.cook_id)? != run_id {
                return Err(Error::internal_unexpected(
                    "the latest Cook attempt changed before replay",
                ));
            }
            agent_task_lifecycle::replay_runner_result_in_store(
                &store,
                run_id,
                runner_id,
                runner_job_id,
            )
        })();
        let failure = match replay {
            Ok(failure) => failure,
            Err(error) => return Ok(finish_performed_step(report, Err(error))),
        };
        let (mut next, code) =
            recover_cook_once(id, request, performer, Some((run_id, failure.is_none())))?;
        let next_step = next.step.clone();
        if failure.is_none() {
            next.step = report.step.clone();
        }
        attach_runner_result_replay(
            &mut next,
            serde_json::json!({
                "step": "replay_runner_result",
                "runner_id": runner_id,
                "runner_job_id": runner_job_id,
                "next_step": next_step,
                "failure": failure,
            }),
        );
        return Ok((next, code));
    }
    let before = (
        report.run_id.clone(),
        report.status.clone(),
        report.step.clone(),
    );
    note_recovery_attempt(&report.cook_id, run_id, &report.step);
    let result = (|| {
        Ok(match &report.step {
            CookRecoveryStep::Regate | CookRecoveryStep::Reverify => {
                performer.regate(run_id, &regate_inputs)?
            }
            CookRecoveryStep::Repair | CookRecoveryStep::RepairTarget => {
                let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
                let record = agent_task_lifecycle::exact_record_in_store(&store, run_id)?;
                let blocker = recorded_delivery_blocker(&record).filter(|blocker| {
                    blocker.recovery_step() == Some(CookRecoveryStep::RepairTarget)
                });
                (
                    super::cook_feedback::submit_delivery_feedback(
                        &super::CookRecipeStore::for_lifecycle_store(&store),
                        &report.cook_id,
                        &record,
                        blocker.as_ref(),
                        true,
                    )?,
                    0,
                )
            }
            CookRecoveryStep::Retry { .. } => {
                // A fresh provider attempt never starts from a pre-patched
                // destination (#16292).
                let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
                let recipe = super::load_recipe(&report.cook_id)?;
                // A feedback revision refines the candidate, unlike an
                // ordinary retry that needs a clean destination.
                let feedback_revision = report.step
                    == CookRecoveryStep::Retry {
                        replaces_checkpoint: false,
                    }
                    && crate::agent_task_feedback::has_pending(&store, &report.cook_id);
                if !feedback_revision && latest_published_attempt(&store, &recipe)?.is_none() {
                    let source = store.read_record_bounded(run_id)?;
                    super::cook_attempt_workspace::prepare_fresh_attempt_workspace_for_cook(
                        &recipe, &source,
                    )?;
                }
                performer.retry(run_id)?
            }
            CookRecoveryStep::Reconcile => performer.reconcile(run_id)?,
            CookRecoveryStep::Adopt { candidate_ref } => performer.adopt(run_id, candidate_ref)?,
            CookRecoveryStep::Relaunch => relaunch_unmaterialized_cook(&report.cook_id)?,
            CookRecoveryStep::Publish => {
                // A flagless recover writes a missing review through the
                // review continuation before publishing (#20482).
                if publish.is_empty() && !replayed.is_some_and(|(_, projected)| projected) {
                    if let Some(executor) = performer.review_executor() {
                        super::cook_review_continuation::continue_missing_review_for_recovery(
                            &report.cook_id,
                            run_id,
                            executor,
                        );
                    }
                }
                performer.publish(run_id, &publish, false)?
            }
            CookRecoveryStep::Blocked { .. }
            | CookRecoveryStep::None { .. }
            | CookRecoveryStep::NotRecoverable { .. }
            | CookRecoveryStep::DependencyHydrationFailed { .. }
            | CookRecoveryStep::RepairGateEnvironment { .. }
            | CookRecoveryStep::FeedbackHandoff { .. } => {
                unreachable!("no-step handled before performing")
            }
            CookRecoveryStep::Continue { .. } | CookRecoveryStep::ReplayRunnerResult { .. } => {
                unreachable!("continuation and replay are handled before performing")
            }
        })
    })();
    let (report, exit_code) = finish_performed_step(report, result);
    if !explicit_inputs {
        record_recovery_progress(id, before, &report);
    }
    Ok((report, exit_code))
}

/// A recovery step planned and admitted for performing, with the operator
/// inputs it performs with.
struct PlannedRecoveryStep {
    report: CookRecoveryReport,
    regate_inputs: CookRegateInputs,
    publish: CookPublishRequest,
    explicit_inputs: bool,
}

/// Plans a Cook's recovery step and validates its operator inputs. `Break`
/// carries a report that needs no performed step.
fn plan_recovery_step(
    id: &str,
    request: CookRecoveryRequest,
    performer: &dyn CookRecoveryPerformer,
    replayed: Option<(&str, bool)>,
) -> Result<ControlFlow<(CookRecoveryReport, i32), Box<PlannedRecoveryStep>>> {
    let CookRecoveryRequest {
        preflight,
        regate,
        regate_inputs,
        unblock,
        overrides,
        corrected_gates,
        publish,
    } = request;
    if regate {
        regate_inputs.validate_placement()?;
    }
    // Explicit operator inputs change what the step does, so they are never
    // a repeat of the previous recovery's step.
    let explicit_inputs =
        regate || !overrides.is_empty() || corrected_gates.is_some() || !publish.is_empty();
    if !regate && regate_inputs.changes_gate_policy() {
        return Err(Error::validation_invalid_argument(
            "regate",
            "replacement regate gates and gate budgets require --regate",
            Some(id.to_string()),
            Some(vec![format!(
                "homeboy agent-task recover {id} --regate --verify '<COMMAND>'"
            )]),
        ));
    }
    if unblock && !preflight {
        clear_no_progress_for(id);
    }
    if !preflight {
        if let Ok(run_id) = super::resolve_cook_continuation_run_id(id) {
            if let Ok(record) = agent_task_lifecycle::exact_record(&run_id) {
                if agent_task_lifecycle::reject_retired_run_workspace_evidence(&record, &run_id)
                    .is_ok()
                    && (agent_task_lifecycle::recorded_store_contention(&record)
                        || (record.state()
                            == homeboy_lifecycle_contract::RunExecutionState::Running
                            && !removed_runner_attempt(&record)))
                {
                    agent_task_lifecycle::reconcile_status(&run_id)?;
                }
            }
        }
    }
    // Pending feedback is a newer instruction than any CI verdict, so it goes
    // to the planner below instead of ending recovery at the CI receipt.
    let lifecycle = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let ci_receipt = super::cook_ci::cook_ci_status(id)?.filter(|ci| {
        !crate::agent_task_feedback::has_pending(&lifecycle, ci["cook_id"].as_str().unwrap_or(id))
    });
    if let Some(ci) = ci_receipt {
        if regate && !preflight && ci["status"] != super::cook_ci::CI_RETRYING_STATUS {
            return Err(regate_refusal(
                id,
                super::cook_ci::cook_ci_reason(&ci),
                format!(
                    "homeboy agent-task recover {}",
                    homeboy_core::error::posix_quote_arg(id)
                ),
            ));
        }
        if corrected_gates.is_some() {
            return Err(Error::validation_invalid_argument(
                "verify",
                "CI recovery does not accept recipe gate corrections",
                Some(id.to_string()),
                None,
            ));
        }
        // A receipt already handed back to the agent is followed through its
        // attempts; every other receipt is re-polled first.
        let handed_back = ci["status"] == super::cook_ci::CI_RETRYING_STATUS;
        let ci = if preflight || handed_back {
            ci
        } else {
            super::cook_ci::repoll_cook_ci(id)?.unwrap_or(ci)
        };
        let status = ci["status"].as_str().unwrap_or("awaiting_ci").to_owned();
        // Red CI handed back to the agent is pending Cook feedback, so the
        // planner below dispatches the next attempt on the PR branch.
        if status != super::cook_ci::CI_RETRYING_STATUS {
            let exit = i32::from(matches!(
                status.as_str(),
                "ci_gate_failed" | "ci_infrastructure" | "pr_closed"
            ));
            return Ok(ControlFlow::Break((
                CookRecoveryReport {
                    schema: COOK_RECOVERY_SCHEMA,
                    cook_id: ci["cook_id"].as_str().unwrap_or(id).to_owned(),
                    run_id: id.to_owned(),
                    status,
                    step: CookRecoveryStep::None {
                        reason: super::cook_ci::cook_ci_reason(&ci),
                    },
                    preflight,
                    overrides: None,
                    regate: None,
                    gate_placement: None,
                    component_gate_summary: None,
                    admission: None,
                    result: Some(ci),
                    failure: None,
                },
                exit,
            )));
        }
    }
    let mut plan = plan_cook_recovery(id)?;
    if matches!(plan.step, CookRecoveryStep::NotRecoverable { .. }) {
        return Ok(ControlFlow::Break(finish_without_step(
            CookRecoveryReport {
                schema: COOK_RECOVERY_SCHEMA,
                cook_id: plan.cook_id,
                run_id: plan.run_id,
                status: plan.status,
                step: plan.step,
                preflight,
                overrides: None,
                regate: None,
                gate_placement: None,
                component_gate_summary: None,
                admission: None,
                result: None,
                failure: None,
            },
        )));
    }
    // A handoff parent cancelled after its child already harvested a candidate
    // fences every finalization boundary of that candidate. Hand custody to the
    // child first, or every step below re-enters the same refusal (#19561).
    if !preflight
        && agent_task_lifecycle::reopen_cancelled_detached_cook_handoff_for_candidate_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
            &plan.cook_id,
        )?
    {
        plan = plan_cook_recovery(id)?;
    }
    // A driver that has only waited for admission past the takeover
    // threshold no longer owns the Cook: take it over, then re-plan (#20094).
    if !preflight
        && agent_task_lifecycle::take_over_admission_waiting_owner_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
            &plan.run_id,
        )?
        .is_some()
    {
        plan = plan_cook_recovery(id)?;
    }
    if !preflight
        && plan.step == CookRecoveryStep::Reconcile
        && agent_task_lifecycle::exact_record(&plan.run_id)
            .is_ok_and(|record| removed_runner_attempt(&record) || orphaned_attempt(&record))
    {
        // Reuse the scoped repair, including its authoritative refresh and
        // postcondition. Then plan from the durable runner.job_lost or
        // retryable reconcile cancellation so the existing candidate/recipe
        // recovery (a retry for an orphaned attempt) runs in this invocation.
        let reconciliation = super::reconcile_run(&plan.run_id, false)?;
        if let Some(failure) = reconciliation.failure_summary() {
            return Err(Error::internal_unexpected(failure));
        }
        plan = plan_cook_recovery(id)?;
    }
    if regate {
        refuse_regate_over_live_gate(&plan.run_id, &plan.cook_id)?;
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
        let fence = store
            .read_cook_index(&plan.cook_id)
            .ok()
            .and_then(|index| index.cancellation_fence);
        let index_fenced = fence.is_some();
        // Regate is admitted exactly when the run state's legal actions name
        // it, the same projection `status` reads (#17976). A cancelled mission
        // whose latest attempt settled unowned defers to the candidate's own
        // fenced verdict below: cancellation preserves earlier candidates.
        if let Ok(record) = agent_task_lifecycle::exact_record(&plan.run_id) {
            let state =
                agent_task_lifecycle::CookRunState::of(&record).with_cook_index_fence(index_fenced);
            if !(state.allows_regate() || (index_fenced && state.terminal && !state.live_owner)) {
                return Err(attempt_regate_refusal(
                    id,
                    &record,
                    &state,
                    fence.as_ref(),
                    &plan.cook_id,
                ));
            }
        } else if let Some(fence) = &fence {
            return Err(fenced_regate_refusal(id, &plan.cook_id, fence));
        }
        if plan.step == CookRecoveryStep::Reconcile {
            return Err(reconcile_regate_refusal(&store, id, &plan.run_id));
        }
        if !overrides.is_empty() || corrected_gates.is_some() || !publish.is_empty() {
            return Err(Error::validation_invalid_argument(
                "regate",
                "regate cannot be combined with other recovery inputs",
                Some(id.into()),
                None,
            ));
        }
        let Some(recipe) = regate_recipe(id)? else {
            // A Cook whose admission never materialized has no recipe: no
            // provider ran, so there is no candidate to re-gate.
            if let Some(fence) = &fence {
                return Err(fenced_regate_refusal(id, &plan.cook_id, fence));
            }
            let next = match &plan.step {
                CookRecoveryStep::None { reason } => reason.clone(),
                _ => format!(
                    "recover it without --regate: `homeboy agent-task recover {}`",
                    plan.cook_id
                ),
            };
            return Err(Error::validation_invalid_argument(
                "regate",
                format!(
                    "Cook has no durable recipe because its admission never materialized, so no provider ran and there is no candidate to re-gate. {next}"
                ),
                Some(id.into()),
                None,
            ));
        };
        let record = regate_candidate_record(&recipe, id, |run_id| {
            super::cook_recipe::read_once(&store, &[], run_id)
        })
        .ok_or_else(|| {
            if let Some(fence) = &fence {
                return fenced_regate_refusal(id, &plan.cook_id, fence);
            }
            Error::validation_invalid_argument(
                "regate",
                "no candidate-bearing attempt",
                Some(id.into()),
                None,
            )
        })?;
        plan.run_id.clone_from(&record.run_id);
        refuse_regate_over_live_gate(&plan.run_id, &plan.cook_id)?;
        let candidate_state =
            agent_task_lifecycle::CookRunState::of(&record).with_cook_index_fence(index_fenced);
        if !candidate_state.allows_regate() {
            return Err(attempt_regate_refusal(
                id,
                &record,
                &candidate_state,
                fence.as_ref(),
                &plan.cook_id,
            ));
        }
        plan.status = candidate_state.status.to_string();
        if recorded_delivery_blocker(&record)
            .is_some_and(|blocker| blocker.recovery_step() == Some(CookRecoveryStep::RepairTarget))
        {
            let next = CookRecoveryStep::RepairTarget.next_action("homeboy", &plan.run_id);
            return Err(regate_refusal(
                id,
                "the target rejected the replay; the candidate needs repair, not replacement gates"
                    .into(),
                next.command,
            ));
        }
        if plan.step != CookRecoveryStep::Reverify {
            plan.step = CookRecoveryStep::Regate;
        }
    }
    // A live owner that stopped making progress, or outlived the
    // continuation deadline, no longer owns the Cook: fence it before
    // re-planning so recovery can never race its gates.
    if !preflight
        && takes_over_stalled_continuation(&plan.step)
        && agent_task_lifecycle::exact_record(&plan.run_id)
            .ok()
            .is_some_and(|record| agent_task_lifecycle::cook_continuation_stall(&record).is_some())
        && agent_task_lifecycle::fence_stalled_cook_continuation_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
            &plan.run_id,
        )?
        .is_some()
    {
        plan = plan_cook_recovery(id)?;
    }
    // Ownership wins over every operator override.
    // Report the durable claim and progress without touching admission or gates.
    let live_record = agent_task_lifecycle::exact_record(&plan.run_id).ok();
    if let Some((record, CookRecoveryOwner::Continuation { work: owner, stall })) = live_record
        .as_ref()
        .and_then(|record| Some((record, cook_recovery_owner(record, true)?)))
    {
        let stall = stall.filter(|_| preflight);
        if stall.is_some() || owner.is_some() {
            let status = if stall.is_some() {
                "stalled"
            } else {
                "in_flight"
            };
            let next_action = format!("homeboy agent-task status {} --watch", plan.cook_id);
            let pid = owner
                .and_then(|owner| owner.owner_pid())
                .unwrap_or_default();
            if regate && !preflight {
                if let Some(receipt) = super::recovery_step_in_flight(&plan.run_id)? {
                    return Err(super::regate_step_in_flight(&receipt));
                }
                return Err(regate_refusal(
                    id,
                    format!(
                        "continuation owner pid {pid} holds Cook attempt `{}`",
                        plan.run_id
                    ),
                    next_action,
                ));
            }
            let step = if stall.is_some() {
                plan.step
            } else {
                CookRecoveryStep::none(format!(
                    "Continuation owner pid {pid} is in flight; {next_action}"
                ))
            };
            return Ok(ControlFlow::Break((
                CookRecoveryReport {
                    schema: COOK_RECOVERY_SCHEMA,
                    cook_id: plan.cook_id.clone(),
                    run_id: plan.run_id,
                    status: status.into(),
                    step,
                    preflight,
                    overrides: None,
                    regate: None,
                    gate_placement: None,
                    component_gate_summary: None,
                    admission: None,
                    result: Some(serde_json::json!({
                        "continuation": owner,
                        "progress": agent_task_lifecycle::cook_live_phase(record),
                        "next_action": stall.as_ref().map_or(next_action.as_str(), |stall| stall.next_action.as_str()),
                        "stall": stall,
                    })),
                    failure: None,
                },
                0,
            )));
        }
    }
    if let Some((run_id, projected)) = replayed {
        if plan.run_id != run_id || matches!(plan.step, CookRecoveryStep::ReplayRunnerResult { .. })
        {
            return Err(Error::internal_unexpected(
                "the Cook recovery plan changed during runner result replay; recover again",
            ));
        }
        // Replanning may observe new feedback or a provider failure. Never
        // dispatch provider work in the invocation that recovered an aggregate.
        if projected
            && !matches!(
                plan.step,
                CookRecoveryStep::Continue { .. }
                    | CookRecoveryStep::Regate
                    | CookRecoveryStep::Publish
            )
            && !plan.step.is_none()
        {
            plan.step = CookRecoveryStep::none("The runner aggregate is committed. Inspect the attempt before starting another recovery step.");
        }
    }
    let continuation_title = validate_step_inputs(&mut plan, &overrides, &publish)?;
    if !overrides.is_empty() {
        validate_overrides(&plan, preflight && overrides.has_route_override())?;
        if let Some(timeout_ms) = overrides.timeout_ms {
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
            let record = store.read_record_bounded(&plan.run_id)?;
            super::execution::preflight_cook_timeout_override(&store, &record, timeout_ms)?;
        }
    }
    // Keep the normal retry contract: only a terminal pre-execution failure
    // may change its recipe, and retry still reserves the successor.
    if let Some(gates) = corrected_gates {
        let record = agent_task_lifecycle::exact_record(&plan.run_id)?;
        if !overrides.is_empty()
            || !publish.is_empty()
            || !record.state().is_terminal()
            || agent_task_lifecycle::CookRunState::of(&record)
                .status
                .cook_status()
                != Some(CookStatus::PreExecutionFailure)
            || plan.step
                != (CookRecoveryStep::Retry {
                    replaces_checkpoint: false,
                })
        {
            return Err(Error::validation_invalid_argument(
                "verify",
                "recipe gate correction requires a pre-provider failure and cannot be combined with other recovery inputs; an applied candidate is re-verified with --regate",
                Some(plan.run_id.clone()),
                Some(vec![
                    format!("homeboy agent-task recover {} --regate --verify '<COMMAND>'", plan.run_id),
                    format!("homeboy agent-task status {}", plan.run_id),
                ]),
            ));
        }
        let store = super::CookRecipeStore::from_current_data_root()?;
        let _driver = store
            .try_acquire_cook_driver(&plan.cook_id)?
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "verify",
                    "another controller is driving this Cook",
                    Some(plan.cook_id.clone()),
                    None,
                )
            })?;
        store.correct_pre_provider_gates(&plan.cook_id, gates, preflight)?;
    }
    let is_regate = matches!(
        plan.step,
        CookRecoveryStep::Regate | CookRecoveryStep::Reverify
    );
    if is_regate
        && super::cook_promotion::persisted_promotion_for_attempt(&plan.run_id)?
            .is_some_and(|promotion| promotion.applied_with_passing_verdict())
    {
        validate_green_regate(&plan.run_id, &regate_inputs)?;
    }
    let effective_gates = if is_regate {
        super::load_recipe_for_attempt(&plan.run_id, None)?
            .map(|recipe| regate_inputs.recipe_gates(&recipe))
            .transpose()?
    } else {
        None
    };
    let gate_placement = effective_gates.as_ref().map(|gates| {
        use homeboy_control_plane_contract::ControlPlaneGatePlacement;
        match &gates.gate_environment.lab_runner {
            Some(runner_id) => ControlPlaneGatePlacement::Lab {
                runner_id: runner_id.clone(),
            },
            None => ControlPlaneGatePlacement::Local,
        }
    });
    let component_gate_summary = effective_gates
        .as_ref()
        .filter(|_| regate_inputs.gates.is_some())
        .map(replacement_component_gate_summary);
    let report = CookRecoveryReport {
        schema: COOK_RECOVERY_SCHEMA,
        cook_id: plan.cook_id,
        run_id: plan.run_id,
        status: plan.status,
        step: plan.step,
        preflight,
        overrides: (!overrides.is_empty()).then(|| overrides.clone()),
        regate: (!regate_inputs.is_empty()).then(|| regate_inputs.clone()),
        gate_placement,
        component_gate_summary,
        admission: None,
        result: None,
        failure: None,
    };
    let run_id = report.run_id.clone();
    let run_id = run_id.as_str();
    // The daemon records when it admits a queued gate job. A gate it admitted
    // after its controller died ran (or still runs) without a local fence:
    // report that gate instead of a regate as if none had started (#18709).
    let mut report = report;
    if report.step == CookRecoveryStep::Regate {
        if let Some(job) = super::cook_promotion::admitted_replacement_gate_job(run_id) {
            if job["running"] == true {
                report.status = "in_flight".into();
                let blocker = format!(
                    "Lab gate job `{}` on runner `{}` was admitted by the daemon and is still running; wait for it: {}",
                    job["job_id"].as_str().unwrap_or_default(),
                    job["runner_id"].as_str().unwrap_or_default(),
                    job["logs_command"].as_str().unwrap_or_default(),
                );
                if regate && !preflight {
                    return Err(regate_refusal(
                        id,
                        blocker,
                        format!("homeboy agent-task status {run_id} --watch"),
                    ));
                }
                report.step = CookRecoveryStep::none(blocker);
            }
            // A finished job's receipt is adopted by the regate when it is
            // bound to the recorded candidate and gate commands (#18727).
            let adoption = (job["adoptable"] == true).then(|| {
                serde_json::json!({
                    "plan": "adopt",
                    "runner_id": job["runner_id"],
                    "job_id": job["job_id"],
                    "summary": format!(
                        "the regate adopts finished Lab gate job `{}`'s receipt without running the gate again when the receipt is bound to the recorded candidate and gate commands; otherwise it re-runs the gate and records why",
                        job["job_id"].as_str().unwrap_or_default(),
                    ),
                })
            });
            let mut result = serde_json::json!({ "admitted_gate_job": job });
            if let Some(adoption) = adoption {
                result["gate_job_adoption"] = adoption;
            }
            report.result = Some(result);
        }
    }
    if report.step == CookRecoveryStep::Regate && regate_inputs.external_proof.is_none() {
        if let Some(promotion) = super::cook_promotion::persisted_promotion_for_attempt(run_id)? {
            validate_regate_timeout(run_id, &promotion, &regate_inputs)?;
        }
    }
    let continuation =
        !overrides.is_empty() || matches!(report.step, CookRecoveryStep::Continue { .. });
    if !preflight
        && (continuation
            || matches!(
                report.step,
                CookRecoveryStep::Regate | CookRecoveryStep::Reverify
            ))
    {
        if let Some(title) = continuation_title {
            super::CookRecipeStore::from_current_data_root()?
                .record_recovery_publication_title(&report.cook_id, title)?;
        }
        if let Some(admission) = performer.admit_step(&report, &overrides)? {
            note_recovery_attempt(&report.cook_id, &report.run_id, &report.step);
            let mut report = report;
            report.status = admission["status"].as_str().unwrap_or("admitted").into();
            report.admission = Some(admission);
            return Ok(ControlFlow::Break((report, 0)));
        }
        if continuation {
            return Err(Error::internal_unexpected(
                "recovery continuation must be admitted as a daemon execution step",
            ));
        }
    }
    if preflight {
        if report.step == CookRecoveryStep::Publish {
            let result = performer.publish(run_id, &publish, true);
            return Ok(ControlFlow::Break(finish_performed_step(report, result)));
        }
        let continuation = match &report.step {
            CookRecoveryStep::Continue { rearm } => Some(*rearm),
            _ => None,
        };
        // A recipe-only attempt has no lifecycle record to admit yet: the
        // continuation materializes it, which the plan already states.
        let continuation = continuation.filter(|_| report.status != RECIPE_ONLY_STATUS);
        let Some(rearm) = continuation else {
            return Ok(ControlFlow::Break((report, 0)));
        };
        let result = performer.preflight_continue_cook(run_id, rearm);
        return Ok(ControlFlow::Break(finish_performed_step(report, result)));
    }
    if report.step.is_none() || matches!(report.step, CookRecoveryStep::FeedbackHandoff { .. }) {
        return Ok(ControlFlow::Break(finish_without_step(report)));
    }
    Ok(ControlFlow::Continue(Box::new(PlannedRecoveryStep {
        report,
        regate_inputs,
        publish,
        explicit_inputs,
    })))
}

fn attach_runner_result_replay(report: &mut CookRecoveryReport, replay: Value) {
    let result = report.result.get_or_insert_with(|| serde_json::json!({}));
    if !result.is_object() {
        *result = serde_json::json!({"step_result": result.take()});
    }
    result["runner_result_replay"] = replay;
}

fn finish_performed_step(
    mut report: CookRecoveryReport,
    result: Result<(Value, i32)>,
) -> (CookRecoveryReport, i32) {
    match result {
        Ok((value, exit_code)) => {
            if exit_code != 0 {
                report.failure = performed_step_failure(&value).or_else(|| {
                    Some(serde_json::json!({
                        "code": "agent_task.recover_incomplete",
                        "message": format!("Recovery did not complete (status: {}). Inspect the persisted run before recovering again.", report.status),
                        "next_command": format!("homeboy agent-task status {}", report.run_id),
                    }))
                });
            }
            if report.preflight {
                report.admission = Some(value);
            } else {
                // Continuations and retries may start or adopt a successor. The
                // report describes that attempt, not the recovery's source.
                if let Some(run_id) = value
                    .get("latest_run_id")
                    .or_else(|| value.get("run_id"))
                    .or_else(|| value.pointer("/run/id"))
                    .or_else(|| value.pointer("/record/run_id"))
                    .and_then(Value::as_str)
                {
                    report.run_id = run_id.to_string();
                }
                if let Some(status) = value
                    .get("status")
                    .or_else(|| value.get("state"))
                    .or_else(|| value.pointer("/run/state"))
                    .or_else(|| value.pointer("/record/lifecycle/execution/state"))
                    .and_then(Value::as_str)
                {
                    report.status = status.to_string();
                }
                report.result = Some(value);
            }
            (report, exit_code)
        }
        Err(error) => {
            let code = if is_store_contention(&error) {
                STORE_BUSY_CODE
            } else {
                error.code.as_str()
            };
            report.failure = Some(serde_json::json!({
                "code": code,
                "message": error.message,
                "details": error.details,
                "retryable": error.retryable,
            }));
            (report, 1)
        }
    }
}

/// Preserve the concrete cause returned by retries as well as continuations.
/// Retry waits return a status-watch envelope, not a phase report.
fn performed_step_failure(value: &Value) -> Option<Value> {
    if let Some(failure) = blocked_phase_failure(value) {
        return Some(failure);
    }
    for pointer in [
        "/failure",
        "/terminal_summary/blocker",
        "/latest/blocker",
        "/blocker",
    ] {
        if let Some(failure) = value.pointer(pointer).filter(|failure| {
            failure["message"]
                .as_str()
                .is_some_and(|message| !message.trim().is_empty())
        }) {
            return Some(failure.clone());
        }
    }
    value["stop_reason"]
        .as_str()
        .filter(|reason| !reason.trim().is_empty())
        .map(|reason| {
            serde_json::json!({
                "code": "agent_task.recover_failed",
                "message": reason,
                "details": { "status": value["status"] },
            })
        })
}

/// A refused step reports its blocking phase deep in its payload. Lift that
/// phase's message as the recovery's declared cause, so the command summary
/// states why recovery stopped.
fn blocked_phase_failure(value: &Value) -> Option<Value> {
    let phase = value["phases"]
        .as_array()?
        .iter()
        .rev()
        .find(|phase| phase["status"] == "blocked")?;
    let message = phase["message"]
        .as_str()
        .filter(|message| !message.trim().is_empty())?;
    let name = phase["phase"].as_str().unwrap_or("admission");
    Some(serde_json::json!({
        "code": "agent_task.recover_blocked",
        "message": format!("recover blocked at `{name}`: {message}"),
        "details": { "phase": name, "reason": phase["reason"] },
    }))
}

/// Publication inputs select publish, except a title supplied on its own
/// for an ungated candidate that still needs continuation. Return that title
/// for the recipe; its policy is only checked when the candidate publishes.
fn validate_step_inputs<'a>(
    plan: &mut CookRecoveryPlan,
    overrides: &CookRecoveryOverrides,
    publish: &'a CookPublishRequest,
) -> Result<Option<&'a str>> {
    if publish.is_empty() {
        return Ok(None);
    }
    let refuse = |field: &str, message: String| {
        Err(Error::validation_invalid_argument(
            field,
            message,
            Some(plan.run_id.clone()),
            Some(vec![format!("homeboy agent-task recover {}", plan.run_id)]),
        ))
    };
    if !overrides.is_empty() {
        return refuse(
            "recovery-step",
            "publication inputs cannot be combined with continuation overrides".to_string(),
        );
    }
    let (field, selected) = ("publish", CookRecoveryStep::Publish);
    let record = agent_task_lifecycle::exact_record(&plan.run_id).ok();
    if record.as_ref().is_some_and(|record| {
        !agent_task_lifecycle::CookRunState::of(record)
            .allows(homeboy_control_plane_contract::ControlPlaneAction::Recover)
    }) {
        return refuse(
            field,
            format!(
                "the Cook is still in flight; watch it with `homeboy agent-task status {} --watch` instead",
                plan.run_id
            ),
        );
    }
    if matches!(plan.step, CookRecoveryStep::Continue { .. })
        && !publish.partial
        && publish.evidence.is_none()
        && publish.review_form.is_none()
        && publish.review_overrides.is_empty()
    {
        if let (Some(title), Some(record)) = (publish.title.as_deref(), record.as_ref()) {
            if record.candidate().is_some()
                && super::cook_promotion::persisted_promotion_from_record(&plan.run_id, record)?
                    .is_none()
            {
                return Ok(Some(title));
            }
        }
    }
    if plan.step == CookRecoveryStep::Reverify
        && publish.publish
        && publish.evidence.is_none()
        && !publish.verify_ci
        && !super::load_recipe_for_attempt(&plan.run_id, record.as_ref())?
            .is_some_and(|recipe| recipe.gate_policy["verify_ci"] == true)
    {
        let next = plan.next_action("homeboy", &plan.run_id).command;
        let mut error = Error::validation_invalid_argument(
            "publish",
            format!("skipping target re-verification requires --evidence or --verify-ci; otherwise run `{next}`"),
            Some(plan.run_id.clone()),
            Some(vec![next.clone()]),
        );
        error.details["next_command"] = Value::String(next);
        return Err(error);
    }
    if plan.step == CookRecoveryStep::Repair && publish.evidence.is_some() {
        if let Some(record) = &record {
            if super::cook_promotion::persisted_promotion_from_record(&plan.run_id, record)?
                .is_some_and(|promotion| promotion.infrastructure_only_blocking_gates())
            {
                plan.step = selected;
                return Ok(None);
            }
        }
    }
    match &plan.step {
        step if *step == selected => Ok(None),
        CookRecoveryStep::Repair => {
            let (command, guidance, suggestions) = {
                let (regate, external) = plan.regate_hint.actions(&plan.cook_id);
                let suggestions: Vec<_> = regate.into_iter().chain(std::iter::once(external)).collect();
                let guidance = suggestions.iter().map(|command| format!("`{command}`")).collect::<Vec<_>>().join(", or ");
                (suggestions[0].clone(), guidance, suggestions)
            };
            let mut error = Error::validation_invalid_argument(
                field,
                format!("the Cook's recovery step is `{}`; proceed with {guidance}", plan.step.action_name().unwrap_or("none")),
                Some(plan.run_id.clone()),
                Some(suggestions),
            );
            error.details["next_command"] = Value::from(command);
            Err(error)
        }
        CookRecoveryStep::RepairTarget => {
            let next = plan.next_action("homeboy", &plan.run_id).command;
            let mut error = Error::validation_invalid_argument(
                field,
                format!("the target rejected the replay; repair the retained candidate with `{next}` before publishing"),
                Some(plan.run_id.clone()),
                Some(vec![next.clone()]),
            );
            error.details["next_command"] = Value::String(next);
            Err(error)
        }
        CookRecoveryStep::Continue { .. }
        | CookRecoveryStep::Regate
        | CookRecoveryStep::Reverify
        | CookRecoveryStep::Blocked { .. }
        | CookRecoveryStep::None { .. } => {
            plan.step = selected;
            Ok(None)
        }
        other => refuse(
            field,
            format!(
                "the Cook's recovery step is `{}`; run `agent-task recover {}` without these inputs first",
                other.action_name().unwrap_or("none"),
                plan.run_id
            ),
        ),
    }
}

/// Overrides reserve a fresh provider attempt. Route overrides cannot be
/// preflighted, and steps that forbid a fresh attempt refuse all overrides.
fn validate_overrides(plan: &CookRecoveryPlan, route_preflight: bool) -> Result<()> {
    let refuse = |message: &str| {
        Err(Error::validation_invalid_argument(
            "recovery-override",
            message.to_string(),
            Some(plan.run_id.clone()),
            Some(vec![format!("homeboy agent-task recover {}", plan.run_id)]),
        ))
    };
    if route_preflight {
        return refuse("provider-route overrides cannot be combined with --preflight");
    }
    match &plan.step {
        CookRecoveryStep::ReplayRunnerResult { .. } => refuse("runner result replay reserves no provider attempt to override"),
        CookRecoveryStep::Regate | CookRecoveryStep::Reverify => refuse("regate reserves no provider attempt to override"),
        CookRecoveryStep::Repair | CookRecoveryStep::RepairTarget => refuse("gate repair uses the recorded provider route"),
        CookRecoveryStep::Reconcile => refuse(
            "a promotion claim is still held; run `agent-task recover` without overrides to reconcile it first",
        ),
        CookRecoveryStep::Adopt { .. } => refuse(
            "the recovery step adopts the worktree's committed candidate; it reserves no provider attempt to override",
        ),
        CookRecoveryStep::Retry { replaces_checkpoint: true } => refuse(
            "the recovery step forks a replacement attempt that preserves the checkpoint; it accepts no overrides",
        ),
        CookRecoveryStep::FeedbackHandoff { .. } => refuse("the Cook's attempt budget is spent"),
        CookRecoveryStep::Relaunch => refuse(
            "the recovery step relaunches the Cook from its recorded admission inputs; it accepts no overrides",
        ),
        _ => Ok(()),
    }
}

/// The previous `recover` performed `step` from this attempt and status and
/// left both unchanged (#17650). The marker lives beside the Cook recipe; the
/// planner reports [`CookRecoveryStep::Blocked`] while it still matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CookRecoveryNoProgress {
    pub run_id: String,
    pub status: String,
    pub step: String,
    pub blocker: String,
    /// The environment the step ran in, from [`recovery_environment`].
    #[serde(default)]
    pub environment: String,
    /// Set when recovery reproduced the identical deterministic blocker on
    /// the identical candidate, whatever step it took (#19788).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The attempts whose recovery reproduced that blocker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<String>,
    /// The command that changes the Cook's input, when the step that made no
    /// progress named one (#20316).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
}

/// Failure code of a `recover` refused because recovery reproduced the
/// identical deterministic blocker on the identical candidate (#19788).
pub const RECOVERY_NO_PROGRESS_CODE: &str = "agent_task.recovery_no_progress";

const BLOCKER_LEDGER: &str = "recover-blocker-ledger.json";

/// The deterministic blocker an attempt stopped on: its first failed gate's
/// code, gate and normalized message, bound to the candidate and base it
/// judged. `evidence` identifies the gate run that reported it, so a fresh
/// gate run reporting the same blocker is told apart from the same report.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecoveryBlocker {
    fingerprint: String,
    message: String,
    evidence: String,
}

fn recovery_blocker(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Option<RecoveryBlocker> {
    use sha2::{Digest, Sha256};
    if let Some(blocker) =
        recorded_delivery_blocker(record).filter(|blocker| blocker.recovery_step().is_some())
    {
        let candidate = crate::agent_task_feedback::candidate_sha(record).or_else(|| {
            record
                .candidate()
                .map(|candidate| candidate.candidate_sha.clone())
        });
        let tip = blocker.target_move.as_ref().map(|verdict| &verdict.tip);
        let identity = serde_json::json!([
            blocker.code,
            blocker.cause,
            blocker.paths,
            tip,
            candidate,
            normalize_blocker_message(&blocker.message)
        ]);
        return Some(RecoveryBlocker {
            fingerprint: super::cook_feedback::digest(&identity.to_string()),
            evidence: super::cook_feedback::digest(&record.run_id),
            message: blocker.message,
        });
    }
    let promotion = super::recorded_promotion_report(record.cook_delivery())
        .ok()
        .flatten()?;
    let diagnostic = super::cook_promotion::gate_failure_diagnostic(&promotion, &record.run_id)?;
    let candidate = promotion
        .pointer("/candidate/candidate_sha")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            record
                .candidate()
                .map(|candidate| candidate.candidate_sha.clone())
        })?;
    let base = promotion
        .pointer("/candidate/base_sha")
        .or_else(|| promotion.pointer("/verified_base/sha"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let message = diagnostic["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let gate = diagnostic
        .pointer("/details/gate")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let code = diagnostic["class"].as_str().unwrap_or_default();
    let digest = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
    Some(RecoveryBlocker {
        fingerprint: digest(&format!(
            "{code}\n{gate}\n{}\n{candidate}\n{base}",
            normalize_blocker_message(&message)
        )),
        message,
        evidence: digest(&format!("{}\n{promotion}", record.run_id)),
    })
}

/// Blocker text without the run-specific numbers (durations, line counts,
/// timestamps) and whitespace that differ between identical failures.
fn normalize_blocker_message(message: &str) -> String {
    let mut normalized = String::with_capacity(message.len());
    let mut in_digits = false;
    for ch in message.chars() {
        if ch.is_ascii_digit() {
            if !in_digits {
                normalized.push('#');
            }
            in_digits = true;
            continue;
        }
        in_digits = false;
        normalized.push(ch);
    }
    normalized
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The blocker each recovery step started from (#19788).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecoveryBlockerLedger {
    fingerprint: String,
    /// The gate run the latest step started from.
    evidence: String,
    /// Controller build; an upgraded controller tries again.
    controller: String,
    steps: Vec<String>,
    attempts: Vec<String>,
}

fn controller_build() -> String {
    homeboy_core::build_identity::current().display.to_string()
}

/// Record the blocker a recovery step is about to act on. A step from the
/// same blocker extends the ledger; any other state replaces or clears it.
fn note_recovery_attempt(cook_id: &str, run_id: &str, step: &CookRecoveryStep) {
    let Ok(store) = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() else {
        return;
    };
    let path = store.cook_dir(cook_id).join(BLOCKER_LEDGER);
    let Some(blocker) = agent_task_lifecycle::exact_record(run_id)
        .ok()
        .as_ref()
        .and_then(recovery_blocker)
    else {
        let _ = std::fs::remove_file(path);
        return;
    };
    let controller = controller_build();
    let step = step.action_name().unwrap_or("recover").to_string();
    let ledger = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RecoveryBlockerLedger>(&bytes).ok())
        .filter(|ledger| {
            ledger.fingerprint == blocker.fingerprint && ledger.controller == controller
        })
        .map(|mut ledger| {
            ledger.evidence = blocker.evidence.clone();
            ledger.steps.push(step.clone());
            if !ledger.attempts.iter().any(|attempt| attempt == run_id) {
                ledger.attempts.push(run_id.to_string());
            }
            ledger
        })
        .unwrap_or_else(|| RecoveryBlockerLedger {
            fingerprint: blocker.fingerprint.clone(),
            evidence: blocker.evidence.clone(),
            controller,
            steps: vec![step],
            attempts: vec![run_id.to_string()],
        });
    if let (Some(parent), Ok(bytes)) = (path.parent(), serde_json::to_vec_pretty(&ledger)) {
        let staged = path.with_extension("json.tmp");
        let _ = std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::write(&staged, bytes))
            .and_then(|()| std::fs::rename(&staged, &path));
    }
}

/// The previous recovery started from the blocker `record` reports now, and a
/// fresh gate run on the same candidate reproduced it (#19788).
fn reproduced_blocker(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<CookRecoveryNoProgress> {
    let path = lifecycle_store.cook_dir(cook_id).join(BLOCKER_LEDGER);
    let ledger: RecoveryBlockerLedger = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let blocker = recovery_blocker(record)?;
    if ledger.fingerprint != blocker.fingerprint
        || ledger.evidence == blocker.evidence
        || ledger.controller != controller_build()
    {
        return None;
    }
    let mut attempts = ledger.attempts;
    if !attempts.contains(&record.run_id) {
        attempts.push(record.run_id.clone());
    }
    Some(CookRecoveryNoProgress {
        run_id: record.run_id.clone(),
        status: agent_task_lifecycle::CookRunState::of(record)
            .status
            .to_string(),
        step: ledger.steps.last().cloned().unwrap_or_default(),
        blocker: blocker.message,
        environment: String::new(),
        fingerprint: Some(blocker.fingerprint),
        attempts,
        next_command: Some(format!(
            "homeboy agent-task diagnose {}",
            homeboy_core::error::posix_quote_arg(&record.run_id)
        )),
    })
}

/// The execution environment a recovery step depends on beyond the Cook's own
/// durable state: this controller's build and each runner session it holds
/// (the runner's build and when it connected). Upgrading the controller, or
/// refreshing or reconnecting a runner, changes it, so a step blocked by the
/// old environment is performed again without `--replace` (#17873).
fn recovery_environment() -> String {
    let mut facts = vec![format!(
        "controller {}",
        homeboy_core::build_identity::current().display
    )];
    let sessions = homeboy_core::paths::runner_sessions_dir()
        .ok()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|runner| std::fs::read_dir(runner.path()).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("controller-") && name.ends_with(".json"))
        });
    let mut runners: Vec<String> = sessions
        .filter_map(|path| {
            let session: Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            Some(format!(
                "{} {} connected {}",
                session["runner_id"].as_str()?,
                session["homeboy_build_identity"]
                    .as_str()
                    .unwrap_or("unknown build"),
                session["connected_at"].as_str().unwrap_or("unknown"),
            ))
        })
        .collect();
    runners.sort();
    facts.extend(runners);
    facts.join("; ")
}

const NO_PROGRESS_MARKER: &str = "recover-no-progress.json";

/// The no-progress marker of `cook_id` when it still describes `record`.
pub(crate) fn matching_no_progress(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
) -> Option<CookRecoveryNoProgress> {
    let record = record?;
    let path = lifecycle_store.cook_dir(cook_id).join(NO_PROGRESS_MARKER);
    let marker = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<CookRecoveryNoProgress>(&bytes).ok());
    marker
        .filter(|marker| {
            marker.run_id == record.run_id
                && agent_task_lifecycle::CookRunState::of(record)
                    .status
                    .to_string()
                    == marker.status
                && marker.environment == recovery_environment()
        })
        .or_else(|| reproduced_blocker(lifecycle_store, cook_id, record))
}

fn no_progress_path(id: &str) -> Option<std::path::PathBuf> {
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok()?;
    let key = resolve_cook_key(id, &[]).ok()?;
    let recipe = super::load_recipe(&key)
        .ok()
        .or_else(|| super::load_recipe_for_attempt(&key, None).ok().flatten())?;
    Some(store.cook_dir(&recipe.cook_id).join(NO_PROGRESS_MARKER))
}

fn clear_no_progress_for(id: &str) {
    if let Some(path) = no_progress_path(id) {
        let _ = std::fs::remove_file(path.with_file_name(BLOCKER_LEDGER));
        let _ = std::fs::remove_file(path);
    }
}

/// Contention is transient, not evidence that the step cannot progress; nor
/// is a client that was signalled or outlived its admission bound before its
/// gates ran (#18042); nor is an action that lost its own control-plane
/// effect lease before recording its result (#19556); nor is a failure its
/// producer declared retryable, such as gates whose runner never ran them.
pub(super) fn is_transient_recovery_failure(failure: &Value) -> bool {
    failure["code"] == STORE_BUSY_CODE
        || failure["retryable"] == true
        || failure["details"]["foreground_wait"].is_object()
        || failure["message"]
            .as_str()
            .is_some_and(homeboy_core::observation::is_control_plane_lease_conflict_message)
}

/// Compare the Cook's plan after a performed step with the plan it was
/// performed from. An unchanged attempt, status and step is no progress, and
/// is recorded so the planner blocks the repeat; anything else clears it.
fn record_recovery_progress(
    id: &str,
    (run_id, status, step): (String, String, CookRecoveryStep),
    report: &CookRecoveryReport,
) {
    if report
        .failure
        .as_ref()
        .is_some_and(is_transient_recovery_failure)
    {
        return;
    }
    let Some(path) = no_progress_path(id) else {
        return;
    };
    let Some(action) = step.action_name() else {
        return;
    };
    let after = plan_cook_recovery(id).ok();
    let repeated = after.as_ref().is_some_and(|after| {
        after.run_id == run_id && after.status == status && after.step.action_name() == Some(action)
    });
    if !repeated {
        let _ = std::fs::remove_file(path);
        return;
    }
    let blocker = report
        .failure
        .as_ref()
        .and_then(|failure| failure["message"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "`{action}` returned `{}` and left the Cook at `{status}`",
                report.status
            )
        });
    let marker = CookRecoveryNoProgress {
        run_id,
        status,
        step: action.to_string(),
        blocker,
        environment: recovery_environment(),
        fingerprint: None,
        attempts: Vec::new(),
        next_command: None,
    };
    write_marker_file(&path, &marker);
}

fn write_marker_file(path: &std::path::Path, marker: &CookRecoveryNoProgress) {
    if let (Some(parent), Ok(bytes)) = (path.parent(), serde_json::to_vec_pretty(marker)) {
        let staged = path.with_extension("json.tmp");
        let _ = std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::write(&staged, bytes))
            .and_then(|()| std::fs::rename(&staged, path));
    }
}

/// Record `marker` as the no-progress marker of `cook_id`.
fn write_no_progress_marker(cook_id: &str, marker: &CookRecoveryNoProgress) {
    if let Ok(store) = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() {
        write_marker_file(&store.cook_dir(cook_id).join(NO_PROGRESS_MARKER), marker);
    }
}

/// New operator feedback is new input: a step that made no progress before it
/// may make progress now, so its no-progress marker no longer applies.
pub(super) fn clear_no_progress_marker(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) {
    let _ = std::fs::remove_file(lifecycle_store.cook_dir(cook_id).join(NO_PROGRESS_MARKER));
}

/// Error code of the typed `store_busy` outcome of a bounded recovery or retry.
pub const STORE_BUSY_CODE: &str = "observation_store.busy";
const STORE_CONTENTION_ATTEMPTS: u32 = 5;
const STORE_CONTENTION_BASE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether `error` is observation-store lock contention: the typed busy
/// error, or a SQLite write whose contention budget ran out.
pub fn is_store_contention(error: &Error) -> bool {
    error.code == homeboy_core::ErrorCode::ObservationStoreBusy
        || is_store_contention_message(&error.message)
}

/// Whether a recorded failure message reports observation-store lock contention.
pub fn is_store_contention_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("database is locked")
        || message.contains("database is busy")
        || message.contains("writer contention budget exhausted")
}

/// Run `attempt` until `busy` no longer reports contention, sleeping with
/// exponential backoff between a bounded number of attempts. Contention that
/// outlasts the budget is returned as the typed `observation_store.busy`.
pub fn with_store_contention_backoff<T>(
    operation: &str,
    busy: impl Fn(&Result<T>) -> bool,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    let started = std::time::Instant::now();
    let mut backoff = STORE_CONTENTION_BASE_BACKOFF;
    let mut attempts = 1;
    loop {
        let outcome = attempt();
        if attempts >= STORE_CONTENTION_ATTEMPTS || !busy(&outcome) {
            return match outcome {
                Err(error) if is_store_contention(&error) => {
                    let path = error.details["path"]
                        .as_str()
                        .unwrap_or("observation store")
                        .to_string();
                    Err(Error::observation_store_busy(
                        path,
                        operation,
                        started.elapsed().as_millis() as u64,
                    )
                    .with_hint(format!(
                        "`{operation}` gave up after {attempts} attempts behind another observation-store writer: {}",
                        error.message
                    )))
                }
                outcome => outcome,
            };
        }
        std::thread::sleep(backoff);
        backoff = backoff.saturating_mul(2);
        attempts += 1;
    }
}

/// A batch-child run is recorded with the Cook it belongs to; every other
/// identifier already names a Cook or one of its attempts.
/// `read` holds the lifecycle records the caller already read; the
/// resolution reads only the records it needs that are not among them.
fn resolve_cook_key(
    id: &str,
    read: &[&agent_task_lifecycle::AgentTaskRunRecord],
) -> Result<String> {
    let recipes = super::cook_recipe::CookRecipeStore::from_current_data_root()?;
    if recipes.load_recipe(id).is_ok() {
        return Ok(id.to_string());
    }
    let lifecycle_store = recipes.lifecycle_store();
    let id_record = super::cook_recipe::read_once(&lifecycle_store, read, id);
    if recipes
        .load_recipe_for_attempt(id, id_record.as_ref())?
        .is_some()
    {
        return Ok(id.to_string());
    }
    let resolved = agent_task_lifecycle::resolve_cook_reader_run_id_in_store(&lifecycle_store, id)?;
    let resolved_record = if resolved == id {
        id_record
    } else {
        agent_task_lifecycle::exact_record(&resolved).ok()
    };
    if let Some(recipe) = recipes.load_recipe_for_attempt(&resolved, resolved_record.as_ref())? {
        return Ok(recipe.cook_id);
    }
    resolved_record
        .as_ref()
        .and_then(|record| record.cook_id().map(str::to_string))
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "id",
                "no durable Cook, Cook attempt or batch-child run has this ID",
                Some(id.to_string()),
                None,
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #20304: a publication re-verification whose gate never executed fails
    /// the publish step with the gate's cause and recovery command, never the
    /// generic red-gate refusal, and stays retryable.
    #[test]
    fn blocked_publication_reverification_names_its_cause_and_recovery_state() {
        use homeboy_core::gate::{HomeboyGateKind, HomeboyGateResult, HomeboyGateStatus};
        let cause =
            "Lab gate did not execute: [runner.lab_transport_failure] stage admission; retryable";
        let blocked = vec![HomeboyGateResult::new(
            "gate-1",
            "1-verify-0924c888.txt",
            HomeboyGateKind::Command,
            HomeboyGateStatus::Blocked,
        )
        .summary(format!(
            "{cause}; {}",
            crate::agent_task_gate::NON_EXECUTION_NEXT_STEP
        ))];
        let target = crate::agent_task_finalization::PublicationTarget {
            kind: crate::agent_task_finalization::PublicationTargetKind::BaseBranch,
            branch: "main".to_string(),
            live_sha: Some("moved-tip".to_string()),
            behind_by: Some(1),
            ahead: Some(0),
        };
        let error = crate::agent_task_finalization::TargetMove::Unverifiable { blocked }
            .refusal(&target, "candidate", "run-1")
            .expect("a gate that never executed refuses publication");
        let (report, exit_code) =
            finish_performed_step(no_step_report("durable_failure", "publish"), Err(error));
        let failure = report.failure.as_ref().unwrap();
        assert_eq!(exit_code, 1);
        assert!(is_transient_recovery_failure(failure));
        let message = failure["message"].as_str().unwrap();
        assert!(message.contains(cause), "{message}");
        assert!(
            !message.contains("finalization requires green gates"),
            "{message}"
        );
        assert!(message.contains("--regate"), "{message}");
        assert_eq!(
            failure["details"]["target_move"]["cause"],
            "target_move.unverifiable"
        );
        assert_eq!(failure["details"]["blocked_gates"][0]["reason"], cause);
        assert_eq!(
            failure["details"]["next_command"],
            "homeboy agent-task recover run-1 --regate"
        );
    }

    /// #20304: publishing a gate-green candidate re-verifies it on a moved
    /// target, so recover takes over a stalled continuation first.
    #[test]
    fn publish_takes_over_a_stalled_continuation_before_regating() {
        assert!(takes_over_stalled_continuation(&CookRecoveryStep::Publish));
        assert!(takes_over_stalled_continuation(
            &CookRecoveryStep::Continue { rearm: false }
        ));
        assert!(!takes_over_stalled_continuation(
            &CookRecoveryStep::Continue { rearm: true }
        ));
        assert!(!takes_over_stalled_continuation(&CookRecoveryStep::Repair));
    }

    #[test]
    fn gates_a_runner_never_executed_leave_recovery_free_to_retry() {
        use homeboy_core::gate::{HomeboyGateKind, HomeboyGateResult, HomeboyGateStatus};
        let gates = |status| {
            vec![
                HomeboyGateResult::new("gate-1", "gate-1", HomeboyGateKind::Command, status),
                HomeboyGateResult::new(
                    "gate-2",
                    "gate-2",
                    HomeboyGateKind::Command,
                    HomeboyGateStatus::Passed,
                ),
            ]
        };
        for (status, transient) in [
            (HomeboyGateStatus::Blocked, true),
            (HomeboyGateStatus::Failed, false),
        ] {
            let error = crate::agent_task_finalization::validate_finalization_gates(&gates(status))
                .expect_err("a red gate refuses finalization");
            let (report, _) =
                finish_performed_step(no_step_report("durable_failure", "publish"), Err(error));
            assert_eq!(
                is_transient_recovery_failure(report.failure.as_ref().unwrap()),
                transient,
                "{status:?}"
            );
        }
    }

    fn step<'a>(
        status: &str,
        configure: impl FnOnce(&mut CookRecoveryInputs<'a>),
    ) -> CookRecoveryStep {
        let mut inputs = CookRecoveryInputs {
            run_state: Some(agent_task_lifecycle::CookRunState::settled_as_for_test(
                status,
            )),
            recovery_legal: true,
            ..Default::default()
        };
        configure(&mut inputs);
        cook_recovery_step(&inputs)
    }

    #[test]
    fn regate_environment_advice_uses_consecutive_recorded_failures() {
        use serde_json::json;
        let report = |classification: &str, message: &str, regate: bool| {
            json!({
                "source": {"run_id": if regate { "fresh" } else { "original" }},
                "provenance": {"regate_gate_run": regate.then(|| json!({"recorded_at": "later"}))},
                "deterministic_gates": [{
                    "status": "failed",
                    "duration_ms": if regate { 800 } else { 200 },
                    "failure_evidence": {
                        "classification": classification,
                        "summary": message,
                        "agent_feedback": if regate { "Install the missing extension on Lab." } else { "Original advice." }
                    }
                }]
            })
        };
        let first = report("environment", "Extension not installed", false);
        let regate = report("environment", "Extension not installed", true);
        let changed = report("environment", "Dependency unavailable", true);
        let different_classification = report("candidate_code", "Extension not installed", false);
        for (history, expects_repair) in [
            (vec![&first], false),
            (vec![&first, &regate], true),
            (vec![&first, &changed], false),
            (vec![&different_classification, &regate], false),
            (vec![&first, &changed, &regate], false),
            (vec![&first, &first], false),
        ] {
            let mut record = agent_task_lifecycle::AgentTaskRunRecord::new_queued(
                "attempt",
                "plan",
                "plan.json",
                "now",
            );
            record.set_cook_delivery_for_test(json!({"artifacts": {
                "promotion": history.last(), "promotions": history,
            }}));
            let recovery = step("blocked_environment", |inputs| {
                inputs.run_id = "attempt";
                inputs.record = Some(&record);
                inputs.regate_ready = true;
            });
            if expects_repair {
                let action = recovery.next_action("homeboy --runner lab-a", "cook");
                assert_eq!(action.label, "Repair the gate environment first: Extension not installed\nInstall the missing extension on Lab.");
                assert_eq!(
                    action.command,
                    "homeboy --runner lab-a agent-task recover cook --regate"
                );
                assert!(recovery.is_none());
            } else {
                assert_eq!(recovery, CookRecoveryStep::Regate);
            }
        }
    }

    #[test]
    fn recorded_delivery_blocker_plans_a_bounded_recovery() {
        use super::super::CookDeliveryBlockerCode as Code;
        for (code, cause, green, expected) in [
            (
                Code::BaseConflict,
                "agent_task.candidate_replay_conflict",
                false,
                CookRecoveryStep::RepairTarget,
            ),
            (
                Code::Gate(GateVerdict::GateFailed),
                "target_move.red",
                true,
                CookRecoveryStep::RepairTarget,
            ),
            (
                Code::Gate(GateVerdict::GateEnvironmentUnavailable),
                "target_move.unverifiable",
                true,
                CookRecoveryStep::Reverify,
            ),
        ] {
            let blocker = super::super::CookDeliveryBlocker {
                code,
                cause: Some(cause.into()),
                message: cause.into(),
                paths: vec![],
                evidence: super::super::cook_delivery::RECORDED_BLOCKER_EVIDENCE.into(),
                next_action: None,
                output: None,
                target_move: None,
            };
            let previous = CookRecoveryNoProgress {
                run_id: "run-2".into(),
                status: code.cook_status().as_str().into(),
                step: expected.action_name().unwrap().into(),
                blocker: cause.into(),
                environment: String::new(),
                fingerprint: Some("same-verdict".into()),
                attempts: vec!["run-1".into(), "run-2".into()],
                next_command: Some("homeboy agent-task diagnose run-2".into()),
            };
            let mut inputs = CookRecoveryInputs {
                run_state: Some(agent_task_lifecycle::CookRunState::settled_as_for_test(
                    &previous.status,
                )),
                run_id: &previous.run_id,
                recovery_legal: true,
                verified_unpublished: green,
                delivery_blocker: Some(&blocker),
                ..Default::default()
            };
            assert_eq!(cook_recovery_step(&inputs), expected, "{cause}");
            inputs.no_progress = Some(&previous);
            if expected == CookRecoveryStep::Reverify {
                assert_eq!(cook_recovery_step(&inputs), expected, "{cause}");
                continue;
            }
            assert!(
                matches!(
                    cook_recovery_step(&inputs),
                    CookRecoveryStep::Blocked {
                        next_command: Some(_),
                        ..
                    }
                ),
                "{cause}"
            );
        }
    }

    #[test]
    fn pending_feedback_revises_a_gate_failed_candidate() {
        for (pending, admitted, expected) in [
            (true, true, CookRecoveryStep::Retry { replaces_checkpoint: false }),
            (false, true, CookRecoveryStep::Regate),
            (
                true,
                false,
                CookRecoveryStep::none(
                    "Pending operator feedback requires a revision, but retry admission refused this attempt: budget exhausted.",
                ),
            ),
        ] {
            assert_eq!(
                step("gate_failed", |inputs| {
                    inputs.pending_operator_feedback = pending;
                    inputs.retry_admitted = admitted;
                    inputs.retry_refusal = (!admitted).then_some("budget exhausted");
                    inputs.continuation_refusal = (!admitted).then_some("no candidate");
                    inputs.applied_gate_failure = true;
                    inputs.regate_ready = true;
                }),
                expected,
                "pending={pending}, admitted={admitted}"
            );
        }
    }

    #[test]
    fn pending_feedback_retries_a_timed_out_attempt_without_a_raised_budget() {
        let timeout_stop = "Provider timed out; retry with a higher --timeout-ms";
        for (pending, admitted, expected) in [
            (true, true, CookRecoveryStep::Retry { replaces_checkpoint: false }),
            (
                true,
                false,
                CookRecoveryStep::none(
                    "Pending operator feedback requires a revision, but retry admission refused this attempt: budget exhausted.",
                ),
            ),
            (false, true, CookRecoveryStep::none(timeout_stop)),
        ] {
            assert_eq!(
                step("failed", |inputs| {
                    inputs.provider_timeout_retry = Some(timeout_stop);
                    inputs.candidate_missing = true;
                    inputs.continuation_refusal = Some("no immutable candidate");
                    inputs.pending_operator_feedback = pending;
                    inputs.retry_admitted = admitted;
                    inputs.retry_refusal = (!admitted).then_some("budget exhausted");
                }),
                expected,
                "pending={pending}, admitted={admitted}"
            );
        }
    }

    #[test]
    fn failed_terminal_continuation_rearms_instead_of_retrying_provider() {
        for status in ["failed", "pre_execution_failure"] {
            assert_eq!(
                step(status, |inputs| {
                    inputs.continuation_rearm_required = true;
                    inputs.retry_refusal = Some("provider already succeeded");
                }),
                CookRecoveryStep::Continue { rearm: true }
            );
        }
    }

    #[test]
    fn refused_continuation_retries_only_without_a_provider_outcome() {
        for (missing, admitted, expected) in [
            (true, true, CookRecoveryStep::Retry { replaces_checkpoint: false }),
            (true, false, CookRecoveryStep::none(
                "candidate admission refused; retry admission refused this attempt: retry budget exhausted. Inspect it with `homeboy agent-task diagnose attempt`.",
            )),
            (false, true, CookRecoveryStep::none(
                "Continuation cannot admit this attempt's candidate: candidate admission refused. Inspect it with `homeboy agent-task diagnose attempt`.",
            )),
        ] {
            assert_eq!(step("failed", |inputs| {
                inputs.run_id = "attempt";
                inputs.provider_outcome_missing = missing;
                inputs.retry_admitted = admitted;
                inputs.retry_refusal = (!admitted).then_some("retry budget exhausted");
                inputs.continuation_refusal = Some("candidate admission refused");
            }), expected);
        }
    }

    #[test]
    fn an_incomplete_attempt_without_a_candidate_is_never_offered_partial_publication() {
        for status in ["failed", "no_candidate"] {
            for admitted in [true, false] {
                let decided = step(status, |inputs| {
                    inputs.run_id = "attempt";
                    inputs.agent_incomplete_reason = Some("no files changed");
                    inputs.candidate_missing = true;
                    inputs.continuation_refusal = Some("no immutable candidate");
                    inputs.retry_admitted = admitted;
                    inputs.retry_refusal = (!admitted).then_some("attempt budget exhausted");
                });
                if admitted {
                    assert_eq!(
                        decided,
                        CookRecoveryStep::Retry {
                            replaces_checkpoint: false
                        }
                    );
                } else {
                    assert!(matches!(&decided, CookRecoveryStep::None { reason }
                        if reason.contains("attempt budget exhausted")));
                    assert_eq!(
                        decided.next_action("homeboy", "attempt").command,
                        "homeboy agent-task status attempt"
                    );
                }
            }
        }
    }

    #[test]
    fn an_incomplete_attempt_with_a_candidate_still_offers_partial_publication() {
        let reason = "the PR could not be opened";
        let decided = step("candidate_recoverable", |inputs| {
            inputs.run_id = "cook-attempt-1";
            inputs.agent_incomplete_reason = Some(reason);
        });
        assert_eq!(
            decided.next_action("homeboy", "cook-attempt-1").command,
            incomplete_review_recovery_command("cook-attempt-1")
        );
        let (report, exit) = finish_without_step(CookRecoveryReport {
            schema: COOK_RECOVERY_SCHEMA,
            cook_id: "cook".into(),
            run_id: "cook-attempt-1".into(),
            status: "candidate_recoverable".into(),
            step: decided.clone(),
            preflight: false,
            overrides: None,
            regate: None,
            gate_placement: None,
            component_gate_summary: None,
            admission: None,
            result: None,
            failure: None,
        });
        assert_eq!(exit, 1);
        let failure = report.failure.unwrap();
        assert!(failure["message"]
            .as_str()
            .unwrap()
            .contains(&incomplete_review_recovery_command("cook-attempt-1")));
        let CookRecoveryStep::None { reason: message } = decided else {
            panic!(
                "an agent-declared incomplete candidate must not advertise continuation: {decided:?}"
            );
        };
        assert!(message.contains(reason), "{message}");
        assert!(
            message.contains(&incomplete_review_recovery_command("cook-attempt-1")),
            "{message}"
        );
        assert_eq!(
            step("candidate_recoverable", |_| {}),
            CookRecoveryStep::Continue { rearm: false },
            "other recoverable candidates still continue"
        );
        // Every continuation re-reads the verdict; steps that replace the
        // gates or start a fresh attempt do not.
        for (status, configure, expected) in [
            (
                "gate_environment_unavailable",
                (|i: &mut CookRecoveryInputs| i.continuation_rearm_required = true)
                    as fn(&mut CookRecoveryInputs),
                None,
            ),
            ("succeeded", |i| i.continuation_rearm_required = true, None),
            (
                "gate_failed",
                |i| i.applied_gate_failure = true,
                Some(CookRecoveryStep::Regate),
            ),
            (
                "pre_execution_failure",
                |i| i.retry_admitted = true,
                Some(CookRecoveryStep::Retry {
                    replaces_checkpoint: false,
                }),
            ),
        ] {
            let decided = step(status, |inputs| {
                inputs.agent_incomplete_reason = Some(reason);
                configure(inputs);
            });
            match expected {
                Some(expected) => assert_eq!(decided, expected, "{status}"),
                None => assert!(decided.is_none(), "{status}: {decided:?}"),
            }
        }
    }

    #[test]
    fn incomplete_candidate_without_passing_gates_offers_regate() {
        // Unjudged or failed gates on a recoverable candidate: regate first,
        // even though the agent's review form declares the task incomplete.
        assert_eq!(
            step("candidate_recoverable", |inputs| {
                inputs.agent_incomplete_reason = Some("gates never ran");
                inputs.applied_gate_failure = true;
            }),
            CookRecoveryStep::Regate
        );
        // Once the gates pass, the incomplete verdict still stops publication.
        assert!(step("candidate_recoverable", |inputs| {
            inputs.agent_incomplete_reason = Some("gates never ran");
            inputs.verified_unpublished = true;
        })
        .is_none());
        let replacement = CookRegateInputs {
            gates: Some(crate::agent_task_gate::VerifyGateOptions {
                verify: vec!["test -f fixed.txt".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let executed = replacement.apply(crate::agent_task_gate::VerifyGateOptions {
            verify: vec!["cargo test missing".into()],
            gate_timeout_seconds: 42,
            gate_no_progress_timeout_seconds: 7,
            ..Default::default()
        });
        assert_eq!(executed.verify, vec!["test -f fixed.txt".to_string()]);
        assert_eq!(executed.gate_timeout_seconds, 42, "recorded timeout kept");
        assert_eq!(executed.gate_no_progress_timeout_seconds, 7);
        assert!(replacement.authorization().contains("`test -f fixed.txt`"));
        // Budget overrides replace the recorded limits and are named as
        // operator authority in the recorded evidence.
        let budgets = CookRegateInputs {
            gate_timeout_seconds: Some(1800),
            gate_no_progress_timeout_seconds: Some(0),
            ..Default::default()
        };
        let executed = budgets.apply(crate::agent_task_gate::VerifyGateOptions {
            gate_timeout_seconds: 42,
            gate_no_progress_timeout_seconds: 7,
            ..Default::default()
        });
        assert_eq!(executed.gate_timeout_seconds, 1800);
        assert_eq!(executed.gate_no_progress_timeout_seconds, 0);
        let authorization = budgets.authorization();
        assert!(
            authorization.contains("operator-authorized gate timeout 1800s"),
            "{authorization}"
        );
        assert!(
            authorization.contains("no-progress limit disabled"),
            "{authorization}"
        );
    }

    #[test]
    fn regate_public_replacement_preserves_only_generated_lint() {
        use crate::agent_task_gate::{
            AgentTaskGateInputSource, AgentTaskGateRevealPolicy, AgentTaskGateVisibility,
            VerifyGateOptions,
        };
        use sha2::{Digest, Sha256};

        let lint = "homeboy review lint fixture --changed-since __HOMEBOY_COOK_BASE_SHA__";
        let old_test = "cargo test old";
        let new_test = "cargo test new";
        let scripted_lint = "homeboy lint fixture && cargo test new";
        let label = "changed-component lint (fixture)";
        let source = |program: &str, kind: &str, label: Option<&str>| AgentTaskGateInputSource {
            label: label.map(str::to_owned),
            visibility: AgentTaskGateVisibility::Visible,
            source_kind: kind.into(),
            path: None,
            sha256: format!("sha256:{:x}", Sha256::digest(program.as_bytes())),
            size_bytes: program.len() as u64,
            redaction_policy: AgentTaskGateRevealPolicy::FullEvidence,
        };
        let generated_test = source(
            old_test,
            "extension-inferred",
            Some("changed-component tests (fixture)"),
        );
        let generated = source(lint, "homeboy-injected", Some(label));
        let operator = source(lint, "inline", Some(label));

        for (case, old_lint, replacement, opt_out, keep_generated) in [
            ("generated lint", Some(&generated), new_test, false, true),
            ("opt out", Some(&generated), new_test, true, false),
            (
                "replacement runs lint",
                Some(&generated),
                scripted_lint,
                false,
                false,
            ),
            ("no generated lint", None, new_test, false, false),
            ("operator lint", Some(&operator), new_test, false, false),
        ] {
            let mut recorded = VerifyGateOptions {
                verify: vec![old_test.into()],
                input_sources: vec![generated_test.clone()],
                ..Default::default()
            };
            if let Some(old_lint) = old_lint {
                recorded.verify.insert(0, lint.into());
                recorded.input_sources.insert(0, old_lint.clone());
            }
            let replacement_source = source(replacement, "inline", None);
            let executed = CookRegateInputs {
                no_component_lint_gate: opt_out,
                no_component_test_gate: opt_out,
                gates: Some(VerifyGateOptions {
                    verify: vec![replacement.into()],
                    input_sources: vec![replacement_source.clone()],
                    ..Default::default()
                }),
                ..Default::default()
            }
            .apply(recorded);
            let summary = replacement_component_gate_summary(&executed);
            assert!(summary.contains("--no-component-lint-gate"), "{summary}");
            assert!(summary.contains("--no-component-test-gate"), "{summary}");
            assert_eq!(summary.contains(label), keep_generated, "{summary}");
            assert!(
                !summary.contains("changed-component tests (fixture)"),
                "{summary}"
            );
            if keep_generated {
                assert_eq!(executed.verify, [lint, replacement], "{case}");
                assert_eq!(
                    executed.input_sources,
                    [generated.clone(), replacement_source],
                    "{case}"
                );
            } else {
                assert_eq!(executed.verify, [replacement], "{case}");
                assert_eq!(executed.input_sources, [replacement_source], "{case}");
            }
        }
    }

    /// #20317: a regate runs a plain lint gate in the Cook-base form admission
    /// resolves, both from a recorded policy that predates admission scoping
    /// and from a `--regate --verify` replacement. Scoped gates are untouched.
    #[test]
    fn regate_scopes_plain_lint_gates_to_the_cook_base() {
        use sha2::Digest;
        let plain = "homeboy review lint fixture";
        let scoped = crate::agent_task_gate::lint_scope::cook_scoped_lint_gate(plain).unwrap();
        let explicit = "homeboy review lint fixture --changed-since origin/main";
        let source = |program: &str| crate::agent_task_gate::AgentTaskGateInputSource {
            label: None,
            visibility: crate::agent_task_gate::AgentTaskGateVisibility::Visible,
            source_kind: "inline".into(),
            path: None,
            sha256: format!("sha256:{:x}", sha2::Sha256::digest(program.as_bytes())),
            size_bytes: program.len() as u64,
            redaction_policy: crate::agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence,
        };
        let gates = |verify: &[&str]| crate::agent_task_gate::VerifyGateOptions {
            verify: verify.iter().map(|program| program.to_string()).collect(),
            input_sources: verify.iter().map(|program| source(program)).collect(),
            ..Default::default()
        };
        let recorded = CookRegateInputs::default().apply(gates(&[plain, explicit]));
        assert_eq!(recorded.verify, [scoped.as_str(), explicit]);
        assert_eq!(recorded.input_sources, [source(&scoped), source(explicit)]);
        let replaced = CookRegateInputs {
            gates: Some(gates(&[plain])),
            ..Default::default()
        }
        .apply(gates(&["cargo test"]));
        assert_eq!(replaced.verify, [scoped.as_str()]);
        assert_eq!(replaced.input_sources, [source(&scoped)]);
    }

    #[test]
    fn no_changes_with_commits_ahead_adopts_the_worktree_head() {
        assert_eq!(
            step("no_changes", |inputs| inputs.adoptable_candidate_ref =
                Some("abc123")),
            CookRecoveryStep::Adopt {
                candidate_ref: "abc123".to_string()
            }
        );
        assert_eq!(
            step("no_changes", |_| {}),
            CookRecoveryStep::Continue { rearm: false },
            "no_changes with nothing ahead of base keeps today's recovery"
        );
        assert_ne!(
            step("gate_failed", |inputs| {
                inputs.retry_admitted = true;
                inputs.adoptable_candidate_ref = Some("abc123");
            }),
            CookRecoveryStep::Adopt {
                candidate_ref: "abc123".to_string()
            },
            "only a no_changes attempt adopts"
        );
    }

    #[test]
    fn head_ahead_of_base_requires_a_strict_descendant() {
        let dir = tempfile::tempdir().expect("tempdir");
        let git = |args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(dir.path()).execute(
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ]
                .into_iter()
                .chain(args.iter().copied())
                .collect::<Vec<_>>(),
            );
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout)
                .expect("utf8")
                .trim()
                .to_string()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        assert_eq!(
            super::super::cook_promotion::head_ahead_of_base(dir.path(), &base),
            None,
            "HEAD equal to base is not ahead"
        );
        git(&["commit", "-q", "--allow-empty", "-m", "fix"]);
        let head = git(&["rev-parse", "HEAD"]);
        assert_eq!(
            super::super::cook_promotion::head_ahead_of_base(dir.path(), &base),
            Some(head)
        );
        assert_eq!(
            super::super::cook_promotion::head_ahead_of_base(
                dir.path(),
                "0000000000000000000000000000000000000000"
            ),
            None,
            "an unknown base is not an ancestor"
        );
    }

    #[test]
    fn step_decision_covers_every_variant() {
        assert_eq!(
            step("gate_environment_unavailable", |inputs| {
                inputs.retry_admitted = false;
                inputs.continuation_rearm_required = true;
            }),
            CookRecoveryStep::Continue { rearm: true },
            "infrastructure recovery does not require provider retry budget"
        );
        assert_eq!(
            step("verification_pending", |_| {}),
            CookRecoveryStep::Continue { rearm: false }
        );
        assert_eq!(
            step("finalization_failed", |_| {}),
            CookRecoveryStep::Continue { rearm: false }
        );
        assert_eq!(
            step("gate_failed", |inputs| inputs.retry_admitted = true),
            CookRecoveryStep::Continue { rearm: false }
        );
        assert_eq!(
            step("verification_pending", |inputs| {
                inputs.continuation_rearm_required = true
            }),
            CookRecoveryStep::Continue { rearm: true }
        );
        assert_eq!(
            step("pre_execution_failure", |inputs| inputs.retry_admitted =
                true),
            CookRecoveryStep::Retry {
                replaces_checkpoint: false
            }
        );
        assert_eq!(
            step("pre_execution_failure", |inputs| {
                inputs.retry_admitted = true;
                inputs.applied_gate_failure = true;
                inputs.continuation_rearm_required = true;
            }),
            CookRecoveryStep::Continue { rearm: true }
        );
        assert_eq!(
            step("verification_pending", |inputs| {
                inputs.retry_admitted = true;
                inputs.exact_checkpoint_candidate_mismatch = true;
            }),
            CookRecoveryStep::Retry {
                replaces_checkpoint: true
            }
        );
        assert_eq!(
            step("verification_pending", |inputs| inputs.blocking_claim =
                true),
            CookRecoveryStep::Reconcile
        );
        for status in [
            "review_ready",
            "cancelled",
            "execution_budget_exhausted",
            "pre_execution_failure",
            "gate_failed",
        ] {
            assert!(step(status, |_| {}).is_none(), "{status}");
        }
        // In flight is the run state's verdict, not the label's.
        let mut continuing = lifecycle_record(
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
            serde_json::json!({}),
        );
        continuing.set_cook_continuation_for_test(Some(
            agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test("cook"),
        ));
        assert!(step("in_flight", |inputs| {
            inputs.run_state = Some(agent_task_lifecycle::CookRunState::of(&continuing));
        })
        .is_none());
        assert!(
            step("verification_pending", |inputs| inputs.recovery_legal =
                false)
            .is_none()
        );
    }

    #[test]
    fn applied_gate_failure_without_continuation_regates() {
        // #18556: a gate-failed candidate is recoverable, so plain `recover`
        // re-gates it instead of naming no step or demanding replacement
        // proof authorization.
        assert_eq!(
            step("gate_failed", |inputs| inputs.applied_gate_failure = true),
            CookRecoveryStep::Regate
        );
        assert_eq!(
            step("candidate_recoverable", |inputs| {
                inputs.applied_gate_failure = true;
                inputs.continuation_completed = true;
            }),
            CookRecoveryStep::Regate,
            "a completed continuation cannot re-verify the candidate; regate can"
        );
        assert_eq!(
            step("candidate_recoverable", |inputs| {
                inputs.applied_gate_failure = true;
                inputs.continuation_refusal = Some("candidate fingerprint mismatch");
            }),
            CookRecoveryStep::Regate
        );
        assert_eq!(
            step("gate_failed", |inputs| {
                inputs.applied_gate_failure = true;
                inputs.retry_admitted = true;
            }),
            CookRecoveryStep::Continue { rearm: false },
            "an admitted retry still continues the Cook"
        );
        assert!(
            step("review_ready", |inputs| inputs.applied_gate_failure = true).is_none(),
            "only a gate failure takes replacement gates"
        );
        assert_eq!(
            step("gate_failed", |inputs| {
                inputs.applied_gate_failure = true;
                inputs.blocking_claim = true;
            }),
            CookRecoveryStep::Reconcile,
            "a running promotion claim is reconciled first"
        );
    }

    #[test]
    fn verified_unpublished_candidate_publishes_and_settled_cooks_do_not() {
        // #17671: a gate-green candidate publishes (with a draft form when its
        // review form is missing); it never forks a replacement, rearms, or
        // replays provider work.
        for status in [
            "verification_pending",
            "finalization_failed",
            "candidate_recoverable",
            "pre_execution_failure",
            "durable_failure",
            "retries_exhausted",
        ] {
            assert_eq!(
                step(status, |inputs| {
                    inputs.verified_unpublished = true;
                    inputs.retry_admitted = true;
                    inputs.exact_checkpoint_candidate_mismatch = true;
                    inputs.continuation_rearm_required = true;
                }),
                CookRecoveryStep::Publish,
                "{status}"
            );
        }
        for status in ["review_ready", "cancelled", "green_no_finalize"] {
            assert_ne!(
                step(status, |inputs| inputs.verified_unpublished = true),
                CookRecoveryStep::Publish,
                "{status} is already settled"
            );
        }
        // Replacement gates can leave a green candidate under a gate-failure
        // status whose continuation still needs rearming (#16772).
        for status in ["candidate_recoverable"] {
            assert_eq!(
                step(status, |inputs| {
                    inputs.verified_unpublished = true;
                    inputs.continuation_rearm_required = true;
                    inputs.agent_incomplete_reason = Some("not done");
                })
                .action_name(),
                None,
                "{status}: an agent-declared incomplete form is neither published nor replayed"
            );
        }
    }

    fn no_step_report(status: &str, reason: &str) -> CookRecoveryReport {
        CookRecoveryReport {
            schema: COOK_RECOVERY_SCHEMA,
            cook_id: "cook-1".to_string(),
            run_id: "run-1".to_string(),
            status: status.to_string(),
            step: CookRecoveryStep::none(reason),
            preflight: false,
            overrides: None,
            regate: None,
            gate_placement: None,
            component_gate_summary: None,
            admission: None,
            result: None,
            failure: None,
        }
    }

    #[test]
    fn no_step_fails_only_on_a_failing_status_and_declares_its_reason() {
        let reason = "Cook status `gate_failed` admits no recovery step; inspect it with `agent-task status` or `agent-task diagnose`.";
        let (report, exit_code) = finish_without_step(no_step_report("gate_failed", reason));

        assert_eq!(exit_code, 1);
        let value = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(value["failure"]["code"], "agent_task.recover_no_step");
        assert_eq!(value["failure"]["message"], reason);
        assert_eq!(value["failure"]["details"]["status"], "gate_failed");
        assert_eq!(value["failure"]["details"]["run_id"], "run-1");

        let (report, exit_code) =
            finish_without_step(no_step_report("review_ready", "Nothing to recover."));
        assert_eq!(exit_code, 0);
        let value = serde_json::to_value(&report).expect("serialize report");
        assert!(value.get("failure").is_none());
    }

    #[test]
    fn refused_performed_step_reports_the_error_as_its_failure_cause() {
        let message = "cannot be claimed because its continuation is Completed";
        let mut report = no_step_report("candidate_recoverable", "");
        report.step = CookRecoveryStep::Continue { rearm: false };
        let error = Error::validation_invalid_argument("run_id", message, None, None);
        let (report, exit_code) = finish_performed_step(report, Err(error));
        assert_eq!(exit_code, 1);
        assert!(report.failure.unwrap()["message"]
            .as_str()
            .unwrap()
            .contains(message));
        assert!(report.result.is_none());
    }

    #[test]
    fn retry_pre_execution_failure_preserves_concrete_cause() {
        let cause = "Cook cannot attribute uncommitted destination changes: M source.rs; stash changes before retrying";
        for preflight in [false, true] {
            for payload in [
                serde_json::json!({
                    "status": "pre_execution_failure",
                    "stop_reason": cause,
                }),
                serde_json::json!({
                    "terminal_summary": {
                        "state": "pre_execution_failure",
                        "blocker": { "code": "invalid_input", "message": cause },
                    },
                }),
            ] {
                let mut report = no_step_report("pre_execution_failure", "");
                report.step = CookRecoveryStep::Retry {
                    replaces_checkpoint: false,
                };
                report.preflight = preflight;
                let (report, exit_code) = finish_performed_step(report, Ok((payload.clone(), 1)));
                assert_eq!(exit_code, 1);
                assert_eq!(report.failure.unwrap()["message"], cause);
                assert_eq!(
                    if preflight {
                        report.admission
                    } else {
                        report.result
                    },
                    Some(payload)
                );
            }
        }
    }

    #[test]
    fn recovery_reports_the_started_attempt() {
        let mut report = no_step_report("candidate_recoverable", "fixture");
        report.step = CookRecoveryStep::Continue { rearm: false };
        let (report, code) = finish_performed_step(
            report,
            Ok((
                serde_json::json!({
                    "latest_run_id": "cook-attempt-2", "status": "running"
                }),
                0,
            )),
        );
        assert_eq!(code, 0);
        assert_eq!(report.run_id, "cook-attempt-2");
        assert_eq!(report.status, "running");
        assert_eq!(report.step, CookRecoveryStep::Continue { rearm: false });
    }

    /// #17650: lock contention re-runs the operation with backoff a bounded
    /// number of times, then reports the typed `observation_store.busy`.
    #[test]
    fn cook_recovery_store_contention_is_bounded_and_typed() {
        let locked = || {
            Error::internal_unexpected(
                "SQLite observation store error: upsert imported run with canonical events (writer contention budget exhausted): database is locked",
            )
        };
        let busy =
            |outcome: &Result<u32>| matches!(outcome, Err(error) if is_store_contention(error));
        let started = std::time::Instant::now();
        let mut attempts = 0;
        let error = with_store_contention_backoff("agent-task recover", busy, || {
            attempts += 1;
            Err::<u32, _>(locked())
        })
        .unwrap_err();
        assert_eq!(attempts, STORE_CONTENTION_ATTEMPTS);
        assert_eq!(error.code.as_str(), STORE_BUSY_CODE);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        let mut attempts = 0;
        let value = with_store_contention_backoff("agent-task retry", busy, || {
            attempts += 1;
            if attempts < 3 {
                Err(locked())
            } else {
                Ok(attempts)
            }
        })
        .unwrap();
        assert_eq!(value, 3, "contention that clears completes the operation");

        let mut attempts = 0;
        let refused = with_store_contention_backoff("agent-task retry", busy, || {
            attempts += 1;
            Err::<u32, _>(Error::validation_invalid_argument(
                "run_id", "refused", None, None,
            ))
        })
        .unwrap_err();
        assert_eq!(attempts, 1, "other refusals are not retried");
        assert_ne!(refused.code.as_str(), STORE_BUSY_CODE);
    }

    /// Failed admissions have no recipe or execution owner for a retry.
    #[test]
    fn cook_recover_refuses_an_unmaterialized_cook_without_admission_inputs() {
        struct RetryPerformer(std::cell::RefCell<Vec<String>>);
        impl CookRecoveryPerformer for RetryPerformer {
            fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
                unreachable!()
            }
            fn retry(&self, run_id: &str) -> Result<(Value, i32)> {
                self.0.borrow_mut().push(run_id.to_string());
                let retry = crate::agent_task_service::retry(
                    run_id,
                    crate::agent_task_service::AgentTaskRetryOptions::default(),
                )?;
                Ok((serde_json::json!({ "run_id": retry.record.run_id }), 0))
            }
            fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
                unreachable!()
            }
            fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
                unreachable!()
            }
        }
        const GUIDANCE: &str =
            "re-run the original homeboy agent-task cook command with a fresh --run-id";
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-admission-failed";
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &store,
                cook_id,
                serde_json::json!({
                    "schema": "homeboy/unmaterialized-cook-binding/v1",
                    "request_ref": "sha256:request",
                    "worktree_ref": "repo@branch",
                }),
                "blocked_runner_unavailable",
                "selected runner requires admitted connected readiness evidence",
            )
            .unwrap();
            store
                .rewrite_record_for_test(cook_id, |record| {
                    record.detached_handoff_for_test().admission =
                        agent_task_lifecycle::DetachedAdmission::Failed {
                            reason: String::new(),
                            boundary: agent_task_lifecycle::DetachedFailureBoundary::Launch,
                        };
                    record
                        .set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
                })
                .unwrap();

            // Planning and applying agree: without recorded admission inputs
            // there is no step, only the guidance to re-run the original Cook.
            let plan = plan_cook_recovery(cook_id).expect("unmaterialized Cook is planned");
            assert!(plan.step.is_none(), "{:?}", plan.step);
            assert!(cook_recovery_delegation(cook_id).is_none());

            let performer = RetryPerformer(Default::default());
            // With no recipe there is no candidate: `--regate` names the step
            // that recovers it instead of failing on the missing recipe file.
            let refused = recover_cook(
                cook_id,
                CookRecoveryRequest {
                    regate: true,
                    preflight: true,
                    ..Default::default()
                },
                &performer,
            )
            .unwrap_err();
            assert_eq!(refused.details["field"], "regate", "{refused:?}");
            assert!(refused.message.contains(GUIDANCE), "{}", refused.message);

            for preflight in [true, false] {
                let (report, exit_code) = recover_cook(
                    cook_id,
                    CookRecoveryRequest {
                        preflight,
                        ..Default::default()
                    },
                    &performer,
                )
                .unwrap();
                assert_eq!(exit_code, i32::from(!preflight), "{report:?}");
                let CookRecoveryStep::None { reason } = &report.step else {
                    panic!("{report:?}")
                };
                assert!(reason.contains(GUIDANCE), "{reason}");
            }
            assert!(performer.0.borrow().is_empty(), "no retry is attempted");
            assert!(
                store
                    .read_records()
                    .unwrap()
                    .iter()
                    .all(|record| record.run_id == cook_id),
                "no relaunch is admitted"
            );
        });
    }

    /// An unmaterialized Cook with recorded admission inputs is relaunched
    /// through the admission path under a fresh run id; replays converge.
    #[test]
    fn cook_recover_relaunches_an_unmaterialized_cook_from_its_admission_inputs() {
        struct NoPerformer;
        impl CookRecoveryPerformer for NoPerformer {
            fn preflight_continue_cook(&self, _: &str, _: bool) -> Result<(Value, i32)> {
                unreachable!()
            }
            fn retry(&self, _: &str) -> Result<(Value, i32)> {
                unreachable!("relaunch is not a retry")
            }
            fn reconcile(&self, _: &str) -> Result<(Value, i32)> {
                unreachable!()
            }
            fn adopt(&self, _: &str, _: &str) -> Result<(Value, i32)> {
                unreachable!()
            }
        }
        homeboy_core::test_support::with_isolated_home(|home| {
            let cook_id = "cook-admission-relaunch";
            let binding = super::super::execution_step::execution_step_fixtures::admission_binding(
                &home.path().join("inputs"),
                cook_id,
                Some("frozen prompt"),
            );
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &store,
                cook_id,
                binding,
                "blocked_runner_unavailable",
                "runner transport lost before materialization",
            )
            .unwrap();
            store
                .mutate_record(cook_id, |record| {
                    record
                        .set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
                    true
                })
                .unwrap();
            assert_eq!(
                plan_cook_recovery(cook_id).unwrap().step,
                CookRecoveryStep::Relaunch
            );

            let (report, exit_code) =
                recover_cook(cook_id, CookRecoveryRequest::default(), &NoPerformer).unwrap();
            assert_eq!(exit_code, 0, "{report:?}");
            assert_eq!(report.step, CookRecoveryStep::Relaunch);
            let relaunch_id = report.run_id.clone();
            assert_ne!(relaunch_id, cook_id);
            assert_eq!(report.result.as_ref().unwrap()["replayed"], false);

            let source = store.read_record(cook_id).unwrap();
            let relaunch = store.read_record(&relaunch_id).unwrap();
            assert_eq!(
                source
                    .controller_record()
                    .recovered_by
                    .as_ref()
                    .unwrap()
                    .run_id,
                relaunch_id
            );
            assert_eq!(relaunch.metadata()["recovered_from"]["run_id"], cook_id);
            assert_eq!(
                relaunch.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            let inputs = |record: &agent_task_lifecycle::AgentTaskRunRecord, id: &str| {
                let mut inputs = serde_json::to_value(record.unmaterialized_admission()).unwrap()
                    ["binding"]["admission_inputs"]
                    .clone();
                inputs["cook_id"] = Value::Null;
                for argument in inputs["argv"].as_array_mut().unwrap() {
                    if argument == id {
                        *argument = Value::Null;
                    }
                }
                inputs
            };
            assert_eq!(inputs(&relaunch, &relaunch_id), inputs(&source, cook_id));
            assert_eq!(
                super::super::prepare_admission_arguments(
                    &serde_json::to_value(relaunch.unmaterialized_admission()).unwrap()["binding"],
                    &relaunch_id,
                )
                .unwrap()
                .last()
                .unwrap(),
                "--prompt=frozen prompt"
            );

            let (replay, exit_code) =
                recover_cook(cook_id, CookRecoveryRequest::default(), &NoPerformer).unwrap();
            assert_eq!(exit_code, 0, "{replay:?}");
            assert_eq!(replay.run_id, relaunch_id);
            assert_eq!(replay.result.as_ref().unwrap()["replayed"], true);
            assert_eq!(store.read_records().unwrap().len(), 2, "one relaunch only");
        });
    }

    fn lifecycle_record(
        state: homeboy_lifecycle_contract::RunExecutionState,
        metadata: Value,
    ) -> agent_task_lifecycle::AgentTaskRunRecord {
        let mut record: agent_task_lifecycle::AgentTaskRunRecord =
            serde_json::from_value(serde_json::json!({
                "schema": "homeboy/agent-task-run/v1", "run_id": "attempt", "plan_id": "plan",
                "state": state, "submitted_at": "2026-01-01T00:00:00Z", "plan_path": "/plan",
            }))
            .expect("record");
        *record.metadata_for_test() = metadata;
        record
    }

    /// The one step `status` advertises and `recover` performs for `record`.
    fn step_for_record(
        record: &agent_task_lifecycle::AgentTaskRunRecord,
        configure: impl FnOnce(&mut CookRecoveryInputs<'_>),
    ) -> CookRecoveryStep {
        let mut inputs = CookRecoveryInputs {
            run_state: Some(agent_task_lifecycle::CookRunState::of(record)),
            recovery_legal: true,
            run_id: &record.run_id,
            ..Default::default()
        };
        configure(&mut inputs);
        cook_recovery_step(&inputs)
    }

    fn eligibility(
        record: &agent_task_lifecycle::AgentTaskRunRecord,
        action: homeboy_control_plane_contract::ControlPlaneAction,
    ) -> homeboy_control_plane_contract::ControlPlaneActionEligibility {
        agent_task_lifecycle::lifecycle_action_eligibility_fenced(record, None, false)
            .actions
            .into_iter()
            .find(|entry| entry.action == action)
            .expect("action")
    }

    #[test]
    fn status_and_recover_agree_on_terminal_candidate_actions() {
        let mut record = lifecycle_record(
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
            serde_json::json!({}),
        );
        record.cook_progress_for_test().phase = "terminal".into();
        record.set_cook_id_for_test("cook-17976");
        record.set_runner_binding_for_test(Some("homeboy-lab"), Some("job-17976"));
        let state = agent_task_lifecycle::CookRunState::of(&record);
        assert_eq!(
            state.status.cook_status(),
            Some(CookStatus::CandidateRecoverable)
        );
        assert!(state.allows(homeboy_control_plane_contract::ControlPlaneAction::Recover));
        assert!(
            state.allows_regate(),
            "the regate guard reads this legal action"
        );
        for (needs_gates, expected) in [
            (false, CookRecoveryStep::Continue { rearm: false }),
            (true, CookRecoveryStep::Regate),
        ] {
            let step = step_for_record(&record, |inputs| {
                inputs.applied_gate_failure = needs_gates;
                inputs.regate_ready = needs_gates;
            });
            assert_eq!(step, expected);
        }
        let next = CookRecoveryStep::Continue { rearm: false }.next_action("homeboy", "cook-17976");
        assert!(!next.show);
        assert!(next.command.contains("recover"), "{}", next.command);

        // A live continuation must not advertise another execution.
        let mut live = record.clone();
        live.set_cook_continuation_for_test(Some(
            agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test("cook"),
        ));
        let step = step_for_record(&live, |_| {});
        assert!(step.is_none(), "{step:?}");
        assert!(!agent_task_lifecycle::CookRunState::of(&live).allows_regate());
    }

    #[test]
    fn recovery_uses_record_recoverability_not_a_conflicting_status_label() {
        let record = lifecycle_record(
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
            serde_json::json!({}),
        );
        let inputs = CookRecoveryInputs {
            run_state: Some(agent_task_lifecycle::CookRunState {
                status: agent_task_lifecycle::CookRunStatus::Cook(CookStatus::Gate(
                    GateVerdict::GateFailed,
                )),
                ..agent_task_lifecycle::CookRunState::of(&record)
            }),
            recovery_legal: true,
            continuation_completed: true,
            ..Default::default()
        };
        let step = cook_recovery_step(&inputs);
        assert!(step.is_none(), "{step:?}");
        assert!(format!("{step:?}").contains("already completed"));
    }

    /// Every caller reads the same order: continuation, publication, gate. A
    /// caller that cannot take a stalled continuation over sees the next owner.
    #[test]
    fn cook_recovery_names_one_owner_in_one_order() {
        use agent_task_lifecycle::{CookContinuation, RunOwnerRole, StoredRunOwner};
        let owner = |claimed: bool, promoting_for: Option<i64>, published: bool, stall: bool| {
            let mut record = lifecycle_record(
                homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
                serde_json::json!({}),
            );
            record.set_cook_id_for_test("cook");
            let now = chrono::Utc::now();
            record.updated_at = Some(now.to_rfc3339());
            if claimed {
                record.set_cook_continuation_for_test(Some(
                    CookContinuation::claimed_by_this_process_for_test("cook"),
                ));
            }
            super::super::set_cook_delivery_artifact_for_test(
                record.cook_delivery_for_test(),
                "/promotion",
                serde_json::json!({ "status": "verification_pending" }),
            );
            if published {
                super::super::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/finalization",
                    serde_json::json!({
                        "status": "review_ready",
                        "pr_number": 7,
                        "pr_url": "https://github.com/o/r/pull/7",
                    }),
                );
            }
            if let Some(seconds) = promoting_for {
                record.set_promotion_progress_for_test(Some(
                    serde_json::from_value(serde_json::json!({
                        "active": true,
                        "phase": "gate",
                        "started_at": (now - chrono::Duration::seconds(seconds)).to_rfc3339(),
                        "updated_at": now.to_rfc3339(),
                    }))
                    .unwrap(),
                ));
                record.set_run_owner_for_test(StoredRunOwner::for_test(
                    RunOwnerRole::Promotion,
                    std::process::id(),
                    None,
                ));
            }
            match cook_recovery_owner(&record, stall) {
                Some(CookRecoveryOwner::Continuation { stall: Some(_), .. }) => "stalled",
                Some(CookRecoveryOwner::Continuation { .. }) => "continuation",
                Some(CookRecoveryOwner::Publication(_)) => "publication",
                Some(CookRecoveryOwner::Gate(_)) => "gate",
                None => "none",
            }
        };
        const FRESH: Option<i64> = Some(5);
        const OVERDUE: Option<i64> = Some(10_000_000);
        for (claimed, promoting_for, published, taking_over, otherwise) in [
            (true, OVERDUE, true, "stalled", "publication"),
            (true, OVERDUE, false, "stalled", "gate"),
            (true, FRESH, true, "continuation", "continuation"),
            (true, FRESH, false, "continuation", "continuation"),
            (true, None, false, "continuation", "continuation"),
            (false, FRESH, true, "publication", "publication"),
            (false, None, true, "publication", "publication"),
            (false, FRESH, false, "gate", "gate"),
            (false, None, false, "none", "none"),
        ] {
            let case = format!("{claimed} {promoting_for:?} {published}");
            assert_eq!(
                owner(claimed, promoting_for, published, true),
                taking_over,
                "{case}"
            );
            assert_eq!(
                owner(claimed, promoting_for, published, false),
                otherwise,
                "{case}"
            );
        }
    }

    /// #17384: after a transport retry, `diagnose` and `review` named
    /// `recover` for a terminal `candidate_recoverable` proxy attempt, and
    /// `recover` answered "still in flight" because the retry's last exit had
    /// reported `queued`.
    #[test]
    fn regression_17384_transport_retry_candidate_is_recoverable_everywhere() {
        let mut record = lifecycle_record(
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
            serde_json::json!({}),
        );
        record.cook_progress_for_test().phase = "terminal".into();
        record.set_cook_id_for_test("cook-17384");
        let phase = record.runner_phase_for_test();
        phase.kind = Some(crate::agent_task_lifecycle::LabRecordKind::LabOffloadControllerProxy);
        phase.phase = Some("retry".into());
        record.set_runner_binding_for_test(Some("homeboy-lab"), Some("job-17384-transport-retry"));
        use homeboy_control_plane_contract::{ControlPlaneAction, ControlPlaneActionAvailability};
        let resume = eligibility(&record, ControlPlaneAction::Recover);
        assert_eq!(
            resume.availability,
            ControlPlaneActionAvailability::Unavailable
        );
        assert!(resume
            .reason
            .contains("homeboy agent-task recover cook-17384"));
        let cancel = eligibility(&record, ControlPlaneAction::Cancel);
        assert_eq!(
            cancel.availability,
            ControlPlaneActionAvailability::Unavailable
        );
        assert!(!agent_task_lifecycle::CookRunState::of(&record)
            .allows(homeboy_control_plane_contract::ControlPlaneAction::Cancel));
        // The verb the review projection names accepts the run.
        assert_eq!(
            step_for_record(&record, |_| {}),
            CookRecoveryStep::Continue { rearm: false }
        );
    }

    /// Record an admission-failed Cook: an unmaterialized admission that
    /// reached `state` after its admission step failed with `code`.
    fn admission_failed_cook(
        store: &agent_task_lifecycle::AgentTaskLifecycleStore,
        cook_id: &str,
        binding: Value,
        state: homeboy_lifecycle_contract::RunExecutionState,
        code: &str,
    ) {
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            store,
            cook_id,
            binding,
            "queued",
            "queued for admission",
        )
        .unwrap();
        store
            .rewrite_record_for_test(cook_id, |record| {
                record.execution_step_for_test().failure = Some(serde_json::json!({
                    "message": "failed to read admission inputs after upgrade",
                    "code": code,
                    "classification": "failed",
                }));
                record.set_state_for_test(state);
            })
            .unwrap();
    }

    /// `recover` exactly as the CLI performs it: through the control-plane
    /// action for a run with a lifecycle record.
    fn control_plane_recover(id: &str) -> (Value, i32) {
        use homeboy_control_plane_contract::*;
        let key = uuid::Uuid::new_v4().to_string();
        let request = ControlPlaneActionRequest {
            schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.into(),
            effect_id: action_effect_id("test", id, "recover", &key),
            action: ControlPlaneAction::Recover,
            idempotency_key: key,
            actor: "test".into(),
            expected_updated_at: None,
            confirmed: true,
            parameters: ControlPlaneActionPayload::recover(),
        };
        let ack = crate::orchestration::execute_action_from_current_environment(id, &request)
            .expect("recover is acknowledged");
        let code = ack.result.data["exit_code"].as_i64().unwrap_or(1) as i32;
        let report = if ack.result.data["report"].is_object() {
            ack.result.data["report"].clone()
        } else {
            serde_json::json!({"run_id": id, "failure": {"message": ack.message}})
        };
        (ensure_recover_failure_contract(report, code, id), code)
    }

    #[test]
    fn recover_capacity_stopped_cook_explains_missing_recipe() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            let run_id = "capacity-stopped-attempt";
            let plan = crate::agent_task_schedule::AgentTaskPlan::new(run_id, Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
            store.record_pre_execution_failure(run_id, &plan, "transport_dispatcher_prepare", &Error::new(
                homeboy_core::ErrorCode::ValidationInvalidArgument,
                "Lab runner at capacity (capacity_reached)",
                serde_json::json!({"runner_availability": {"reasons": ["capacity_reached"]}}),
            )).unwrap();
            store
                .advance_runner_phase(run_id, |record, write| {
                    // A capacity refusal an earlier controller classified as
                    // invalid input.
                    let failure = record
                        .runner_phase_mut(write)
                        .pre_execution_failure
                        .as_mut()
                        .unwrap();
                    failure["retryable"] = serde_json::json!(false);
                    failure["failure_classification"] = serde_json::json!("invalid_input");
                    true
                })
                .unwrap();
            store
                .rewrite_record_for_test(run_id, |record| {
                    record.set_cook_id_for_test("capacity-stopped-cook")
                })
                .unwrap();
            let (report, code) = control_plane_recover(run_id);
            assert_ne!(code, 0, "{report:#}");
            assert_recover_contract(run_id, &report, code);
            let message = report["failure"]["message"].as_str().unwrap();
            assert!(
                message.contains("capacity") && message.contains("recipe is missing"),
                "{report:#}"
            );
        });
    }

    fn assert_recover_contract(context: &str, report: &Value, code: i32) {
        if code == 0 {
            return;
        }
        let failure = &report["failure"];
        for field in ["code", "message", "run_state", "next_command"] {
            assert!(
                failure[field]
                    .as_str()
                    .is_some_and(|value| !value.trim().is_empty()),
                "{context}: nonzero recover must name `{field}`: {report:#}"
            );
        }
    }

    /// #18845 contract: for every terminal state of an admission-failed Cook,
    /// when diagnose's plan names `recover`, `recover` either succeeds or
    /// returns a structured failure naming the next action; a nonzero exit
    /// is never silent.
    #[test]
    fn regression_18845_every_recover_diagnose_names_is_accepted_or_refused_with_a_next_action() {
        use homeboy_lifecycle_contract::RunExecutionState;
        homeboy_core::test_support::with_isolated_home(|home| {
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            for state in [
                RunExecutionState::Succeeded,
                RunExecutionState::CandidateRecoverable,
                RunExecutionState::PartialFailure,
                RunExecutionState::Failed,
                RunExecutionState::Cancelled,
            ] {
                for with_inputs in [true, false] {
                    let cook_id = format!(
                        "cook-18845-{}-{}",
                        serde_json::to_value(state).unwrap().as_str().unwrap(),
                        if with_inputs { "inputs" } else { "bare" }
                    );
                    let binding = if with_inputs {
                        super::super::execution_step::execution_step_fixtures::admission_binding(
                            &home.path().join(&cook_id),
                            &cook_id,
                            Some("frozen prompt"),
                        )
                    } else {
                        serde_json::json!({
                            "schema": "homeboy/unmaterialized-cook-binding/v1",
                            "request_ref": "sha256:request",
                        })
                    };
                    admission_failed_cook(&store, &cook_id, binding, state, "internal.io_error");
                    let context = format!("{cook_id}");
                    let diagnosed = plan_cook_recovery_recorded(&cook_id, &[]).ok();
                    let names_recover = diagnosed.as_ref().is_some_and(|plan| {
                        plan.step
                            .next_action("homeboy", &plan.cook_id)
                            .command
                            .contains(" recover ")
                    });
                    let (report, code) = control_plane_recover(&cook_id);
                    assert_recover_contract(&context, &report, code);
                    if names_recover {
                        assert!(
                            code == 0 || report["failure"]["next_command"].is_string(),
                            "{context}: {report:#}"
                        );
                    }
                    if state == RunExecutionState::Failed && with_inputs {
                        assert!(names_recover, "{context}: {diagnosed:?}");
                        assert_eq!(code, 0, "{context}: {report:#}");
                    }
                }
            }
        });
    }

    /// #18845 (`ffd47be1`): a Cook whose admission failed with
    /// `internal.io_error` after an upgrade recovers by requeuing the same
    /// Cook request (same task and notification route) through the same
    /// `recover` command diagnose names.
    #[test]
    fn regression_18845_admission_io_error_cook_recovers_by_requeue() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let cook_id = "agent-task-ffd47be1";
            let mut binding =
                super::super::execution_step::execution_step_fixtures::admission_binding(
                    &home.path().join("inputs"),
                    cook_id,
                    Some("frozen prompt"),
                );
            binding["notification"] = serde_json::json!({"route": "github-issue:18845"});
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            admission_failed_cook(
                &store,
                cook_id,
                binding,
                homeboy_lifecycle_contract::RunExecutionState::Failed,
                "internal.io_error",
            );

            let plan = plan_cook_recovery_recorded(cook_id, &[]).unwrap();
            assert_eq!(plan.step, CookRecoveryStep::Relaunch);
            let next = plan.step.next_action("homeboy --placement local", cook_id);
            assert_eq!(
                next.command,
                format!("homeboy --placement local agent-task recover {cook_id}")
            );

            let (report, code) = control_plane_recover(cook_id);
            assert_eq!(code, 0, "{report:#}");
            assert_eq!(report["step"]["kind"], "relaunch", "{report:#}");
            let requeued_id = report["run_id"].as_str().unwrap().to_string();
            assert_ne!(requeued_id, cook_id);
            let requeued = store.read_record(&requeued_id).unwrap();
            assert_eq!(
                requeued.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            assert_eq!(requeued.metadata()["recovered_from"]["run_id"], cook_id);
            assert_eq!(
                serde_json::to_value(requeued.unmaterialized_admission()).unwrap()["binding"]
                    ["notification"],
                serde_json::json!({"route": "github-issue:18845"}),
                "the requeued Cook keeps the notification route"
            );
        });
    }

    #[test]
    fn recover_failure_contract_fills_an_undeclared_cause() {
        let report = ensure_recover_failure_contract(Value::Null, 1, "cook-silent");
        assert_recover_contract("null report", &report, 1);
        assert_eq!(report["run_id"], "cook-silent");
        assert_eq!(
            report["failure"]["next_command"],
            "homeboy agent-task diagnose cook-silent"
        );
        let declared = ensure_recover_failure_contract(
            serde_json::json!({
                "run_id": "cook-1", "status": "failed",
                "failure": {"code": "x.y", "message": "why", "details": {"next_steps": ["homeboy agent-task status cook-1"]}},
            }),
            1,
            "cook-1",
        );
        assert_eq!(declared["failure"]["message"], "why");
        assert_eq!(declared["failure"]["run_state"], "failed");
        assert_eq!(
            declared["failure"]["next_command"],
            "homeboy agent-task status cook-1"
        );
        let ok = serde_json::json!({"run_id": "cook-2"});
        assert_eq!(ensure_recover_failure_contract(ok.clone(), 0, "cook-2"), ok);
    }
}
