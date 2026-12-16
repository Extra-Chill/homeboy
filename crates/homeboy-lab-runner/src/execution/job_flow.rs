//! Controller lifecycle for an accepted runner job.
//!
//! An accepted job has one controller lifecycle: bind, persist or detach, poll,
//! mirror, and assemble the caller-visible result.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use homeboy_core::api_jobs::{Job, JobEvent, RunnerJobLogSnapshot};
use homeboy_core::error::Result;
use homeboy_core::lab_contract::{JobArtifactMetadata, LabRunnerWorkload};
use homeboy_core::redaction::redact_argv;
use homeboy_core::runner_execution_envelope::PathMaterializationPlan;
use homeboy_core::source_snapshot::SourceSnapshot;

use super::*;

pub(super) struct MirroredJobEvidence {
    pub(super) run_id: String,
    pub(super) patch: Option<serde_json::Value>,
    pub(super) artifacts: Vec<JobArtifactMetadata>,
}

fn note_refresh_subphases(events: &[JobEvent]) {
    for event in events {
        if event.kind != homeboy_core::api_jobs::JobEventKind::Progress {
            continue;
        }
        crate::homeboy_refresh::note_refresh_progress_phase(
            event
                .data
                .as_ref()
                .and_then(|data| data.get("phase"))
                .and_then(serde_json::Value::as_str),
        );
    }
}

/// The controller either observed a terminal remote command or intentionally
/// detached after persisting its accepted in-flight job. This boundary prevents
/// a local wait expiry from being represented as a remote command failure.
pub(super) enum RunnerExecCompletion {
    Terminal(RunnerExecOutput, i32),
    InFlight(RunnerExecOutput),
}

impl RunnerExecCompletion {
    pub(super) fn into_output(self) -> (RunnerExecOutput, i32) {
        match self {
            Self::Terminal(output, exit_code) => (output, exit_code),
            Self::InFlight(output) => (output, 0),
        }
    }
}

pub(super) struct SubmittedRunnerJobFlow<'a> {
    pub(super) runner: &'a Runner,
    pub(super) mode: RunnerTransport,
    pub(super) transport: &'static str,
    pub(super) runner_job_transport: &'static str,
    pub(super) timeout_label: &'static str,
    pub(super) cwd: String,
    pub(super) command: Vec<String>,
    pub(super) redaction_env: &'a HashMap<String, String>,
    pub(super) secret_env_names: &'a [String],
    pub(super) source_snapshot: SourceSnapshot,
    pub(super) path_materialization_plan: Option<PathMaterializationPlan>,
    pub(super) require_paths: Vec<String>,
    pub(super) lab_runner_workload: Option<LabRunnerWorkload>,
    pub(super) run_id: Option<String>,
    pub(super) run_id_owns_generic_exec: bool,
    pub(super) detach_after_handoff: bool,
    pub(super) mirror_evidence: bool,
    pub(super) print_handoff_output: bool,
    pub(super) daemon_identity: Option<&'a str>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Transport hooks keep HTTP and lease semantics outside the shared lifecycle."
)]
pub(super) fn complete_submitted_runner_job<
    Accepted,
    AfterHandoff,
    Poll,
    Events,
    Mirror,
    AfterEvents,
