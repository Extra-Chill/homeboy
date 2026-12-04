//! The single writer of the persisted `cook_delivery` record (#16049).
//!
//! Every Cook delivery step (promotion, finalization, delivery blockers and
//! force-with-lease receipts) commits through
//! [`record_cook_delivery`]. The step records its artifact in the record it
//! read; the writer projects the delivery facts from the result, stores both
//! as the versioned `cook_delivery` record with the Cook status the delivery
//! reports, and moves the run state the delivery asks for, all in one
//! compare-and-swap commit (#15718). A step that
//! changes nothing commits nothing. A concurrent writer makes the commit
//! conflict; the retry re-reads and re-projects, so neither writer's facts are
//! lost.

use super::*;
use crate::agent_task_service::{CookDelivery, CookDeliveryArtifacts};

/// How a delivery receipt decides the run state it commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CookDeliveryCommit {
    /// The run state follows the delivery (see [`CookDelivery::lifecycle`]).
    FollowDelivery,
}

/// The `cook_delivery` record a delivery step updates.
pub(crate) struct CookDeliveryDraft {
    /// The full artifacts the steps recorded; facts are projected from them.
    pub artifacts: CookDeliveryArtifacts,
    /// The delivery the record held. A step that records a blocker without a
    /// receipt of its own sets it here (see [`CookDelivery::project`]).
    pub recorded: Option<CookDelivery>,
}

/// Commit a delivery step and the `cook_delivery` record it implies.
///
/// `record_step` updates a copy of the current run and its delivery record and
/// returns how to commit it, or `None` when the step must not be recorded. It
/// may be called again on a fresher record after a conflict.
pub(crate) fn record_cook_delivery(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    mut record_step: impl FnMut(
        &mut AgentTaskRunRecord,
        &mut CookDeliveryDraft,
    ) -> Option<CookDeliveryCommit>,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let committed = lifecycle_store.transition_when(&run_id, |current, _| {
        let mut prepared = current.clone();
        let previous = CookDelivery::from_run_metadata(&current.metadata);
        let mut draft = CookDeliveryDraft {
            artifacts: CookDeliveryArtifacts::from_run_metadata(&current.metadata),
            recorded: previous.clone(),
        };
        let commit = record_step(&mut prepared, &mut draft)?;
        let delivery = CookDelivery::project(&draft.artifacts, draft.recorded.as_ref());
        prepared.ensure_metadata_object();
        CookDelivery::store(&mut prepared.metadata, delivery.as_ref(), &draft.artifacts);
        let next_state = match commit {
            CookDeliveryCommit::FollowDelivery => {
                delivery_run_state(previous.as_ref(), delivery.as_ref(), current)
            }
        }
        .filter(|state| *state != current.state());
        if next_state.is_none() && prepared == *current {
            return None;
        }
        prepared.updated_at = Some(now_timestamp());
        if let Some(state) = next_state {
            set_run_state(&mut prepared, state);
        }
        let prepared = Box::new(prepared);
        Some(if prepared.state() == current.state() {
            AgentTaskTransition::Advance {
                kind: AgentTaskAdvance::CookDelivery,
                prepared,
            }
        } else {
            AgentTaskTransition::CommitRecord { prepared }
        })
    })?;
    match committed {
        Some(record) => Ok(record),
        None => lifecycle_store.read_record(&run_id),
    }
}

/// The run state a delivery change moves its run to, if any.
///
/// A delivery that becomes unverified or rejected makes its run recoverable.
/// One that becomes verified returns a run to `Succeeded` only when the
/// recoverable state was latched by an unverified candidate (pending or
/// deferred gates) of the run's own progression: a gate failure stays a
/// permanent scar on the run, and an active candidate adoption owns its own
/// revert (homeboy#15008).
fn delivery_run_state(
    previous: Option<&CookDelivery>,
    next: Option<&CookDelivery>,
    run: &AgentTaskRunRecord,
) -> Option<RunExecutionState> {
    let next = next?;
    // A cancelled run keeps its cancellation (#16046), and a receipt that
    // leaves the delivery unchanged moves nothing.
    if run.state() == RunExecutionState::Cancelled || previous == Some(next) {
        return None;
    }
    let state = next.lifecycle().run_state?;
    // Only a durable latch can be lifted here, not a read-time classification
    // that may consult the Cook recipe outside this lifecycle store.
    (state != RunExecutionState::Succeeded
        || next.published()
        || (run.state() == RunExecutionState::CandidateRecoverable
            && previous.is_some_and(CookDelivery::is_unverified)
            && run.candidate_adoption.is_none()
            && crate::agent_task_service::live_cook_continuation(run).is_none()))
    .then_some(state)
}
