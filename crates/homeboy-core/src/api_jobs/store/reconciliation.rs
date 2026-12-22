//! Daemon-lease reconciliation and recovery for `JobStore`.
//!
//! Split from the `api_jobs::store` god file: active-job recovery evidence,
//! dead-generation startup reconciliation, operator-attested absence, and
//! terminal-evidence reconciliation. Implemented as a second `impl JobStore`
//! block over the same type; `use super::*` inherits the parent module's local
//! helper types/functions and its private `JobStore` fields remain reachable.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::Ordering;

use uuid::Uuid;

use super::super::agent_task_terminal_recovery::{
    linked_durable_runs, recovered_terminal_agent_task_job,
};
use super::super::persistence::{
    apply_event_retention, stale_after_restart_classification, timestamp_ms,
};
use super::super::types::{
    DaemonActiveJobRecoveryDisposition, DaemonActiveJobRecoveryEvidence, DaemonLeaseJobDiagnostics,
    Job, JobEvent, JobEventKind, JobStatus,
};
use super::restart_disposition::{DeadGenerationRecovery, RestartDisposition};
use super::JobStore;
use super::*;
use crate::api_jobs::types::DaemonLinkedDurableRunState;
use crate::error::{Error, Result};

/// One active job's recovery verdict. `R` is what the caller reads from a
/// linked run's persisted terminal result.
struct ActiveJobRecovery<R> {
    stored: StoredJob,
    restart: RestartDisposition,
    linked_run_id: Option<String>,
    linked_run_state: Option<DaemonLinkedDurableRunState>,
    linked_result: Option<R>,
    disposition: DaemonActiveJobRecoveryDisposition,
}

impl JobStore {
    /// Settle durable cancellation requests only when driver ownership is proven dead.
    pub fn reconcile_controller_cancellations(&self) -> Result<()> {
        self.durable_transaction(|inner| {
            let pending: Vec<_> = inner
                .jobs
                .iter()
                .filter_map(|(id, stored)| {
                    let controller = stored.controller_job.as_ref()?;
                    let ownership = stored_job_execution_liveness(stored, &local_child_liveness);
                    (!stored.job.status.is_terminal()
                        && controller.cancellation_requested
                        && ownership.driver_owned
                        && ownership.pid.is_some()
                        && matches!(
                            ownership.state,
                            Some(LocalChildLiveness::Dead | LocalChildLiveness::IdentityMismatch)
                        ))
                    .then(|| {
                        (
                            *id,
                            controller
                                .cancellation_reason
                                .clone()
                                .unwrap_or_else(|| "controller job cancellation requested".into()),
                        )
                    })
                })
                .collect();
            for (id, reason) in pending {
                self.request_controller_cancellation_locked(inner, id, reason, false)?;
            }
            Ok(())
        })
    }

    /// Adopt every non-terminal pre-scope controller at startup.
    /// The caller holds the exclusive daemon owner lock: all current daemons
    /// stamp scopes, so no pre-scope owner can still be alive, regardless of lease.
    pub fn adopt_scopeless_controller_jobs(&self) -> Result<()> {
        let Some(scope) = self.daemon_scope.as_ref() else {
            return Ok(());
        };
        self.durable_transaction(|inner| {
            for stored in inner.jobs.values_mut().filter(|stored| {
                stored.daemon_scope.is_none()
                    && stored.controller_job.is_some()
                    && !stored.job.status.is_terminal()
            }) {
                let controller = stored.controller_job.as_ref().expect("controller exists");
                let invalid = crate::daemon::controller_job_driver::driver(
                    &controller.job_type,
                    controller.version,
                )
                .map_err(|_| "controller_driver_missing")
                .and_then(|driver| {
                    driver
                        .execution_owner(&controller.request, controller.checkpoint.as_ref())
                        .map_err(|_| "controller_request_invalid")
                });
                stored.daemon_scope = Some(scope.clone());
                let now = timestamp_ms();
                let reason = if let Err(reason) = invalid {
                    stored.job.status = JobStatus::Failed;
                    stored.job.finished_at_ms = Some(now);
                    stored.job.stale_reason = Some(reason.into());
                    reason
                } else {
                    "controller_adopted_after_owner_death"
                };
                stored.job.updated_at_ms = now;
                let sequence = self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                stored.events.push(JobEvent {
                    sequence,
                    job_id: stored.job.id,
                    kind: JobEventKind::Status,
                    timestamp_ms: now,
                    message: Some("scope-less controller adopted after owner death".into()),
                    data: Some(serde_json::json!({
                        "reason": reason,
                        "status": stored.job.status,
                        "daemon_lease_id": stored.job.daemon_lease_id,
                    })),
                });
                apply_event_retention(&mut stored.events, self.event_retention_limit());
                stored.job.event_count = stored.events.len();
            }
            Ok(())
        })
    }