>(
    flow: SubmittedRunnerJobFlow<'_>,
    mut job: Job,
    mut accepted: Accepted,
    mut after_handoff: AfterHandoff,
    mut poll: Poll,
    mut events: Events,
    mirror: Mirror,
    mut after_events: AfterEvents,
) -> Result<RunnerExecCompletion>
where
    Accepted: FnMut(&Job) -> Result<()>,
    AfterHandoff: FnMut(&Job) -> Result<()>,
    // The next job snapshot and the events read since the previous poll.
    Poll: FnMut(&Job) -> Result<(Job, Vec<JobEvent>)>,
    // The terminal job's whole event log, read once.
    Events: FnMut(&Job) -> Result<Vec<JobEvent>>,
    Mirror: FnOnce(&Job, &[JobEvent], &serde_json::Value) -> Result<Option<MirroredJobEvidence>>,
    AfterEvents: FnMut() -> Result<()>,
{
    if let Some(run_id) = flow.run_id.as_deref() {
        let binding = if flow.run_id_owns_generic_exec {
            homeboy_agents::agent_task_lifecycle::record_runner_exec_job_identity(
                run_id,
                &flow.runner.id,
                &job.id.to_string(),
                &flow.cwd,
                &flow.command,
            )
            .map(|_| ())
        } else {
            homeboy_agents::agent_task_lifecycle::bind_accepted_lab_runner_job(
                &homeboy_core::lab_contract::RunnerJobIdentity::new(
                    run_id,
                    &flow.runner.id,
                    job.id.to_string(),
                ),
                &flow.cwd,
                &flow.command,
            )
            .map(|_| ())
        };
        binding.map_err(|error| {
            super::accepted_handoff_persistence_error(error, &flow.runner.id, &job.id.to_string())
        })?;
    }
    accepted(&job)?;
    if flow.run_id_owns_generic_exec {
        homeboy_agents::agent_task_lifecycle::record_runner_exec_execution_record(
            flow.run_id.as_deref().expect("accepted job has a run"),
            &RunnerExecutionRecord::in_flight(
                job.id.to_string(),
                flow.runner.id.clone(),
                flow.transport,
            )
            .with_job_id(job.id.to_string())
            .with_path_materialization_plan(flow.path_materialization_plan.clone())
            .with_orchestration_provenance(orchestration_target_provenance(
                flow.runner,
                None,
                Some(&flow.source_snapshot),
                &[],
            ))
            .with_next_actions(runner_execution_next_actions(
                &flow.runner.id,
                &job.id.to_string(),
            )),
        )?;
    }
    let persisted_run_id = flow
        .mirror_evidence
        .then(|| {
            persist_lab_offload_handoff_run(
                flow.runner,
                &flow.cwd,
                &flow.command,
                &job,
                flow.run_id.as_deref(),
                flow.run_id_owns_generic_exec,
            )
        })
        .flatten();
    validate_generic_exec_mirror_run_id(
        flow.run_id_owns_generic_exec,
        flow.run_id.as_deref(),
        persisted_run_id.as_deref(),
    )?;
    let print_in_flight = |job: &Job| {
        if !flow.print_handoff_output || job.status.is_terminal() {
            return;
        }
        let binary = flow
            .redaction_env
            .get(crate::execution_bundle::LAB_EXECUTION_BUNDLE_ENV)
            .and_then(|raw| homeboy_core::observation::resolve_json_value(raw));
        print_lab_offload_handoff(
            &flow.runner.id,
            Some(&flow.cwd),
            &job.id.to_string(),
            persisted_run_id.as_deref().or(flow.run_id.as_deref()),
            DaemonJobHandoffState::InFlight,
            flow.daemon_identity,
            binary.as_ref().and_then(|bundle| bundle.get("binary")),
        );
    };
    after_handoff(&job)?;
    if flow.detach_after_handoff && !job.status.is_terminal() {
        print_in_flight(&job);
        let (output, _) = detached_handoff_output(
            flow.runner,
            flow.mode,
            flow.cwd,
            flow.command,
            flow.source_snapshot,
            job,
            flow.path_materialization_plan,
            flow.require_paths,
            flow.run_id,
            persisted_run_id,
        );
        return Ok(RunnerExecCompletion::InFlight(output));
    }

    let workload_budget_ms = flow
        .lab_runner_workload
        .as_ref()
        .and_then(|workload| workload.agent_task.as_ref())
        .and_then(|agent_task| agent_task.wait_budget_ms);
    let wait_timeout = runner_exec_wait_timeout(&flow.runner.settings, workload_budget_ms);
    let mut deadline = Instant::now() + wait_timeout.timeout;
    let mut last_observed = Instant::now();
    let mut observed_terminal_daemon_job = job.status.is_terminal();
    let mut reported_progress_sequence = 0;
    while !job.status.is_terminal() {
        let now = Instant::now();
        if job.status == JobStatus::Queued {
            deadline += now.duration_since(last_observed);
        }
        last_observed = now;
        if let Some(status) = flow.run_id.as_deref().and_then(|run_id| {
            observed_agent_task_terminal_job_status(run_id, flow.run_id_owns_generic_exec)
        }) {
            // The agent-task lifecycle owns provider terminality. A stale runner
            // job projection must not hold Cook in dispatch after its aggregate
            // and artifacts are already durable on the controller.
            job.status = status;
            break;
        }
        let job_id = job.id.to_string();
        if Instant::now() >= deadline {
            let cancellation = attempt_wait_timeout_cancel(
                &flow.runner.id,
                &job_id,
                cancel_on_wait_timeout_enabled(
                    &flow.runner.settings,
                    flow.lab_runner_workload.as_ref(),
                ),
                wait_timeout,
            );
            if let WaitTimeoutCancelOutcome::Cancelled(cancelled_job) = &cancellation {
                if cancelled_job.status.is_terminal() {
                    // Cancellation returns the daemon's authoritative snapshot.
                    // Project terminal work through the normal lifecycle instead
                    // of claiming a cancelled remote command still runs.
                    job = cancelled_job.clone();
                    observed_terminal_daemon_job = true;
                    continue;
                }
            }
            print_in_flight(&job);
            let (mut output, _) = detached_handoff_output(
                flow.runner,
                flow.mode,
                flow.cwd,
                flow.command,
                flow.source_snapshot,
                job,
                flow.path_materialization_plan,
                flow.require_paths,
                flow.run_id,
                persisted_run_id,
            );
            let cancellation_message = match cancellation {
                WaitTimeoutCancelOutcome::Disabled => "remote job remains in flight".to_string(),
                WaitTimeoutCancelOutcome::Cancelled(_) => {
                    "remote cancellation was requested".to_string()
                }
                WaitTimeoutCancelOutcome::Failed(reason) => {
                    format!("remote cancellation was requested but failed: {reason}")
                }
            };
            // Name the budget that expired and its value: a cancellation whose
            // runner-side provenance says only "cancel requested via HTTP API"
            // is indistinguishable from an operator cancel (#16168).
            output.stderr = format!(
                "{} {job_id} on runner {} is still in flight after the controller wait timeout ({}s, {}); {cancellation_message}. Remote command outcome is not known.\n",
                flow.timeout_label,
                flow.runner.id,
                wait_timeout.timeout.as_secs(),
                wait_timeout.source.label()
            );
            return Ok(RunnerExecCompletion::InFlight(output));
        }
        std::thread::sleep(Duration::from_millis(200));
        // Each poll yields only the events read since the previous one; the
        // runner keeps the log, so a long wait retains nothing per tick.
        let (polled, new_events) = poll(&job)?;
        job = polled;
        observed_terminal_daemon_job = job.status.is_terminal();
        note_refresh_subphases(&new_events);
        crate::upgrade_runners::progress::observe_runner_job(
            persisted_run_id.as_deref().or(flow.run_id.as_deref()),
            &job,
            &new_events,
        );
        let new_events =
            redact_runner_job_events(&new_events, flow.redaction_env, flow.secret_env_names);
        if let Some(run_id) = flow.run_id.as_deref().filter(|_| {
            !flow.run_id_owns_generic_exec && !job.status.is_terminal() && !new_events.is_empty()
        }) {
            let snapshot = homeboy_core::api_jobs::RunnerJobLogSnapshot {
                job: job.clone(),
                events: new_events.clone(),
            };
            if let Err(error) =
                homeboy_agents::agent_task_lifecycle::relay_runner_progress(run_id, &snapshot)
            {
                homeboy_core::log_status!("observe", "runner progress relay failed: {error}");
            }
        }
        record_and_report_promotion_progress_frames(
            flow.run_id.as_deref(),
            &job_id,
            &new_events,
            &mut reported_progress_sequence,
        );
    }
    let job_id = job.id.to_string();
    let mut job_events = events(&job).map(|events| {
        redact_runner_job_events(&events, flow.redaction_env, flow.secret_env_names)
    })?;
    append_cancelled_result_if_absent(&job, &mut job_events);
    record_and_report_promotion_progress_frames(
        flow.run_id.as_deref(),
        &job_id,
        &job_events,
        &mut reported_progress_sequence,
    );
    append_agent_task_lifecycle_workload_event(
        &mut job_events,
        flow.lab_runner_workload.as_ref(),
        &flow.runner.id,
        &job_id,
    )?;
    append_agent_task_dispatch_handoff_workload_event(
        &mut job_events,
        flow.lab_runner_workload.as_ref(),
        &flow.runner.id,
        &job_id,
    );
    let RunnerJobResultFields {
        result,
        stdout,
        mut stderr,
        metrics,
        capture,
        exit_code,
    } = runner_job_result_fields(
        &job_events,
        job.status,
        flow.redaction_env,
        flow.secret_env_names,
    );
    // A worker result that raced the cancellation keeps its own stderr; the
    // operator still needs the runner's reason for stopping the command.
    if let Some(reason) = cancellation_reason_line(&job) {
        if !stderr.contains(&reason) {
            stderr.push_str(&reason);
        }
    }
    let terminal_snapshot = RunnerJobLogSnapshot {
        job: job.clone(),
        events: job_events.clone(),
    };
    if flow.run_id_owns_generic_exec {
        if let Some(run_id) = flow.run_id.as_deref() {
            preserve_failed_job_result(
                job.status,
                homeboy_agents::agent_task_lifecycle::record_runner_exec_terminal_checkpoint(
                    run_id,
                    &terminal_snapshot,
                ),
            )?;
        }
    }
    settle_admitted_job_after_terminal_snapshot(
        &flow.runner.id,
        &terminal_snapshot,
        observed_terminal_daemon_job,
    )?;
    after_events()?;
    let mirrored = if flow.mirror_evidence {
        mirror(&job, &job_events, &result).map_err(|error| {
            if flow.run_id_owns_generic_exec {
                if let Some(run_id) = flow.run_id.as_deref() {
                    let _ =
                        homeboy_agents::agent_task_lifecycle::record_runner_exec_projection_failure(
                            run_id,
                            &terminal_snapshot,
                            &error,
                        );
                }
            }
            error
        })?
    } else {
        None
    };
    let patch = mirrored
        .as_ref()
        .and_then(|evidence| evidence.patch.clone());
    let mirror_run_id = mirrored.as_ref().map(|evidence| evidence.run_id.clone());
    validate_generic_exec_mirror_run_id(
        flow.run_id_owns_generic_exec,
        flow.run_id.as_deref(),
        mirror_run_id.as_deref(),
    )?;
    if !flow.run_id_owns_generic_exec {
        if let Some(run_id) = flow.run_id.as_deref() {
            if homeboy_agents::agent_task_lifecycle::run_record_exists(run_id)? {
                // Observation mirroring persists Lab evidence, but does not
                // advance the agent-task lifecycle record. Project the exact
                // terminal snapshot first; otherwise the following enqueue
                // observes the still-running record and silently skips it.
                homeboy_agents::agent_task_lifecycle::project_terminal_runner_result(
                    run_id,
                    &terminal_snapshot,
                )?;
                if let Err(error) =
                    homeboy_agents::agent_task_lifecycle::reconcile_terminal_cook_provider_result(
                        run_id,
                    )
                {
                    let diagnostic = serde_json::json!({
                        "phase": "controller",
                        "reason_code": error.code.as_str(),
                        "message": error.message,
                    });
                    if let Ok(store) =
                        homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    {
                        let _ = homeboy_agents::agent_task_lifecycle::record_cook_controller_failure_in_store(
                            &store, run_id, &diagnostic,
                        );
                    }
                    return Err(error);
                }
            }
        }
    }
    // A detached handoff wrapper is only the transport owner. Once the
    // runner has mirrored the terminal result, that nested run owns the
    // operator-visible outcome and its notification.
    fire_runner_direct_notification(
        terminal_notification_run_id(mirror_run_id.as_deref(), flow.run_id.as_deref()),
        &job,
        flow.lab_runner_workload.as_ref(),
    );
    let artifacts = mirrored
        .map(|evidence| evidence.artifacts)
        .unwrap_or_default();
    let mutation_artifacts = mutation_artifacts_from_job(&job, &result);
    let runner_job = RunnerJob::from_job(
        &flow.runner.id,
        flow.runner_job_transport,
        &flow.command,
        Some(flow.cwd.clone()),
        &job,
    );
    let mut runner_result = runner_result(
        Some(&job),
        exit_code,
        &stdout,
        &stderr,
        mirror_run_id.as_deref(),
        mutation_artifacts.clone(),
    );
    runner_result.artifact_refs = artifacts
        .iter()
        .map(crate::session::runner_artifact_ref_from_metadata)
        .collect();
    let provenance_extensions = required_extensions_for_command(
        &flow.command,
        &super::super::workload::merge_lab_runner_workload_required_extensions(
            Vec::new(),
            flow.lab_runner_workload.as_ref(),
        ),
    );
    let handoff = lab_runner_handoff(
        flow.runner,
        flow.transport,
        Some(runner_job.clone()),
        Some(runner_result.clone()),
    );
    let execution_record = runner_execution_record_for_output(
        flow.runner,
        flow.transport,
        exit_code,
        Some(job_id.clone()),
        mirror_run_id.clone(),
        Some(&flow.source_snapshot),
        flow.path_materialization_plan,
        &flow.require_paths,
        &provenance_extensions,
        &artifacts,
        Some(&runner_result),
    );
    let diagnostics = runner_exec_diagnostics(
        flow.runner,
        Some(&flow.source_snapshot),
        &flow.require_paths,
    );
    let mut output = RunnerExecOutput {
        variant: "exec",
        command: "runner.exec",
        runner_id: flow.runner.id.clone(),
        dry_run: false,
        mode: flow.mode,
        argv: redact_argv(&flow.command),
        remote_cwd: flow.cwd,
        exit_code,
        stdout,
        stderr,
        source_snapshot: Some(flow.source_snapshot),
        job_id: Some(job_id),
        job: Some(job),
        runner_job: Some(runner_job),
        job_events: Some(job_events),
        mirror_run_id,
        patch,
        mutation_artifacts,
        artifacts,
        promoted_outputs: Vec::new(),
        structured_summaries: Vec::new(),
        metrics,
        capture,
        execution_record: Some(execution_record),
        runner_result: Some(runner_result),
        handoff: Some(handoff),
        diagnostics,
    };
    for hint in result
        .get("diagnostic_hints")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        append_runner_exec_diagnostic_hint(&mut output, Some(hint.to_string()));
    }
    Ok(RunnerExecCompletion::Terminal(output, exit_code))
}

