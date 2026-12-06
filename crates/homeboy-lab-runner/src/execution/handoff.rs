use homeboy_core::error::posix_quote_arg;
use std::time::Duration;

use reqwest::blocking::Client;
use serde_json::Value;

use homeboy_core::api_jobs::{
    Job, JobEvent, RunnerJobCancelRequest, RunnerJobProjectionCancelRequest,
};
use homeboy_core::error::{Error, Result};

use crate::daemon_http_get::parse_daemon_response_json;

use super::super::evidence::{mirror_daemon_job_progress_with_ownership, MirrorRunOwnership};
use super::super::{load, Runner};
use crate::connection::{ensure_transport, TransportLifetime};

#[allow(unused_imports)]
use super::*;

pub(crate) fn lab_offload_handoff_hints(
    runner_id: &str,
    remote_cwd: Option<&str>,
    job_id: &str,
    persisted_run_id: Option<&str>,
    state: DaemonJobHandoffState,
    supports_cancellation: bool,
) -> Vec<String> {
    let runner_exec_prefix = match remote_cwd.filter(|cwd| !cwd.trim().is_empty()) {
        Some(cwd) => format!(
            "homeboy runner exec --cwd {} {runner_id} --",
            posix_quote_arg(cwd)
        ),
        None => format!("homeboy runner exec {runner_id} --"),
    };
    let remote_run_filter =
        format!("{runner_exec_prefix} homeboy runs list --status running --limit 20");
    let mut hints = match state {
        DaemonJobHandoffState::InFlight => vec![format!(
            "The daemon job `{job_id}` on runner `{runner_id}` is still in flight; the runner-side Homeboy command may continue after this controller exits."
        )],
        DaemonJobHandoffState::Terminal(status) => vec![format!(
            "The daemon job `{job_id}` on runner `{runner_id}` finished with status `{}`.",
            status.as_str()
        )],
    };

    if let Some(run_id) = persisted_run_id.filter(|run_id| !run_id.trim().is_empty()) {
        hints.push(format!(
            "Persisted run id: `{run_id}`. Status: `homeboy runs show {run_id}`; evidence: `homeboy runs evidence {run_id}`; artifacts: `homeboy runs artifacts {run_id}`."
        ));
        hints.push(
            "If the command succeeded but those artifact readers show zero artifacts, promote or attach the produced output directory before using the run as review evidence; see `homeboy self docs operators/artifact-loop-runner-matrix`.".to_string(),
        );
    } else if state == DaemonJobHandoffState::InFlight {
        hints.push(format!(
            "Persisted runner-side run id is not known yet; list active runner runs with `{remote_run_filter}`."
        ));
    } else {
        hints.push(
            "Persisted runner-side run id is not known; inspect daemon job events for final result details."
                .to_string(),
        );
    }

    match state {
        DaemonJobHandoffState::InFlight => hints.push(format!(
            "Runner-side status/evidence/artifacts: `{remote_run_filter}` then `{runner_exec_prefix} homeboy runs show <run-id>`, `{runner_exec_prefix} homeboy runs evidence <run-id>`, and `{runner_exec_prefix} homeboy runs artifacts <run-id>`."
        )),
        DaemonJobHandoffState::Terminal(_) => hints.push(format!(
            "Final daemon job events/result: `homeboy runner job logs {runner_id} {job_id}`."
        )),
    }
    hints.push(format!(
        "Daemon job logs: `homeboy runner job logs {runner_id} {job_id} --follow`."
    ));
    if state == DaemonJobHandoffState::InFlight && supports_cancellation {
        hints.push(format!(
            "Cancel: `homeboy runner job cancel {runner_id} {job_id}`."
        ));
    }
    hints
}

pub(super) fn print_lab_offload_handoff(
    runner_id: &str,
    remote_cwd: Option<&str>,
    job_id: &str,
    persisted_run_id: Option<&str>,
    state: DaemonJobHandoffState,
    daemon_identity: Option<&str>,
    binary: Option<&Value>,
) {
    eprintln!("Lab offload handoff:");
    if let Some(path) = binary.and_then(|value| value["path"].as_str()) {
        if let Some(identity) = binary.and_then(|value| value["build_identity"].as_str()) {
            eprintln!("- Runner Homeboy binary: {path} ({identity})");
        } else {
            eprintln!("- Runner Homeboy binary: {path}");
        }
    }
    if let Some(identity) = daemon_identity {
        eprintln!("- Active runner daemon: {identity}");
    }
    for hint in
        lab_offload_handoff_hints(runner_id, remote_cwd, job_id, persisted_run_id, state, true)
    {
        eprintln!("- {hint}");
    }
}

