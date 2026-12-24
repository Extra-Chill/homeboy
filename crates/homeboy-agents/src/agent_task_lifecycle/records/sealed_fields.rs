//! Which transitions may change each sealed field of a run record.
//!
//! [`SEALED_FIELDS`] is the only list. An annotation write may change none of
//! these fields, and every commit of a prepared record is checked against the
//! row of each field it changed. [`AgentTaskAdvance::Submit`] is not listed: it
//! writes a whole new record and has no stored one to be checked against.

use homeboy_core::api_jobs::RUNNER_GUARD_METADATA_KEY;
use homeboy_core::notification_route::NOTIFICATION_ROUTE_METADATA_KEY;

use super::super::AgentTaskAdvance::{self, *};
use super::AgentTaskRunRecord;

/// What a commit that settles the run does with a field.
#[derive(Clone, Copy)]
enum Settlement {
    /// It may commit the prepared value.
    Commits,
    /// It refuses a change its caller made, and keeps the stored value over a
    /// prepared copy that only went stale.
    Keeps(fn(&mut AgentTaskRunRecord, &AgentTaskRunRecord)),
}

struct SealedField {
    /// The stored key.
    key: &'static str,
    changed: fn(&AgentTaskRunRecord, &AgentTaskRunRecord) -> bool,
    /// The advances that may change it.
    advances: &'static [AgentTaskAdvance],
    /// A change an advance outside `advances` may still make.
    except: fn(AgentTaskAdvance, &AgentTaskRunRecord, &AgentTaskRunRecord) -> bool,
    settlement: Settlement,
    /// Why another transition is refused.
    transition_refusal: &'static str,
    /// Why an annotation write is refused.
    annotation_refusal: &'static str,
}

macro_rules! row {
    ($key:expr, |$r:ident| $read:expr, $noun:literal, [$($kind:ident),*], $settlement:expr) => {
        SealedField {
            key: $key,
            changed: |left, right| {
                let $r = left;
                let before = $read;
                let $r = right;
                before != $read
            },
            advances: &[$($kind),*],
            except: |_, _, _| false,
            settlement: $settlement,
            transition_refusal: concat!("this transition cannot change ", $noun),
            annotation_refusal: concat!("only a typed transition can change ", $noun),
        }
    };
}

/// A field a settling commit may change.
macro_rules! settled {
    ($field:ident, |$r:ident| $read:expr, $noun:literal, [$($kind:ident),*]) => {
        row!(stringify!($field), |$r| $read, $noun, [$($kind),*], Settlement::Commits)
    };
}

/// A field a settling commit leaves as stored.
macro_rules! kept {
    ($field:ident, |$r:ident| $read:expr, $noun:literal, [$($kind:ident),*]) => {
        row!(
            stringify!($field),
            |$r| $read,
            $noun,
            [$($kind),*],
            Settlement::Keeps(|record, stored| record.$field = stored.$field.clone())
        )
    };
}