    /// Other daemon scopes with active jobs in the shared ledger.
    pub(crate) fn foreign_active_scopes(&self) -> Vec<DaemonScope> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let mut scopes = inner
            .jobs
            .values()
            .filter(|stored| !stored.job.status.is_terminal() && !self.owns(stored))
            .filter_map(|stored| stored.daemon_scope.clone())
            .collect::<Vec<_>>();
        scopes.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        scopes.dedup();
        scopes
    }

    /// Move every active job of `from`, with its pending terminal custody, into
    /// this store's scope. The jobs keep their dead lease, so this daemon's
    /// dead-generation recovery selects them next.
    ///
    /// The caller holds `from`'s daemon owner lock for the whole call and has
    /// proven that no daemon serves that scope.
    pub(crate) fn adopt_scope_jobs(&self, from: &DaemonScope) -> Result<Vec<Uuid>> {
        let Some(scope) = self.daemon_scope.as_ref() else {
            return Ok(Vec::new());
        };
        self.durable_transaction(|inner| {
            let mut adopted = inner
                .jobs
                .values()
                .filter(|stored| {
                    !stored.job.status.is_terminal() && stored.daemon_scope.as_ref() == Some(from)
                })
                .map(|stored| stored.job.id)
                .collect::<Vec<_>>();
            adopted.sort();
            if adopted.is_empty() {
                return Ok(adopted);
            }
            // Custody moves first: if the job commit fails, the jobs still
            // name `from` and the next pass repeats both.
            if let Some(persistence) = &self.persistence {
                let guard = persistence.connection()?;
                let connection = guard.as_ref().expect("initialized store connection");
                for table in ["controller_completions", "step_terminal_deliveries"] {
                    connection
                        .execute(
                            &format!(
                                "UPDATE {table} SET payload = json_set(payload, '$.daemon_scope', ?1)
                                 WHERE (CASE WHEN json_valid(payload) THEN json_extract(payload, '$.daemon_scope') END) = ?2"
                            ),
                            [scope.as_str(), from.as_str()],
                        )
                        .map_err(|error| {
                            Error::internal_io(
                                error.to_string(),
                                Some(format!("adopt daemon scope custody in {table}")),
                            )
                        })?;
                }
            }
            for job_id in &adopted {
                let stored = inner.jobs.get_mut(job_id).expect("selected job exists");
                stored.daemon_scope = Some(scope.clone());
                let data = serde_json::json!({
                    "reason": "daemon_scope_adopted_after_owner_death",
                    "status": stored.job.status,
                    "from_scope": from,
                    "daemon_lease_id": stored.job.daemon_lease_id,
                });
                Self::append_event_already_locked(
                    self,
                    inner,
                    *job_id,
                    JobEventKind::Status,
                    Some("job adopted from a daemon scope whose daemon is gone".to_string()),
                    Some(data),
                )?;
            }
            Ok(adopted)
        })
    }

    /// Overlap requires a controller this store can advance, not merely a
    /// nonterminal row in the shared ledger. Unowned work requires repair.
    pub(crate) fn controller_instance_activity(&self, instance: &str) -> Result<Option<bool>> {
        let Some(job) = self.controller_job_for_key(instance) else {
            return Ok(None);
        };
        if job.status.is_terminal() {
            return Ok(Some(false));
        }
        let advanceable = {
            let inner = self.inner.lock().expect("job store mutex poisoned");
            inner.jobs.get(&job.id).is_some_and(|stored| {
                self.owns(stored)
                    && !matches!(
                        stored_job_execution_liveness(stored, &local_child_liveness).state,
                        Some(LocalChildLiveness::Unsupported(_))
                    )
            })
        };
        if advanceable {
            return Ok(Some(true));
        }
        Err(Error::validation_invalid_argument(
            "instance",
            "cadence blocked by an instance this daemon cannot advance; owner reconciliation required",
            Some(instance.to_string()),
            None,
        ))
    }

    /// Read active-job recovery evidence without reconciling or persisting jobs.
    /// Typed execution-owner identity is authoritative; legacy progress payloads are
    /// intentionally not used to infer ownership. A terminal linked durable run
    /// proves absence for a generic handoff, but driver-owned supervision must
    /// collect its own outcome: its launcher may outlive a linked attempt.
    ///
    /// Only jobs this store's daemon answers for are reported; see
    /// [`Self::answers_for`]. `current_lease_id` is the lease of the daemon
    /// serving right now, if one is.
    pub fn active_daemon_job_recovery_evidence(
        &self,
        current_lease_id: Option<&str>,
    ) -> Vec<DaemonActiveJobRecoveryEvidence> {
        let mut evidence = self
            .active_job_recoveries(current_lease_id, |run_id| {
                recovered_terminal_agent_task_job(run_id).map(|recovered| recovered.status)
            })
            .into_iter()
            .map(|recovery| {
                let job = recovery.stored.job;
                DaemonActiveJobRecoveryEvidence {
                    job_id: job.id,
                    operation: job.operation,
                    status: job.status,
                    daemon_lease_id: job.daemon_lease_id,
                    created_at_ms: job.created_at_ms,
                    updated_at_ms: job.updated_at_ms,
                    started_at_ms: job.started_at_ms,
                    terminal_evidence: recovery.restart.terminal_evidence(recovery.linked_result),
                    child_pid: recovery.restart.child_pid(),
                    child_started_at: None,
                    controller_owned: recovery.stored.controller_job.is_some(),
                    linked_durable_run_id: recovery.linked_run_id,
                    linked_durable_run_state: recovery.linked_run_state,
                    linked_durable_run_terminal_status: recovery.linked_result,
                    disposition: recovery.disposition,
                }
            })
            .collect::<Vec<_>>();
        evidence.sort_by_key(|job| (job.created_at_ms, job.job_id));
        evidence
    }

    /// How many active jobs protect this daemon from being replaced: the
    /// [`Self::active_daemon_job_recovery_evidence`] dispositions, counted from
    /// linked run states alone. Daemon health polls this, so it never loads a
    /// linked run's result.
    pub(crate) fn jobs_blocking_daemon_replacement(&self, current_lease_id: Option<&str>) -> usize {
        self.active_job_recoveries(current_lease_id, |_| Some(()))
            .iter()
            .filter(|recovery| recovery.disposition.blocks_daemon_replacement())
            .count()
    }

    /// Classify every active job this store's daemon answers for. Linked run
    /// states are read together, once per run; `read_result` is asked once for
    /// each run whose terminal result is persisted, and for no other.
    fn active_job_recoveries<R: Copy>(
        &self,
        current_lease_id: Option<&str>,
        read_result: impl Fn(&str) -> Option<R>,
    ) -> Vec<ActiveJobRecovery<R>> {
        // Copy the active in-scope jobs and release the store before reading
        // linked durable runs: that reads other stores and is slow, and
        // holding the store across it stalls every request (#18197).
        let active: Vec<StoredJob> = {
            let inner = self.inner.lock().expect("job store mutex poisoned");
            inner
                .jobs
                .values()
                .filter(|stored| {
                    matches!(stored.job.status, JobStatus::Queued | JobStatus::Running)
                })
                // A job stamped with another daemon scope is that daemon's
                // work in the shared ledger (#16104), even when this scope has
                // no lease yet. Scope-less records keep the lease rule.
                .filter(
                    |stored| match (self.daemon_scope.as_ref(), stored.daemon_scope.as_ref()) {
                        (Some(own), Some(job_scope)) => own == job_scope,
                        _ => true,
                    },
                )
                .cloned()
                .collect()
        };
        let linked_run_ids: BTreeSet<String> = active
            .iter()
            .filter_map(stored_job_durable_run_id)
            .collect();
        let linked_run_ids: Vec<&str> = linked_run_ids.iter().map(String::as_str).collect();
        let linked_runs: HashMap<String, (DaemonLinkedDurableRunState, Option<R>)> =
            linked_durable_runs(&linked_run_ids)
                .into_iter()
                .map(|(run_id, run)| {
                    let result = run
                        .has_terminal_result
                        .then(|| read_result(&run_id))
                        .flatten();
                    (run_id, (run.state, result))
                })
                .collect();
        active
            .into_iter()
            .filter_map(|stored| {
                let restart = self.restart_disposition(&stored);
                let linked_run_id = stored_job_durable_run_id(&stored);
                let linked = linked_run_id
                    .as_ref()
                    .and_then(|run_id| linked_runs.get(run_id));
                let linked_run_state = linked.map(|(state, _)| *state);
                let linked_result = linked.and_then(|(_, result)| *result);
                let lease_id = stored.job.daemon_lease_id.as_deref();
                let disposition = restart.active_recovery_evidence(
                    current_lease_id.is_some() && lease_id == current_lease_id,
                    self.owns(&stored),
                    linked_result.is_some(),
                    linked_run_state,
                );
                // A dead generation's in-scope job awaiting attestation is
                // this scope's to attest whatever its lease (#17429).
                if disposition != DaemonActiveJobRecoveryDisposition::NeedsAttestation
                    && !self.answers_for(lease_id)
                {
                    return None;
                }
                Some(ActiveJobRecovery {
                    stored,
                    restart,
                    linked_run_id,
                    linked_run_state,
                    linked_result,
                    disposition,
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn active_daemon_job_recovery_evidence_with_linked_durable_run_resolver(
        &self,
        current_lease_id: Option<&str>,
        resolve_linked: impl Fn(&StoredJob) -> LinkedDurableRunResolution,
    ) -> Vec<DaemonActiveJobRecoveryEvidence> {
        let mut evidence = self.active_daemon_job_recovery_evidence(current_lease_id);
        let inner = self.inner.lock().expect("job store mutex poisoned");
        for item in &mut evidence {
            let Some(stored) = inner.jobs.get(&item.job_id) else {
                continue;
            };
            match resolve_linked(stored) {
                LinkedDurableRunResolution::None => {}
                LinkedDurableRunResolution::Active(run_id) => {
                    item.linked_durable_run_id = Some(run_id);
                    item.linked_durable_run_state = Some(DaemonLinkedDurableRunState::Active);
                    item.disposition = DaemonActiveJobRecoveryDisposition::BlockingAmbiguous;
                }
                LinkedDurableRunResolution::Unresolved(run_id) => {
                    item.linked_durable_run_id = Some(run_id);
                    item.linked_durable_run_state = Some(DaemonLinkedDurableRunState::Unresolved);
                    item.disposition = DaemonActiveJobRecoveryDisposition::BlockingAmbiguous;
                }
            }
        }
        evidence
    }

    /// Reconcile every active job of a dead daemon generation in this store's
    /// scope: each in-scope job whose lease is not `current_lease_id`.
    ///
    /// The caller holds the daemon owner lock. Only the lock holder writes the
    /// lease, so while it is held every other lease in this scope belongs to a
    /// generation that is gone, whether or not its `state.json` survived. Jobs
    /// of another scope in the shared ledger are never selected.
    ///
    /// Preserve jobs that can continue, settle retained outcomes, and fail jobs
    /// the successor cannot recover. Remote claims keep their own custody.
    pub fn reconcile_dead_generation_jobs(
        &self,
        current_lease_id: &str,
    ) -> Result<DaemonLeaseJobDiagnostics> {
        self.reconcile_dead_generation_jobs_with_local_child_liveness(
            current_lease_id,
            local_child_liveness_with_root,
            recovered_terminal_agent_task_result,
        )
    }

    /// Active in-scope jobs stamped with a lease other than `current_lease_id`:
    /// while the caller holds the owner lock, these are dead generations' work.
    pub(crate) fn active_dead_generation_job_ids(
        &self,
        current_lease_id: &str,
    ) -> std::collections::BTreeSet<Uuid> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        inner
            .jobs
            .values()
            .filter(|stored| {
                matches!(stored.job.status, JobStatus::Queued | JobStatus::Running)
                    && self.owns(stored)
                    && stored.job.daemon_lease_id.as_deref() != Some(current_lease_id)
            })
            .map(|stored| stored.job.id)
            .collect()
    }

    /// Terminalize exactly `job_ids` on an operator's attestation that their
    /// workload is gone. Each job must be active, in this store's scope, owned
    /// by a dead generation (any lease other than `live_lease_id`, which the
    /// caller proves by holding or probing the owner lock), and have no recorded
    /// execution identity that could contradict the attestation: one that is
    /// live or cannot be verified. A driver-owned job with no external process
    /// ran inside its daemon, so the dead generation is itself the proof. Any
    /// failed check refuses the whole set; the attestation is persisted on
    /// every job.
    pub fn attest_dead_generation_jobs_absent(
        &self,
        live_lease_id: Option<&str>,
        job_ids: &[Uuid],
    ) -> Result<Vec<Uuid>> {
        let attested = job_ids
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        if attested.is_empty() || attested.len() != job_ids.len() {
            return Err(Error::validation_invalid_argument(
                "attest_absent",
                "--attest-absent requires a non-empty set of unique job IDs",
                None,
                None,
            ));
        }
        self.durable_transaction(|inner| {
            for job_id in &attested {
                let refuse = |reason: String| {
                    Err(Error::validation_invalid_argument(
                        "attest_absent",
                        format!("refusing the attested job set: job `{job_id}` {reason}"),
                        Some(job_id.to_string()),
                        None,
                    ))
                };
                let stored = match self.read_stored_job(inner, *job_id, false) {
                    Ok(stored) => stored,
                    Err(_) => return refuse("does not exist".to_string()),
                };
                if !matches!(stored.job.status, JobStatus::Queued | JobStatus::Running) {
                    return refuse("is not active".to_string());
                }
                if !self.owns(&stored) {
                    return refuse("belongs to another daemon scope".to_string());
                }
                if live_lease_id.is_some() && stored.job.daemon_lease_id.as_deref() == live_lease_id
                {
                    return refuse("belongs to the live daemon generation".to_string());
                }
                let execution = stored_job_execution_liveness(&stored, &local_child_liveness);
                let unproven = match execution.state {
                    None
                    | Some(LocalChildLiveness::Dead | LocalChildLiveness::IdentityMismatch) => None,
                    Some(LocalChildLiveness::Live) => Some("live".to_string()),
                    Some(LocalChildLiveness::Unsupported(evidence)) => {
                        Some(format!("unverifiable ({evidence})"))
                    }
                };
                if let Some(state) = unproven {
                    let pid = execution.pid.map_or_else(
                        || "with no recorded pid".to_string(),
                        |pid| format!("pid {pid}"),
                    );
                    return refuse(format!(
                        "has a recorded child identity that is not proven gone: {pid} is {state}"
                    ));
                }
            }
            let now = timestamp_ms();
            for job_id in &attested {
                // The attestation also covers work a linked durable run may
                // still own elsewhere; record that link so the evidence shows
                // exactly what was vouched for (#15556).
                let linked_durable_run = inner
                    .jobs
                    .get(job_id)
                    .and_then(stored_job_durable_run_id)
                    .map(|run_id| {
                        let state =
                            super::super::agent_task_terminal_recovery::linked_durable_run_state(
                                &run_id,
                            );
                        serde_json::json!({ "run_id": run_id, "state": state })
                    });
                let Some(stored) = inner.jobs.get_mut(job_id) else {
                    continue;
                };
                if !matches!(stored.job.status, JobStatus::Queued | JobStatus::Running) {
                    continue;
                }
                stored.job.status = JobStatus::Failed;
                stored.job.updated_at_ms = now;
                stored.job.finished_at_ms = Some(now);
                stored.job.stale_reason = Some(
                    "daemon generation died; operator attested its workload absent".to_string(),
                );
                let data = serde_json::json!({
                    "status": JobStatus::Failed,
                    "reason": "operator_attested_workload_absent_after_daemon_death",
                    "retryable": true,
                    "daemon_lease_id": stored.job.daemon_lease_id,
                    "operator_confirmed_workload_processes_absent": true,
                    "attested_job_ids": attested,
                    "linked_durable_run": linked_durable_run,
                });
                for (kind, message) in [
                    (
                        JobEventKind::Error,
                        "daemon generation died and no live execution identity is recorded",
                    ),
                    (
                        JobEventKind::Status,
                        "job marked failed after operator attested its workload absent",
                    ),
                ] {
                    let sequence = self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                    stored.events.push(JobEvent {
                        sequence,
                        job_id: *job_id,
                        kind,
                        timestamp_ms: now,
                        message: Some(message.to_string()),
                        data: Some(data.clone()),
                    });
                }
                apply_event_retention(&mut stored.events, self.event_retention_limit());
                stored.job.event_count = stored.events.len();
            }
            Ok(attested.iter().copied().collect())
        })
    }

    /// Reconcile only active jobs whose durable terminal evidence proves no
    /// workload remains: their linked durable run already reached a terminal
    /// state, or their own event log recorded a terminal result. This
    /// deliberately does not inspect, stop, or alter live children, so it is
    /// safe when a daemon's aggregate count includes both stale handoffs and
    /// genuine work.
    /// Reconcile active jobs whose durable terminal evidence proves no workload
    /// remains. Driver-owned jobs are normally left to their driver, but a job
    /// that is still queued and never started has no execution at all: no
    /// child, no checkpoint, no start time. It cannot hold a workload, so its
    /// linked run's terminal evidence retires it too. Otherwise such a job,
    /// left on a draining daemon generation that no longer schedules queued
    /// work, blocks that generation's stop forever (and with it every daemon
    /// upgrade handoff).
    pub fn reconcile_terminal_linked_daemon_jobs(&self) -> Result<Vec<Uuid>> {
        self.reconcile_terminal_linked_daemon_jobs_with_resolver(
            recovered_terminal_agent_task_evidence,
        )
    }

    pub(crate) fn reconcile_terminal_linked_daemon_jobs_with_resolver(
        &self,
        resolve_terminal: impl Fn(&StoredJob) -> Option<RecoveredTerminalJob>,
    ) -> Result<Vec<Uuid>> {
        let candidates = {
            let inner = self.inner.lock().expect("job store mutex poisoned");
            inner
                .jobs
                .values()
                .filter(|stored| {
                    matches!(stored.job.status, JobStatus::Queued | JobStatus::Running)
                        && self.owns(stored)
                })
                .filter(|stored| {
                    never_started(stored)
                        || !stored_job_execution_liveness(stored, &local_child_liveness)
                            .driver_owned
                })
                // A recovery step admitted against a terminal run must stay
                // queued until admitted and then run; that run's terminal
                // state is its premise, not its outcome (#19380).
                .filter(|stored| !allows_terminal_linked_run(stored))
                .cloned()
                .collect::<Vec<_>>()
        };

        let mut reconciled = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let Some(result) = resolve_terminal(&candidate) else {
                continue;
            };
            let job_id = candidate.job.id;
            let now = timestamp_ms();
            self.durable_transaction(|inner| {
                let Some(stored) = inner.jobs.get_mut(&job_id) else {
                    return Ok(());
                };
                if !matches!(stored.job.status, JobStatus::Queued | JobStatus::Running) {
                    return Ok(());
                }
                stored.job.status = result.status;
                stored.job.updated_at_ms = now;
                stored.job.finished_at_ms = Some(now);
                stored.job.stale_reason = None;
                for artifact in result.artifacts {
                    if !stored
                        .job
                        .artifacts
                        .iter()
                        .any(|existing| existing.id == artifact.id)
                    {
                        stored.job.artifacts.push(artifact);
                    }
                }
                reconciled.push(job_id);
                Ok(())
            })?;
        }
        Ok(reconciled)
    }

    #[cfg(test)]
    pub(crate) fn reconcile_dead_generation_jobs_with_child_liveness(
        &self,
        current_lease_id: &str,
        pid_is_alive: impl Fn(u32) -> bool,
    ) -> Result<DaemonLeaseJobDiagnostics> {
        self.reconcile_dead_generation_jobs_with_child_liveness_and_terminal_result(
            current_lease_id,
            pid_is_alive,
            recovered_terminal_agent_task_result,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_child_identity(
        &self,
        job_id: Uuid,
        pid: u32,
        _started_at: String,
    ) -> Result<Job> {
        self.reserve_local_child_at_with_runner_capacity(
            job_id,
            crate::api_jobs::timestamp_ms(),
            None,
        )
        .map(|_| ())?;
        self.start_with_reserved_child_identity(
            job_id,
            pid,
            None,
            LocalChildStartDiscriminator::Unsupported {
                evidence: "legacy test child identity".to_string(),
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn reconcile_dead_generation_jobs_with_child_liveness_and_terminal_result(
        &self,
        current_lease_id: &str,
        pid_is_alive: impl Fn(u32) -> bool,
        terminal_child_result: impl Fn(&StoredJob) -> Option<RecoveredTerminalJob>,
    ) -> Result<DaemonLeaseJobDiagnostics> {
        self.reconcile_dead_generation_jobs_with_local_child_liveness(
            current_lease_id,
            |child, _root| match child.process.as_ref() {
                Some(process) if pid_is_alive(process.pid) => LocalChildLiveness::Live,
                Some(_) => LocalChildLiveness::Dead,
                None => LocalChildLiveness::Unsupported(
                    "test liveness probe cannot establish a reserved child identity".to_string(),
                ),
            },
            terminal_child_result,
        )
    }

    fn reconcile_dead_generation_jobs_with_local_child_liveness(
        &self,
        current_lease_id: &str,
        inspect_local_child: impl Fn(
            &LocalChildExecution,
            Option<ProcessIdentityState>,
        ) -> LocalChildLiveness,
        terminal_child_result: impl Fn(&StoredJob) -> Option<RecoveredTerminalJob>,
    ) -> Result<DaemonLeaseJobDiagnostics> {
        self.durable_transaction(|inner| {
        let mut diagnostics = DaemonLeaseJobDiagnostics::default();
        let mut selected = inner
            .jobs
            .values()
            .filter(|stored| {
                matches!(stored.job.status, JobStatus::Queued | JobStatus::Running)
                    && self.owns(stored)
                    && stored.job.daemon_lease_id.as_deref() != Some(current_lease_id)
            })
            .map(|stored| stored.job.id)
            .collect::<Vec<_>>();
        selected.sort();
        let now = timestamp_ms();
        for job_id in selected {
            let stored = inner.jobs.get_mut(&job_id).expect("selected job exists");
            let restart = self.restart_disposition_with_child_probe(stored, &inspect_local_child);
            let recovery = restart.dead_generation_recovery(now);
            diagnostics.matching_job_ids.push(job_id);
            match recovery {
                DeadGenerationRecovery::Terminal => continue,
                DeadGenerationRecovery::Controller if restart.continues_after_restart() => {
                    diagnostics.preserved_controller_job_ids.push(job_id);
                    continue;
                }
                DeadGenerationRecovery::Remote => {
                    diagnostics.preserved_remote_job_ids.push(job_id);
                    continue;
                }
                DeadGenerationRecovery::ProtectChild if restart.continues_after_restart() => {
                    diagnostics.protected_job_ids.push(job_id);
                    continue;
                }
                _ => {}
            }
            let dead_lease_id = stored.job.daemon_lease_id.clone();
            if let DeadGenerationRecovery::RecordedResult(status, exit_code) = recovery {
                stored.job.status = status;
                stored.job.updated_at_ms = now;
                stored.job.finished_at_ms = Some(now);
                stored.job.stale_reason = None;
                let sequence = self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                stored.events.push(JobEvent {
                    sequence,
                    job_id,
                    kind: JobEventKind::Status,
                    timestamp_ms: now,
                    message: Some(
                        "job terminal status recovered from recorded result after dead daemon lease"
                            .to_string(),
                    ),
                    data: Some(serde_json::json!({
                        "status": status,
                        "reason": "recovered_after_dead_daemon_lease",
                        "exit_code": exit_code,
                        "daemon_lease_id": dead_lease_id,
                    })),
                });
                apply_event_retention(&mut stored.events, self.event_retention_limit());
                stored.job.event_count = stored.events.len();
                continue;
            }
            let recovered = match recovery {
                DeadGenerationRecovery::Fail { recover_linked_result: true }
                | DeadGenerationRecovery::NeedsAttestation => terminal_child_result(stored),
                _ => None,
            };
            if let Some(recovered) = recovered {
                stored.job.status = recovered.status;
                stored.job.updated_at_ms = now;
                stored.job.finished_at_ms = Some(now);
                stored.job.stale_reason = None;
                for artifact in recovered.artifacts {
                    if !stored
                        .job
                        .artifacts
                        .iter()
                        .any(|existing| existing.id == artifact.id)
                    {
                        stored.job.artifacts.push(artifact);
                    }
                }
                let sequence = self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                stored.events.push(JobEvent {
                    sequence,
                    job_id,
                    kind: JobEventKind::Status,
                    timestamp_ms: now,
                    message: Some(format!(
                        "job terminal status recovered from linked durable run `{}` after dead daemon lease",
                        recovered.run_id
                    )),
                    data: Some(serde_json::json!({
                        "status": recovered.status,
                        "reason": "recovered_after_dead_daemon_lease",
                        "daemon_lease_id": dead_lease_id,
                        "child_terminal_result": recovered.terminal_result,
                    })),
                });
                apply_event_retention(&mut stored.events, self.event_retention_limit());
                stored.job.event_count = stored.events.len();
                continue;
            }
            let cause = restart.restart_failure_cause();
            let reason = match recovery {
                DeadGenerationRecovery::UnverifiableChild(evidence) => {
                    format!("job cannot continue after daemon restart: {cause}: {evidence}")
                }
                _ => format!("job cannot continue after daemon restart: {cause}"),
            };
            stored.job.status = JobStatus::Failed;
            stored.job.updated_at_ms = now;
            stored.job.finished_at_ms = Some(now);
            stored.job.stale_reason = Some(reason.clone());
            let classification = stale_after_restart_classification(stored);
            for (kind, message, data) in [
                (
                    JobEventKind::Error,
                    reason,
                    serde_json::json!({
                        "reason": "dead_daemon_lease",
                        "classification": classification,
                        "cause": cause,
                        "daemon_lease_id": dead_lease_id,
                    }),
                ),
                (
                    JobEventKind::Status,
                    "job marked failed after dead daemon lease".to_string(),
                    serde_json::json!({
                        "status": JobStatus::Failed,
                        "reason": "dead_daemon_lease",
                        "daemon_lease_id": dead_lease_id,
                    }),
                ),
            ] {
                let sequence = self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                stored.events.push(JobEvent {
                    sequence,
                    job_id,
                    kind,
                    timestamp_ms: now,
                    message: Some(message),
                    data: Some(data),
                });
            }
            apply_event_retention(&mut stored.events, self.event_retention_limit());
            stored.job.event_count = stored.events.len();
        }
        diagnostics.protected_job_ids.sort();
        diagnostics.preserved_remote_job_ids.sort();
        diagnostics.preserved_controller_job_ids.sort();
        diagnostics.needs_attestation_job_ids.sort();
        Ok(diagnostics)
        })
    }

    /// Whether this store's daemon executes a job stamped with `job_lease_id`.
    ///
    /// Every daemon running as one Unix user opens the same HOME-scoped
    /// ledger, whatever its `HOMEBOY_DAEMON_STATE_DIR` (#16089). The executing
    /// daemon stamps its lease on each job it creates or claims, so a job
    /// stamped with another lease is another daemon's work: it cannot occupy
    /// this daemon's capacity, and replacing this daemon cannot interrupt it.
    /// An unstamped record has no proven owner and stays counted. A store
    /// without a lease (CLI inspection) projects the whole ledger.
    pub(crate) fn executes_lease(&self, job_lease_id: Option<&str>) -> bool {
        match (self.daemon_lease_id.as_deref(), job_lease_id) {
            (Some(own), Some(job)) => own == job,
            _ => true,
        }
    }

    /// Whether this store's daemon answers for a job stamped with
    /// `job_lease_id` in the shared ledger (#16089): its own lease, or an
    /// unstamped record with no proven owner. A state dir with no lease
    /// answers only for unstamped records: it cannot own a job another daemon
    /// stamped, even one that predates scope stamps (#16798).
    fn answers_for(&self, job_lease_id: Option<&str>) -> bool {
        match self.daemon_lease_id.as_deref() {
            Some(own) => job_lease_id.is_none_or(|job| job == own),
            None => job_lease_id.is_none(),
        }
    }

    /// This daemon's typed live-job ownership snapshot; see
    /// [`Self::executes_lease`]. The full ledger stays available through
    /// [`Self::list`] for operator inventory.
    pub(crate) fn active_runner_jobs(&self) -> Vec<super::super::types::ActiveRunnerJobSummary> {
        let now = timestamp_ms();
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let mut jobs: Vec<super::super::types::ActiveRunnerJobSummary> = inner
            .jobs
            .values()
            .filter(|stored| matches!(stored.job.status, JobStatus::Queued | JobStatus::Running))
            .filter(|stored| self.executes_lease(stored.job.daemon_lease_id.as_deref()))
            .map(|stored| {
                let re_adoptable = self
                    .restart_disposition(stored)
                    .replacement_handoff()
                    .is_some_and(|handoff| !handoff.blocks_daemon_replacement());
                stored
                    .remote_runner
                    .as_ref()
                    .map(|remote| {
                        super::super::summary::active_runner_job_summary(
                            &stored.job,
                            &remote.envelope,
                            now,
                            re_adoptable,
                        )
                    })
                    .or_else(|| {
                        stored.local_runner.as_ref().map(|local| {
                            super::super::summary::active_local_runner_job_summary(
                                &stored.job,
                                local,
                                now,
                                re_adoptable,
                            )
                        })
                    })
                    .unwrap_or_else(|| {
                        super::super::summary::active_daemon_job_summary(
                            &stored.job,
                            now,
                            re_adoptable,
                        )
                    })
            })
            .collect();
        jobs.sort_by_key(|job| (job.started_at_ms, job.job_id.clone()));
        jobs
    }

    /// The active execution admitted under a caller-owned transport submission
    /// key. Capacity reservations use the same key but must be consumed rather
    /// than returned as the accepted execution.
    pub(crate) fn active_execution_job_for_admission_idempotency_key(
        &self,
        idempotency_key: &str,
    ) -> Option<Job> {
        if idempotency_key.trim().is_empty() {
            return None;
        }
        let inner = self.inner.lock().expect("job store mutex poisoned");
        inner
            .jobs
            .values()
            .filter(|stored| matches!(stored.job.status, JobStatus::Queued | JobStatus::Running))
            .filter(|stored| stored.job.operation != "runner.admission")
            .filter(|stored| stored.admission_idempotency_key.as_deref() == Some(idempotency_key))
            .min_by_key(|stored| (stored.job.created_at_ms, stored.job.id))
            .map(|stored| stored.job.clone())
    }

    pub(crate) fn stale_runner_jobs(&self) -> Vec<super::super::types::ActiveRunnerJobSummary> {
        let now = timestamp_ms();
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let entries = self
            .jobs_with_history(&inner, super::sql_store::TerminalJobs::StaleRunner)
            .unwrap_or_else(|_| inner.jobs.clone());
        let mut jobs: Vec<super::super::types::ActiveRunnerJobSummary> = entries
            .values()
            .filter(|stored| {
                stored.job.status == JobStatus::Failed && stored.job.stale_reason.is_some()
            })
            .filter(|stored| self.executes_lease(stored.job.daemon_lease_id.as_deref()))
            .filter_map(|stored| {
                let envelope = &stored.remote_runner.as_ref()?.envelope;
                Some(super::super::summary::active_runner_job_summary(
                    &stored.job,
                    envelope,
                    now,
                    false,
                ))
            })
            .collect();
        jobs.sort_by_key(|job| (job.updated_at_ms, job.job_id.clone()));
        jobs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_removed_or_terminal_during_resolution_is_skipped() {
        for remove in [true, false] {
            let store = JobStore::default();
            let job = store.create("runner.exec");
            let reconciled = store
                .reconcile_terminal_linked_daemon_jobs_with_resolver(|_| {
                    store
                        .durable_transaction(|inner| {
                            if remove {
                                inner.jobs.remove(&job.id);
                            } else {
                                inner.jobs.get_mut(&job.id).unwrap().job.status =
                                    JobStatus::Succeeded;
                            }
                            Ok(())
                        })
                        .unwrap();
                    Some(RecoveredTerminalJob::test_result(
                        JobStatus::Failed,
                        "race",
                        serde_json::json!({}),
                        Vec::new(),
                    ))
                })
                .unwrap();
            assert!(reconciled.is_empty());
            assert_eq!(
                store.inner.lock().unwrap().jobs.contains_key(&job.id),
                !remove
            );
            if !remove {
                assert_eq!(store.get(job.id).unwrap().status, JobStatus::Succeeded);
            }
        }
    }
}

/// A queued job that was never started has no execution to protect.
fn never_started(stored: &StoredJob) -> bool {
    stored.job.status == JobStatus::Queued
        && stored.job.started_at_ms.is_none()
        && stored.local_child.is_none()
        && stored
            .controller_job
            .as_ref()
            .is_none_or(|controller| controller.checkpoint.is_none())
}

/// The job's driver declares that its linked durable run may legitimately be
/// terminal already, so that run's terminal state never retires the job.
fn allows_terminal_linked_run(stored: &StoredJob) -> bool {
    stored.controller_job.as_ref().is_some_and(|controller| {
        crate::daemon::controller_job_driver::driver(&controller.job_type, controller.version)
            .is_ok_and(|driver| driver.allows_terminal_linked_run(&controller.request))
    })
}