/// Outcome of the best-effort remote cancellation attempted when the
/// controller's runner-exec wait budget expires.
#[derive(Debug)]
pub(super) enum WaitTimeoutCancelOutcome {
    Disabled,
    Cancelled(Job),
    Failed(String),
}

/// Resolve wait-timeout cancellation. A truthy environment override takes
/// precedence; otherwise an explicit runner setting wins. Unset settings cancel
/// agent-task workloads so their remote rig locks cannot leak past expiry.
pub(super) fn cancel_on_wait_timeout_enabled(
    settings: &homeboy_core::server::RunnerSettings,
    workload: Option<&homeboy_core::lab_contract::LabRunnerWorkload>,
) -> bool {
    if std::env::var(RUNNER_CANCEL_ON_WAIT_TIMEOUT_ENV)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
    {
        return true;
    }
    settings
        .cancel_on_wait_timeout
        .unwrap_or_else(|| workload.is_some_and(|workload| workload.agent_task.is_some()))
}

/// Best-effort remote cancellation on wait-timeout. Returns `Disabled` when the
/// opt-in is off so callers preserve the byte-identical default contract. When
/// the opt-in is on, the existing `runner_job_cancel` primitive is invoked and
/// any error is captured rather than propagated (the controller still needs to
/// surface the timeout). A successful cancellation retains the daemon's
/// authoritative job projection, which may already be terminal.
pub(super) fn attempt_wait_timeout_cancel(
    runner_id: &str,
    job_id: &str,
    enabled: bool,
    wait_timeout: ResolvedRunnerExecWaitTimeout,
) -> WaitTimeoutCancelOutcome {
    if !enabled {
        return WaitTimeoutCancelOutcome::Disabled;
    }
    let cause = format!(
        "controller wait timeout ({}s, {})",
        wait_timeout.timeout.as_secs(),
        wait_timeout.source.label()
    );
    match runner_job_cancel(runner_id, job_id, &cause) {
        Ok((job, _)) => WaitTimeoutCancelOutcome::Cancelled(job),
        Err(err) => WaitTimeoutCancelOutcome::Failed(err.message),
    }
}

fn runner_job_cancel_payload(cause: &str) -> Value {
    serde_json::to_value(RunnerJobCancelRequest::from_controller(cause))
        .unwrap_or_else(|_| serde_json::json!({}))
}

/// Cancel a runner job. `cause` names the controller path asking for it; the
/// runner records it, with this controller's host, on the cancelled event.
pub fn runner_job_cancel(
    runner_id: &str,
    job_id: &str,
    cause: &str,
) -> Result<(Job, Vec<JobEvent>)> {
    let runner = load(runner_id)?;
    // The runner's one current session owns every job it runs.
    let session = ensure_transport(runner_id, TransportLifetime::Persisted)
        .map_err(|_| runner_job_cancel_not_connected(&runner.id))?;
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| {
            Error::internal_unexpected(format!("build runner job cancel client: {err}"))
        })?;
    let path = format!("/jobs/{job_id}/cancel");
    let body = if let Some(local_url) = session.local_url.as_deref() {
        let data = daemon_post(&client, local_url, &path, &runner_job_cancel_payload(cause))?;
        canonical_daemon_body(&data, "daemon job cancel response")?.clone()
    } else {
        return Err(runner_job_cancel_unsupported(
            &runner.id,
            "runner session does not expose a cancellable daemon transport",
        ));
    };
    parse_runner_job_cancel_body(body)
}

/// A missing transport is not a refusal: the cancel can succeed once the
/// runner reconnects, so it stays retryable.
pub(crate) fn runner_job_cancel_not_connected(runner_id: &str) -> Error {
    Error::new(
        homeboy_core::error::ErrorCode::RunnerControllerDisconnected,
        format!(
            "runner `{runner_id}` is not connected; run `homeboy runner connect {runner_id}` first"
        ),
        serde_json::json!({ "field": "runner", "id": runner_id }),
    )
    .with_retryable(true)
    .with_hint("Runner job cancellation requires an active direct daemon transport.")
}