// A failed job's output is authoritative; diagnostics are best effort. On a
// successful job, persistence failures must still be reported to the caller.
fn preserve_failed_job_result(status: JobStatus, persistence: Result<()>) -> Result<()> {
    match persistence {
        Err(error) if status != JobStatus::Succeeded => {
            eprintln!("Secondary runner diagnostics persistence failure: {error}");
            Ok(())
        }
        result => result,
    }
}

pub(super) fn terminal_notification_run_id<'a>(
    mirrored_run_id: Option<&'a str>,
    wrapper_run_id: Option<&'a str>,
) -> Option<&'a str> {
    mirrored_run_id
        .filter(|run_id| !run_id.trim().is_empty())
        .or(wrapper_run_id)
}

fn observed_agent_task_terminal_job_status(
    run_id: &str,
    run_id_owns_generic_exec: bool,
) -> Option<JobStatus> {
    if run_id_owns_generic_exec {
        return None;
    }
    // Dispatch observers own an exact attempt. Following the mission's latest
    // retry here would keep a cancelled attempt's process and runtime pin alive.
    if let Ok(store) =
        homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
    {
        if let Ok(record) = store.read_record(run_id) {
            if record.state().is_terminal() {
                return exact_attempt_terminal_job_status(record.state());
            }
        }
    }
    None
}