static SEALED_FIELDS: &[SealedField] = &[
    kept!(
        execution_custody,
        |r| r.execution_step_process(),
        "the execution-step process",
        [Start, Requeue]
    ),
    kept!(
        execution_custody,
        |r| r.execution_supervisor(),
        "the execution supervisor",
        [InheritExecutionSupervisor]
    ),
    kept!(
        execution_custody,
        |r| r.execution_step(),
        "the execution-step intents",
        [DetachedHandoff, Requeue, ProviderExecution]
    ),
    SealedField {
        except: requeues_unmaterialized_admission,
        ..kept!(
            detached_handoff,
            |r| &r.detached_handoff,
            "detached admission",
            [DetachedHandoff]
        )
    },
    kept!(
        admission_wait_takeover,
        |r| &r.admission_wait_takeover,
        "the admission-wait takeover",
        [AdmissionWaitTakeover]
    ),
    settled!(
        execution_placement_decision,
        |r| &r.execution_placement_decision,
        "the execution placement",
        [ExecutionPlacement]
    ),
    settled!(
        execution_placement_outcome,
        |r| &r.execution_placement_outcome,
        "the execution placement",
        [ExecutionPlacement]
    ),
    settled!(
        execution_placement_transition,
        |r| &r.execution_placement_transition,
        "the execution placement",
        [ExecutionPlacement]
    ),
    SealedField {
        transition_refusal: "the placement invalidation is fixed at submission",
        ..kept!(
            execution_placement_invalidation,
            |r| &r.execution_placement_invalidation,
            "the placement invalidation",
            []
        )
    },
    settled!(
        admission_wait,
        |r| &r.admission_wait,
        "the admission wait",
        [ExecutionPlacement, AdmissionWaitTakeover]
    ),
    kept!(
        gate_replacement,
        |r| &r.gate_replacement,
        "the gate replacement",
        [GateReplacement]
    ),
    kept!(
        cook_continuation,
        |r| &r.cook_continuation,
        "the Cook continuation",
        [CookContinuation]
    ),
    kept!(
        cook_workspace_binding,
        |r| &r.cook_workspace_binding,
        "the Cook workspace binding",
        [CookWorkspace, DetachedHandoff]
    ),
    settled!(
        controller_record,
        |r| r.controller_record(),
        "the controller record",
        [
            ControllerRecord,
            CookContinuation,
            BindRunnerExecution,
            BindLabHandoff,
            ReleaseLabHandoff,
            RunnerPhase
        ]
    ),
    settled!(
        cook_progress,
        |r| r.cook_progress(),
        "the Cook progress",
        [CookDelivery]
    ),
    settled!(
        provider_executions,
        |r| r.provider_executions(),
        "the provider executions",
        [ProviderExecution, RunnerPhase]
    ),
    kept!(
        cook_baseline,
        |r| &r.cook_baseline,
        "the Cook baseline",
        [CookBaseline]
    ),
    kept!(
        cook_membership,
        |r| &r.cook_membership,
        "the Cook membership",
        [CookMembership, InheritExecutionSupervisor]
    ),
    kept!(
        submission,
        |r| &r.submission,
        "the submission",
        [BindSubmission]
    ),
    kept!(
        retry_lineage,
        |r| &r.retry_lineage,
        "the retry lineage",
        [RetryLineage]
    ),
    SealedField {
        transition_refusal: "the delivery repair base is fixed at submission",
        ..kept!(
            delivery_repair_base,
            |r| &r.delivery_repair_base,
            "the delivery repair base",
            []
        )
    },
    kept!(
        cancellation,
        |r| &r.cancellation,
        "cancellation",
        [RequestCancellation]
    ),
    settled!(
        runner_phase,
        |r| r.runner_phase(),
        "the runner phase",
        [
            Start,
            PendLabHandoff,
            BindLabHandoff,
            ReleaseLabHandoff,
            ExpireLabHandoff,
            BindRunnerExecution,
            RunnerPhase
        ]
    ),
    settled!(
        cook_delivery,
        |r| r.cook_delivery(),
        "the Cook delivery",
        [CookDelivery]
    ),
    settled!(
        candidate_acceptance,
        |r| r.candidate_acceptance(),
        "the candidate acceptance",
        [BindLabHandoff, CandidateAdoption, CookDelivery, RunnerPhase]
    ),
    settled!(
        terminal_evidence,
        |r| r.terminal_evidence(),
        "the terminal evidence",
        [Start, RunnerPhase, RequestCancellation]
    ),
    settled!(
        runner_observation,
        |r| r.provider_execution(),
        "the provider execution",
        [
            Start,
            BindLabHandoff,
            ReleaseLabHandoff,
            BindRunnerExecution,
            RunnerPhase
        ]
    ),
    settled!(
        materialization,
        |r| r.materialization(),
        "the materialization",
        [BindRunnerExecution]
    ),
    settled!(
        lab_handoff,
        |r| &r.lab_handoff,
        "run state or ownership",
        [
            PendLabHandoff,
            BindLabHandoff,
            ReleaseLabHandoff,
            ExpireLabHandoff
        ]
    ),
    settled!(
        lab_preacceptance,
        |r| &r.lab_preacceptance,
        "the Lab preacceptance",
        [ExecutionPlacement]
    ),
    kept!(
        runner_binding,
        |r| &r.runner_binding,
        "the runner binding",
        [BindLabHandoff, BindRunnerExecution, ReleaseLabHandoff]
    ),
    settled!(
        run_owners,
        |r| &r.run_owners,
        "the run owners",
        [
            Start,
            Requeue,
            DetachedHandoff,
            BindLabHandoff,
            ReleaseLabHandoff,
            CookContinuation,
            PromotionProgress,
            ProviderExecution,
            ReplacementGate,
            CandidateAdoption,
            RecordDaemonOwner
        ]
    ),
    kept!(
        promotion_progress,
        |r| &r.promotion_progress,
        "the promotion progress",
        [PromotionProgress]
    ),
    kept!(
        promotion_progress_frames,
        |r| &r.promotion_progress_frames,
        "the promotion progress frames",
        [PromotionProgress]
    ),
    kept!(
        replacement_gate_execution,
        |r| &r.replacement_gate_execution,
        "the replacement gate execution",
        [ReplacementGate]
    ),
    kept!(
        owned_gate_jobs,
        |r| &r.owned_gate_jobs,
        "the owned gate jobs",
        [PromotionProgress]
    ),
    settled!(
        candidate_adoption,
        |r| &r.candidate_adoption,
        "the candidate adoption",
        [CandidateAdoption]
    ),
    kept!(
        landing_events,
        |r| &r.landing_events,
        "the landing events",
        [CookDelivery]
    ),
    settled!(
        acceptance,
        |r| &r.acceptance,
        "the acceptance verdict",
        [CookDelivery, RetryLineage]
    ),
    kept!(
        workspace_identity,
        |r| &r.workspace_identity,
        "run state or ownership",
        []
    ),
    kept!(
        workspace_claim,
        |r| &r.workspace_claim,
        "run state or ownership",
        []
    ),
    SealedField {
        except: |_, stored, prepared| same_lease_holder(stored, prepared),
        ..kept!(
            workspace_owner_lease,
            |r| &r.workspace_owner_lease,
            "run state or ownership",
            []
        )
    },
    settled!(candidate, |r| &r.candidate, "the candidate", []),
    settled!(
        provider_handles,
        |r| &r.provider_handles,
        "the provider handles",
        [Start, RunnerPhase]
    ),
    settled!(
        latest_executor_evidence,
        |r| &r.latest_executor_evidence,
        "the executor evidence",
        []
    ),
    kept!(
        self_review,
        |r| &r.self_review,
        "the self-review",
        [CookDelivery]
    ),
    settled!(
        runner_job_terminal,
        |r| r.runner_job_terminal(),
        "the runner job's terminal projection",
        [Start, RunnerPhase]
    ),
    kept!(
        remote_workspace,
        |r| r.remote_workspace(),
        "the remote workspace",
        [BindLabHandoff, BindRunnerExecution, ReleaseLabHandoff]
    ),
    kept!(
        remote_run_id,
        |r| r.remote_run_id(),
        "the remote run id",
        [BindRunnerExecution]
    ),
    kept!(
        cook_declaration,
        |r| r.cook_declaration(),
        "the Cook declaration",
        [CookMembership, InheritExecutionSupervisor]
    ),
    kept!(
        cook_continuation_deadline_seconds,
        |r| r.cook_continuation_deadline_seconds,
        "the Cook continuation deadline",
        [CookContinuation, PromotionProgress]
    ),
    row!(
        NOTIFICATION_ROUTE_METADATA_KEY,
        |r| r.metadata().get(NOTIFICATION_ROUTE_METADATA_KEY),
        "the notification route",
        [BindSubmission, CookMembership],
        Settlement::Keeps(AgentTaskRunRecord::keep_notification_route_from)
    ),
    row!(
        RUNNER_GUARD_METADATA_KEY,
        |r| r.metadata().get(RUNNER_GUARD_METADATA_KEY),
        "the runner's resource-guard stop",
        [Start, RunnerPhase],
        Settlement::Commits
    ),
];