/// Cancel through a freshly authenticated direct daemon session. Used when a
/// controller tunnel vanished but the durable job owner can still be proven.
pub fn runner_job_cancel_for_session(
    session: &crate::RunnerSession,
    job_id: &str,
    cause: &str,
) -> Result<(Job, Vec<JobEvent>)> {
    let local_url = session.local_url.as_deref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "runner",
            "recovered job owner does not expose a direct daemon endpoint",
            Some(session.runner_id.clone()),
            None,
        )
    })?;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| {
            Error::internal_unexpected(format!("build runner job cancel client: {err}"))
        })?;
    let data = daemon_post(
        &client,
        local_url,
        &format!("/jobs/{job_id}/cancel"),
        &runner_job_cancel_payload(cause),
    )?;
    let (job, events) = parse_runner_job_cancel_body(
        canonical_daemon_body(&data, "daemon job cancel response")?.clone(),
    )?;
    if job.status.is_terminal() {
        // The cancel response is the daemon's authoritative terminal snapshot,
        // so the job stops fencing daemon mutation immediately.
        crate::admission_fence::settle_admitted_job(&session.runner_id, job_id)?;
    }
    Ok((job, events))
}

/// Cancel a controller-owned daemon job only if its durable projection still
/// matches the controller run that requested cancellation.
pub fn runner_job_cancel_projection(
    runner_id: &str,
    job_id: &str,
    durable_run_id: &str,
) -> Result<(Job, Vec<JobEvent>)> {
    let runner = load(runner_id)?;
    // The runner's one current session owns every job it runs.
    let session = ensure_transport(runner_id, TransportLifetime::Persisted)
        .map_err(|_| runner_job_cancel_unsupported(&runner.id, "runner is not connected"))?;
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| {
            Error::internal_unexpected(format!("build runner projection cancel client: {err}"))
        })?;
    let path = format!("/jobs/{job_id}/cancel-projection");
    let request = RunnerJobProjectionCancelRequest {
        expected_runner_id: runner.id.clone(),
        expected_durable_run_id: durable_run_id.to_string(),
    };
    let payload = serde_json::to_value(request).expect("projection cancel request serializes");
    let body = if let Some(local_url) = session.local_url.as_deref() {
        let response = daemon_post_json_text(
            &client,
            local_url,
            &path,
            &payload,
            DaemonPostOptions::default(),
        )?;
        let envelope: DaemonEnvelope = parse_daemon_response_json(
            &response.body,
            response.status_code,
            &path,
            "parse daemon projection cancel response",
        )?;
        if !envelope.success {
            return Err(crate::remote_error::from_wire(
                envelope.error.unwrap_or(Value::Null),
                "daemon projection cancel failed",
                Some(response.status_code),
                &path,
            ));
        }
        envelope.data.ok_or_else(|| {
            Error::internal_unexpected("daemon projection cancel response missing data")
        })?
    } else {
        return Err(runner_job_cancel_unsupported(
            &runner.id,
            "runner session does not expose a cancellable daemon transport",
        ));
    };
    parse_runner_job_cancel_body(body)
}

pub(super) fn runner_job_cancel_unsupported(runner_id: &str, reason: &str) -> Error {
    Error::validation_invalid_argument(
        "runner",
        format!("runner job cancellation is unsupported for runner `{runner_id}`: {reason}"),
        Some(runner_id.to_string()),
        Some(vec![
            "Reconnect the runner with `homeboy runner connect <runner-id>` before cancelling runner jobs."
                .to_string(),
        ]),
    )
}

pub(super) fn parse_runner_job_cancel_body(body: Value) -> Result<(Job, Vec<JobEvent>)> {
    // Direct daemon replies retain the HTTP API's canonical `body` envelope.
    // Normalize at the shared parser so a real cancellation never becomes a
    // null `job` parse error after the runner has stopped the process.
    let body = if body.get("body").is_some() {
        canonical_daemon_body(&body, "daemon projection cancel response")?.clone()
    } else {
        body
    };
    let job: Job = serde_json::from_value(body["job"].clone()).map_err(|err| {
        Error::internal_json(
            err.to_string(),
            Some("parse runner job cancel response".to_string()),
        )
    })?;
    let events = body
        .get("events")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|err| {
            Error::internal_json(
                err.to_string(),
                Some("parse runner job cancel events".to_string()),
            )
        })?
        .unwrap_or_default();
    Ok((job, events))
}

