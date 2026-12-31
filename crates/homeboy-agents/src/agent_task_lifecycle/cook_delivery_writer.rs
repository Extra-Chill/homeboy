//! The single writer of the delivery steps in the `cook_delivery` record (#16049).
//!
//! Every Cook delivery step (promotion, finalization, delivery blockers and
//! publication pushes) commits through
//! [`record_cook_delivery`]. The step records its artifact in the record it
//! read; the writer projects the delivery facts from the result, stores both
//! in that sealed field with the Cook status the delivery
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
        &SealedWrite,
    ) -> Option<CookDeliveryCommit>,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let (record, changed) = lifecycle_store.with_store_lock(|| {
        let committed = lifecycle_store.transition_when(&run_id, |current, write| {
            let mut prepared = current.clone();
            let previous = current.cook_delivery().delivery();
            let mut draft = CookDeliveryDraft {
                artifacts: current.cook_delivery().artifacts().clone(),
                recorded: previous.clone(),
            };
            let commit = record_step(&mut prepared, &mut draft, write)?;
            let delivery = CookDelivery::project(&draft.artifacts, draft.recorded.as_ref());
            let recorded = current.cook_delivery();
            let mut next = recorded.clone();
            next.store(delivery.as_ref(), &draft.artifacts);
            if next != *recorded {
                *prepared.cook_delivery_mut(write) = next;
            }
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
        let Some(record) = committed else {
            return Ok::<_, Error>((lifecycle_store.read_record(&run_id)?, false));
        };
        if let Some(cook_id) = record.cook_id().filter(|id| *id != run_id) {
            super::lifecycle_ops::project_cook_root_locked(
                lifecycle_store,
                cook_id,
                &record,
                None,
            )?;
        }
        Ok((record, true))
    })?;
    if changed {
        lifecycle_store.project_terminal_record_after_unlock(&run_id)?;
    }
    Ok(record)
}

/// The run state a delivery change moves its run to, if any.
///
/// A delivery that becomes unverified or rejected makes its run recoverable.
/// A passing verdict releases a pending or deferred verification latch.
/// A gate-rejected run stays recoverable until publication commits; an active
/// candidate adoption owns its own revert.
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
    // Only a durable latch can be lifted here, not a read-time classification.
    (state != RunExecutionState::Succeeded
        || next.published()
        || (run.state() == RunExecutionState::CandidateRecoverable
            && previous.is_some_and(CookDelivery::is_unverified)
            && run.candidate_adoption().is_none()
            && crate::agent_task_service::live_cook_continuation(run).is_none()))
    .then_some(state)
}