fn exact_attempt_terminal_job_status(
    state: homeboy_lifecycle_contract::RunExecutionState,
) -> Option<JobStatus> {
    use homeboy_lifecycle_contract::RunExecutionState;
    match state {
        RunExecutionState::Cancelled => Some(JobStatus::Cancelled),
        RunExecutionState::Succeeded | RunExecutionState::CandidateRecoverable => {
            Some(JobStatus::Succeeded)
        }
        RunExecutionState::Failed | RunExecutionState::PartialFailure => Some(JobStatus::Failed),
        RunExecutionState::Unknown | RunExecutionState::Queued | RunExecutionState::Running => None,
    }
}

/// Releases the job's admission fence only for a terminal daemon snapshot whose
/// event read has already completed. Controller-derived terminality is not
/// authority to settle the daemon job.
fn settle_admitted_job_after_terminal_snapshot(
    runner_id: &str,
    terminal_snapshot: &RunnerJobLogSnapshot,
    observed_terminal_daemon_job: bool,
) -> Result<bool> {
    if !observed_terminal_daemon_job || !terminal_snapshot.job.status.is_terminal() {
        return Ok(false);
    }
    crate::admission_fence::settle_admitted_job(runner_id, &terminal_snapshot.job.id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_job_diagnostics_persistence_is_secondary() {
        let failure = || Err(Error::internal_unexpected("metadata write failed"));
        assert!(preserve_failed_job_result(JobStatus::Failed, failure()).is_ok());
        assert!(preserve_failed_job_result(JobStatus::Cancelled, failure()).is_ok());
        assert!(preserve_failed_job_result(JobStatus::Succeeded, failure()).is_err());
    }

    #[test]
    fn failed_read_only_terminal_snapshot_retains_evidence_and_releases_the_admission_fence() {
        crate::test_support::with_isolated_home(|_| {
            let job_id = uuid::Uuid::new_v4();
            crate::admission_fence::record_admitted_job("runner-a", &job_id.to_string())
                .expect("record accepted job");
            let terminal = RunnerJobLogSnapshot {
                job: Job {
                    id: job_id,
                    operation: "runner.exec --read-only-artifact".to_string(),
                    status: JobStatus::Failed,
                    created_at_ms: 1,
                    updated_at_ms: 2,
                    started_at_ms: Some(1),
                    finished_at_ms: Some(2),
                    event_count: 0,
                    source_snapshot: None,
                    path_materialization_plan: None,
                    stale_reason: None,
                    daemon_lease_id: Some("lease-a".to_string()),
                    target_runner_id: Some("runner-a".to_string()),
                    target_project_id: None,
                    claim_id: None,
                    claimed_by_runner_id: None,
                    claimed_at_ms: None,
                    claim_expires_at_ms: None,
                    artifacts: Vec::new(),
                    runner_job_projection: None,
                },
                events: Vec::new(),
            };

            assert!(
                settle_admitted_job_after_terminal_snapshot("runner-a", &terminal, true)
                    .expect("settle terminal job-flow snapshot")
            );
            crate::admission_fence::with_admission_fence("runner-a", "connect", |fence| {
                assert!(fence.is_none(), "settled job must not block capacity");
                Ok(())
            })
            .expect("check admission fence");
        });
    }

    #[test]
    fn cancelled_exact_attempt_releases_observer_pin_with_queued_retry() {
        crate::test_support::with_isolated_home(|_| {
            use homeboy_agents::agent_task_lifecycle::{self, AgentTaskLifecycleStore};
            use homeboy_agents::agent_task_scheduler::AgentTaskPlan;
            use homeboy_core::runtime_promotion;
            use homeboy_lifecycle_contract::RunExecutionState;
            let store = AgentTaskLifecycleStore::from_environment().unwrap();
            let plan = AgentTaskPlan::new("cancelled-observer", Vec::new());
            let original_id = "cancelled-observer-attempt-1";
            let retry_id = "cancelled-observer-attempt-1-transport-retry";
            for id in [original_id, retry_id] {
                agent_task_lifecycle::submit_plan_in_store(&store, &plan, Some(id)).unwrap();
                store
                    .mutate_record(id, |record| {
                        record.metadata["cook_id"] = serde_json::json!("cancelled-observer");
                        true
                    })
                    .unwrap();
            }
            store
                .record_cook_attempt("cancelled-observer", 1, original_id)
                .unwrap();
            store
                .record_cook_attempt("cancelled-observer", 1, retry_id)
                .unwrap();
            let pin = runtime_promotion::pin_cook_generation(original_id).unwrap();
            // Active exact work stays non-terminal even with a retry alias.
            assert_eq!(
                observed_agent_task_terminal_job_status(original_id, false),
                None
            );
            agent_task_lifecycle::cancel_run_in_store(
                &store,
                original_id,
                Some("fixture cancellation"),
            )
            .unwrap();
            assert_eq!(
                observed_agent_task_terminal_job_status(original_id, false),
                Some(JobStatus::Cancelled)
            );
            // Generic exec children are still governed by their process owner.
            assert_eq!(
                observed_agent_task_terminal_job_status(original_id, true),
                None
            );
            drop(pin); // same RAII boundary as the dispatch observer exiting
            let lease = runtime_promotion::acquire_waiting_for_compatible(
                "controller upgrade",
                "test-candidate",
                Duration::from_secs(2),
                |_| {},
            )
            .expect("terminal observer releases promotion ownership");
            drop(lease);
            assert_eq!(
                store.read_record(retry_id).unwrap().state(),
                RunExecutionState::Queued
            );
        });
    }
}
