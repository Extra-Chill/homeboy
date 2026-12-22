//! Interpret restart evidence once, then project it for startup and status.

use super::*;
use crate::api_jobs::types::{DaemonActiveJobRecoveryDisposition, DaemonLinkedDurableRunState};
use crate::daemon::controller_job_driver::{self, ControllerJobExecutionOwner};

pub(crate) enum ControllerRestart {
    AdmitQueued,
    Resume { derived_checkpoint: Option<Value> },
}

/// Startup action if even the runner-exec supervisor has not taken custody.
/// Controllers always retain their own custody, including when resume is unsafe.
pub(super) enum DeadGenerationRecovery<'a> {
    Terminal,
    Controller,
    RecordedResult(JobStatus, i64),
    Remote,
    ProtectChild,
    UnverifiableChild(&'a str),
    Fail { recover_linked_result: bool },
    NeedsAttestation,
}

/// One ledger verdict for supervision, startup reconciliation and status.
/// Stale-build replacement does not depend on the verdict for any individual job.
pub(super) struct RestartDisposition {
    active: bool,
    controller_owned: bool,
    controller_resume: Option<ControllerRestart>,
    controller_pending_admission: bool,
    pub(super) child_adoption: Option<(u32, ProcessStartIdentity)>,
    ownership: JobExecutionLiveness,
    queued: bool,
    /// A queued direct runner exec startup replays from its durable request.
    direct_readmission: bool,
    remote_claim: Option<Option<u64>>,
    recorded_result: Option<(JobStatus, i64)>,
}

impl RestartDisposition {
    /// The handoff evidence reported to status and refresh. A pending reason
    /// alone is not enough to re-admit: startup needs a controller admission
    /// or a replayable exec request, and neither may have already started or
    /// been claimed.
    pub(super) fn replacement_handoff(&self) -> Option<DaemonActiveJobRecoveryDisposition> {
        use DaemonActiveJobRecoveryDisposition as Evidence;
        if self.child_adoption.is_some() {
            Some(Evidence::ChildAdoption)
        } else if self.controller_pending_admission
            || self.direct_readmission
            || self.controller_resume.is_some()
        {
            Some(Evidence::DriverRecovery)
        } else {
            None
        }
    }

    /// Whether startup can admit or resume a controller or re-adopt a child.
    pub(super) fn continues_after_restart(&self) -> bool {
        self.controller_pending_admission
            || self.controller_resume.is_some()
            || self.child_adoption.is_some()
    }

    pub(super) fn restart_failure_cause(&self) -> &'static str {
        match &self.ownership.state {
            Some(LocalChildLiveness::IdentityMismatch) => {
                "recorded child identity no longer matches"
            }
            Some(LocalChildLiveness::Unsupported(_)) => {
                "execution owner identity could not be verified"
            }
            _ if self.controller_owned => "controller driver or recoverable checkpoint unavailable",
            Some(LocalChildLiveness::Live) => "no supervisor can re-adopt the recorded child",
            Some(LocalChildLiveness::Dead) => "recorded child exited without a recoverable result",
            None => "no recorded execution identity or recoverable result",
        }
    }

    pub(super) fn child_pid(&self) -> Option<u32> {
        self.ownership.pid
    }

    pub(super) fn terminal_evidence(&self, linked_status: Option<JobStatus>) -> Option<JobStatus> {
        self.recorded_result
            .map(|(status, _)| status)
            .or(linked_status.filter(|_| self.linked_result_settles()))
    }

    /// Whether [`Self::terminal_evidence`] would answer, given only whether the
    /// linked run has a terminal result.
    fn has_terminal_evidence(&self, linked_result: bool) -> bool {
        self.recorded_result.is_some() || (linked_result && self.linked_result_settles())
    }

    /// Only the supervising driver can turn a linked attempt into its own
    /// outcome: its launcher can outlive that attempt.
    fn linked_result_settles(&self) -> bool {
        !self.ownership.driver_owned
    }

    pub(super) fn active_recovery_evidence(
        &self,
        current_lease: bool,
        in_scope: bool,
        linked_result: bool,
        linked_state: Option<DaemonLinkedDurableRunState>,
    ) -> DaemonActiveJobRecoveryDisposition {
        use DaemonActiveJobRecoveryDisposition as Evidence;
        if self.has_terminal_evidence(linked_result) {
            return Evidence::TerminalEvidence;
        }
        if let Some(handoff) = self.replacement_handoff() {
            return handoff;
        }
        match &self.ownership.state {
            Some(LocalChildLiveness::Dead)
                if self.ownership.driver_owned
                    && self.ownership.pid.is_none()
                    && !current_lease
                    && in_scope
                    && linked_state != Some(DaemonLinkedDurableRunState::Active) =>
            {
                Evidence::NeedsAttestation
            }
            Some(LocalChildLiveness::Dead) => Evidence::DeadChild,
            Some(LocalChildLiveness::IdentityMismatch) => Evidence::ReusedChildPid,
            Some(LocalChildLiveness::Live) => Evidence::ProtectedLive,
            Some(LocalChildLiveness::Unsupported(_)) => Evidence::BlockingAmbiguous,
            None if current_lease => Evidence::MissingChildIdentityRecoverable,
            None if in_scope
                && self.remote_claim.is_none()
                && (self.controller_owned || !self.queued)
                && linked_state != Some(DaemonLinkedDurableRunState::Active) =>
            {
                Evidence::NeedsAttestation
            }
            None => Evidence::BlockingAmbiguous,
        }
    }

    pub(super) fn dead_generation_recovery(&self, now: u64) -> DeadGenerationRecovery<'_> {
        use DeadGenerationRecovery as Recovery;
        if !self.active {
            return Recovery::Terminal;
        }
        if self.controller_owned {
            return Recovery::Controller;
        }
        if let Some((status, exit_code)) = self.recorded_result {
            return Recovery::RecordedResult(status, exit_code);
        }
        let recover_linked = Recovery::Fail {
            recover_linked_result: true,
        };
        if let Some(claim) = self.remote_claim {
            return if self.queued || claim.is_some_and(|expires| expires > now) {
                Recovery::Remote
            } else {
                recover_linked
            };
        }
        match &self.ownership.state {
            Some(LocalChildLiveness::Live) => Recovery::ProtectChild,
            Some(LocalChildLiveness::Dead | LocalChildLiveness::IdentityMismatch) => recover_linked,
            Some(LocalChildLiveness::Unsupported(evidence)) => {
                Recovery::UnverifiableChild(evidence)
            }
            None if self.queued => Recovery::Fail {
                recover_linked_result: false,
            },
            None => Recovery::NeedsAttestation,
        }
    }
}