/// A requeue returns an unmaterialized admission to the daemon queue, so it
/// may move that admission's sub-state and nothing else.
fn requeues_unmaterialized_admission(
    kind: AgentTaskAdvance,
    stored: &AgentTaskRunRecord,
    prepared: &AgentTaskRunRecord,
) -> bool {
    let phase = |record: &AgentTaskRunRecord| {
        record.detached_handoff().cloned().map(|mut handoff| {
            handoff.unmaterialized = None;
            handoff
        })
    };
    kind == Requeue
        && stored.unmaterialized_admission().is_some()
        && prepared.unmaterialized_admission().is_some()
        && phase(prepared) == phase(stored)
}

/// The store renews a live workspace lease beside any advance.
fn same_lease_holder(stored: &AgentTaskRunRecord, prepared: &AgentTaskRunRecord) -> bool {
    stored
        .workspace_owner_lease()
        .zip(prepared.workspace_owner_lease())
        .is_some_and(|(stored, prepared)| {
            stored.workspace == prepared.workspace && stored.owner_id == prepared.owner_id
        })
}

/// Why an annotation write may not turn `before` into `after`.
pub(crate) fn annotation_refusal(
    before: &AgentTaskRunRecord,
    after: &AgentTaskRunRecord,
) -> Option<&'static str> {
    SEALED_FIELDS
        .iter()
        .find(|field| (field.changed)(before, after))
        .map(|field| field.annotation_refusal)
}

/// Why `kind` may not turn `stored` into `prepared`.
pub(crate) fn advance_refusal(
    kind: AgentTaskAdvance,
    stored: &AgentTaskRunRecord,
    prepared: &AgentTaskRunRecord,
) -> Option<&'static str> {
    SEALED_FIELDS
        .iter()
        .find(|field| {
            (field.changed)(stored, prepared)
                && !field.advances.contains(&kind)
                && !(field.except)(kind, stored, prepared)
        })
        .map(|field| field.transition_refusal)
}

impl AgentTaskRunRecord {
    /// Keep the sealed state a settling commit does not own, or say why this
    /// prepared record may not replace `stored`. The caller may have read its
    /// copy before other writers committed, so only what it changed since then
    /// is refused.
    pub(crate) fn settle_sealed_fields_from(&mut self, stored: &Self) -> Option<&'static str> {
        let base = self.read_base.0.clone();
        let base = base.as_deref().unwrap_or(stored);
        for field in SEALED_FIELDS {
            if let Settlement::Keeps(keep) = field.settlement {
                if (field.changed)(stored, self) {
                    // Runner evidence carries a binding a settlement never
                    // owned; it is dropped, not refused.
                    let dropped = field.key == "runner_binding";
                    if !dropped && (field.changed)(base, self) {
                        return Some(field.transition_refusal);
                    }
                    keep(self, stored);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