pub(super) fn persist_lab_offload_handoff_run(
    runner: &Runner,
    cwd: &str,
    command: &[String],
    job: &Job,
    run_id: Option<&str>,
    run_id_owns_generic_exec: bool,
) -> Option<String> {
    let run_ownership = if run_id_owns_generic_exec {
        MirrorRunOwnership::GenericRunnerExec
    } else if run_id.is_some() {
        MirrorRunOwnership::AgentTask
    } else {
        MirrorRunOwnership::Inferred
    };
    match mirror_daemon_job_progress_with_ownership(
        runner,
        cwd,
        command,
        job,
        &[],
        run_id,
        run_ownership,
    ) {
        Ok(run) => Some(run.id),
        Err(err) => {
            eprintln!(
                "Lab offload handoff: could not persist controller-side run mirror for runner `{}` daemon job `{}`: {}",
                runner.id, job.id, err.message
            );
            None
        }
    }
}

/// Controller wait deadline for a submitted runner job. An explicit
/// `HOMEBOY_RUNNER_EXEC_WAIT_TIMEOUT_SECS` or `runner_exec_wait_timeout_secs`
/// wins; otherwise an agent-task workload waits for its own declared budget,
/// and generic `runner exec` keeps the transport default.
pub(super) fn runner_exec_wait_timeout(
    settings: &homeboy_core::server::RunnerSettings,
    workload_budget_ms: Option<u64>,
) -> ResolvedRunnerExecWaitTimeout {
    resolve_runner_exec_wait_timeout(
        std::env::var(RUNNER_EXEC_WAIT_TIMEOUT_ENV)
            .ok()
            .and_then(|value| value.parse::<u64>().ok()),
        settings.runner_exec_wait_timeout_secs,
        workload_budget_ms,
    )
}

/// The controller's resolved runner-job wait budget together with the source
/// that produced it. The source is part of the contract: when this budget
/// expires and the controller cancels the remote job, the operator-facing
/// message must name which budget fired and its value, because the runner-side
/// cancellation event also records the budget (#16168, #16486).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResolvedRunnerExecWaitTimeout {
    pub(super) timeout: Duration,
    pub(super) source: RunnerExecWaitTimeoutSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunnerExecWaitTimeoutSource {
    EnvOverride,
    RunnerSetting,
    WorkloadBudget,
    TransportDefault,
}

impl RunnerExecWaitTimeoutSource {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::EnvOverride => "HOMEBOY_RUNNER_EXEC_WAIT_TIMEOUT_SECS override",
            Self::RunnerSetting => "runner_exec_wait_timeout_secs setting",
            Self::WorkloadBudget => "agent-task workload wait budget plus harvest grace",
            Self::TransportDefault => "transport default",
        }
    }
}

pub(super) fn resolve_runner_exec_wait_timeout(
    env_secs: Option<u64>,
    setting_secs: Option<u64>,
    workload_budget_ms: Option<u64>,
) -> ResolvedRunnerExecWaitTimeout {
    if let Some(secs) = env_secs {
        return ResolvedRunnerExecWaitTimeout {
            timeout: Duration::from_secs(secs),
            source: RunnerExecWaitTimeoutSource::EnvOverride,
        };
    }
    if let Some(secs) = setting_secs {
        return ResolvedRunnerExecWaitTimeout {
            timeout: Duration::from_secs(secs),
            source: RunnerExecWaitTimeoutSource::RunnerSetting,
        };
    }
    if let Some(budget_ms) = workload_budget_ms {
        return ResolvedRunnerExecWaitTimeout {
            timeout: Duration::from_millis(budget_ms)
                + Duration::from_secs(AGENT_TASK_WAIT_STAGING_HARVEST_GRACE_SECS),
            source: RunnerExecWaitTimeoutSource::WorkloadBudget,
        };
    }
    ResolvedRunnerExecWaitTimeout {
        timeout: Duration::from_secs(DEFAULT_RUNNER_EXEC_WAIT_TIMEOUT_SECS),
        source: RunnerExecWaitTimeoutSource::TransportDefault,
    }
}