impl JobStore {
    pub(super) fn restart_disposition(&self, stored: &StoredJob) -> RestartDisposition {
        self.restart_disposition_with_child_probe(stored, local_child_liveness_with_root)
    }

    pub(super) fn restart_disposition_with_child_probe(
        &self,
        stored: &StoredJob,
        inspect_child: impl Fn(&LocalChildExecution, Option<ProcessIdentityState>) -> LocalChildLiveness,
    ) -> RestartDisposition {
        let queued = stored.job.status == JobStatus::Queued;
        let active = queued || stored.job.status == JobStatus::Running;
        let controller_state = stored.controller_job.as_ref();
        let driver = controller_state
            .and_then(|state| controller_job_driver::driver(&state.job_type, state.version).ok());
        let owner =
            controller_state.and_then(|state| controller_execution_owner(state, driver.as_deref()));
        let child = active.then(|| stored.recorded_child_start()).flatten();
        let root = child.as_ref().map(|(pid, identity)| {
            process::process_identity_state_with_start_identity(*pid, None, Some(identity))
        });
        let owner_unavailable = matches!(owner, Some(ControllerJobExecutionOwner::Unavailable));
        let ownership = execution_liveness(stored, owner, &|child| inspect_child(child, root));
        let controller_resume = controller_state.and_then(|state| {
            if !active || driver.is_none() || owner_unavailable {
                return None;
            }
            if state.recovery_attempted
                && !ownership.allows_repeat_recovery(stored.local_child.is_some())
            {
                return None;
            }
            if state.checkpoint.is_some() {
                return Some(ControllerRestart::Resume {
                    derived_checkpoint: None,
                });
            }
            let checkpoint = driver
                .as_ref()?
                .recovery_checkpoint(&state.request)
                .ok()??;
            Some(ControllerRestart::Resume {
                derived_checkpoint: Some(checkpoint),
            })
        });
        // An exited root can still be recovered from its durable exit record.
        let child_adoption = child.filter(|_| {
            controller_state.is_none()
                && stored.job.status == JobStatus::Running
                && matches!(
                    root,
                    Some(ProcessIdentityState::Live | ProcessIdentityState::Dead)
                )
        });
        let controller_pending_admission = queued
            && stored.job.started_at_ms.is_none()
            && stored.job.claim_id.is_none()
            && stored.local_child.is_none()
            && stored.remote_runner.is_none()
            && driver.is_some()
            && controller_state.is_some_and(|state| {
                state.pending_admission_reason.is_some()
                    && state.execution_claim_id.is_none()
                    && !state.cancellation_requested
                    && state.checkpoint.is_none()
            });
        RestartDisposition {
            active,
            controller_owned: controller_state.is_some(),
            controller_resume,
            controller_pending_admission,
            child_adoption,
            ownership,
            queued,
            direct_readmission: stored.pending_admission_reason.is_some()
                && super::super::remote_runner::unreserved_direct_execution_runner_id(stored)
                    .is_some(),
            remote_claim: stored
                .remote_runner
                .as_ref()
                .map(|_| stored.job.claim_expires_at_ms),
            recorded_result: recovered_terminal_from_result(&stored.events),
        }
    }

    pub(crate) fn controller_restart(&self, job_id: Uuid) -> Option<ControllerRestart> {
        let stored = self
            .inner
            .lock()
            .expect("job store mutex poisoned")
            .jobs
            .get(&job_id)
            .filter(|stored| self.owns(stored) && stored.controller_job.is_some())?
            .clone();
        let restart = self.restart_disposition(&stored);
        // Pending admission precedes the resume gate, and is run through the
        // normal admission path (which validates the driver before claiming).
        if restart.controller_pending_admission {
            return Some(ControllerRestart::AdmitQueued);
        }
        restart.controller_resume
    }
}
