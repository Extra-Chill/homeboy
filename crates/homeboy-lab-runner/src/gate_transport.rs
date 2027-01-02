//! Adapter from controller-owned gates to the existing native runner execution
//! and snapshot owners. It creates no separate job or lifecycle mechanism.

use std::path::Path;
use std::sync::Arc;

use homeboy_agents::agent_task_gate::placement::{
    lab_gate_admission_error, require_environment_features, seal_extension_resources_with_features,
    GateRunnerCapabilities, LabGateJobState, LabGateReceipt, LabGateRequest, LabGateSubmittedJob,
    LabGateTransport, ReadyLabGateRunner, RunnerBuildSkew, DEPENDENCY_SETUP_TIMEOUT,
    LAB_GATE_SETUP_LIMIT, LAB_GATE_SETUP_NO_PROGRESS_LIMIT,
};
use homeboy_agents::agent_task_gate::{AgentTaskGateLiveStatus, GateSupervision};
use homeboy_core::{Error, Result};

use crate::lab::offload::metadata::{
    lab_runner_admission_refusal, require_exact_runner_version, LabRunnerAdmissionRefusal,
};

struct NativeLabGateTransport;

impl LabGateTransport for NativeLabGateTransport {
    fn ready_auto_runner(&self, features: &[String]) -> Option<ReadyLabGateRunner> {
        let preferred = crate::defaults::load_config().lab.preferred_runner;
        let mut runners = crate::lab_runners().ok()?;
        runners.sort_by_key(|runner| preferred.as_deref() != Some(runner.id.as_str()));
        runners.into_iter().find_map(|runner| {
            // This is a pressure escape hatch, not another route to this host.
            if runner.kind != crate::RunnerKind::Ssh || runner.workspace_root.is_none() {
                return None;
            }
            let snapshot = observe_ready_gate_runner(&runner).ok()??;
            if !features.is_empty() {
                let capabilities =
                    observe_gate_runner_capabilities(snapshot.status.session.as_ref());
                require_environment_features(&runner.id, features, &capabilities).ok()?;
            }
            let capacity = crate::lab_capacity::observe(&runner, &snapshot.status).ok()?;
            let budget = capacity.pointer("/capacity/effective_budget")?.as_u64()? as usize;
            let owners = capacity
                .pointer("/capacity/active_slots_by_owner")?
                .as_object()?;
            let step_slots = owners.values().try_fold(0usize, |total, slots| {
                Some(total.saturating_add(slots.as_u64()? as usize))
            })?;
            let local_slots = capacity.pointer("/capacity/local_gate_holders")?.as_u64()? as usize;
            let held = snapshot
                .summary
                .held_slot_count
                .or(snapshot.summary.active_job_count)?;
            let free_slots =
                budget.saturating_sub(held.max(step_slots).saturating_add(local_slots));
            (free_slots > 0).then_some(ReadyLabGateRunner {
                runner_id: runner.id,
                free_slots,
            })
        })
    }
    fn recovery_runner(&self) -> Option<String> {
        crate::list().ok()?.into_iter().find_map(|runner| {
            observe_ready_gate_runner(&runner).ok()??;
            Some(runner.id)
        })
    }
    fn declared_runner(&self, command: &str) -> Result<Option<String>> {
        crate::cli_resolver::resolve_gate_runner(command)
    }
    fn on_admission_wait(&self, runner_id: &str, error: &Error) {
        let reasons = error.details["reasons"].as_array();
        if homeboy_core::substrate_wait::runner_reconnect_warranted(
            true,
            reasons
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str),
        ) {
            crate::availability_provider::attempt_reconnect(runner_id);
        }
    }
    fn gate_job(&self, runner_id: &str, job_id: &str) -> Result<Option<LabGateJobState>> {
        let job = crate::execution::read_daemon_job(runner_id, job_id)?;
        Ok(Some(gate_job_state(&job)))
    }
    fn finished_gate_receipt(
        &self,
        _cwd: &Path,
        request: &LabGateRequest,
        job: &LabGateSubmittedJob,
    ) -> Result<Option<LabGateReceipt>> {
        finished_gate_job_receipt(request, job)
    }
    fn gate_runner_capabilities(&self, runner_id: &str) -> Result<GateRunnerCapabilities> {
        let status = crate::connection::persisted_status(runner_id)?;
        Ok(observe_gate_runner_capabilities(status.session.as_ref()))
    }
    fn confirm_gate_tools(&self, request: &LabGateRequest, names: &[&str]) -> bool {
        // An admission refusal must go through the existing execution path, which
        // owns public diagnostics and substrate waits. It cannot confirm readiness.
        let Ok((runner, snapshot, _)) = admit_gate_runner(request, None) else {
            return false;
        };
        // The daemon can only attest to its default PATH, not a runner config
        // overlay or a differently named runtime that the exec driver won't replace.
        if (runner.kind == crate::RunnerKind::Local && !crate::host_runner::is_host(&runner))
            || ["PATH", "HOME"]
                .iter()
                .any(|key| runner.env.contains_key(*key) || runner.secret_env.contains_key(*key))
            || runner.settings.homeboy_path.as_deref().is_none_or(|path| {
                Path::new(path).file_name() != Some(std::ffi::OsStr::new("homeboy"))
            })
        {
            return false;
        }
        snapshot
            .status
            .session
            .as_ref()
            .is_some_and(|session| confirm_daemon_gate_tools(session, names))
    }
    fn build_skew(&self, runner_id: &str) -> Result<Option<RunnerBuildSkew>> {
        let controller = crate::controller_identity::compatibility_controller_identity().version;
        Ok(crate::connection::read_session(runner_id)?
            .and_then(|session| runner_build_skew(&controller, &session.homeboy_version)))
    }
    fn setup_scope(&self) -> Option<Box<dyn std::any::Any>> {
        Some(workspace_reuse::scope())
    }

    fn execute(
        &self,
        cwd: &Path,
        request: &LabGateRequest,
        supervision: Option<&GateSupervision>,
    ) -> Result<LabGateReceipt> {
        let run_id = format!("lab-gate-{}", uuid::Uuid::new_v4());
        homeboy_agents::agent_task_lifecycle::ensure_generic_runner_exec_run(
            &run_id,
            &request.runner_id,
            &cwd.display().to_string(),
            &[
                "homeboy".to_string(),
                "agent-task".to_string(),
                "gate-execute".to_string(),
            ],
        )?;
        let phase = if request.preflight_only {
            "stage.gate_toolchain_preflight.lab"
        } else {
            "gate.lab"
        };
        let mut span = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .into_guard(phase)
            .with_child_run(Some(run_id.clone()));
        let mut setup = workspace_reuse::AttemptSetup::take(request);
        let result = execute_owned(cwd, request, supervision, &run_id, setup.as_mut());
        if let Some(mut setup) = setup {
            if let Err(error) = &result {
                if setup.candidate.is_none() {
                    setup.resources = None;
                    setup.rejection = Some(if error.details["accepted_job_unsettled"] == true {
                        "previous_job_unsettled"
                    } else {
                        "previous_setup_failed"
                    });
                }
            }
            setup.put();
        }
        span.complete(result.is_err());
        match result {
            Ok(receipt) => Ok(receipt),
            Err(error) => {
                use std::io::Write;
                let mut file = crate::staging_temp::file()
                    .map_err(|error| Error::internal_io(error.to_string(), None))?;
                let diagnostic = homeboy_core::redaction::redact_json(
                    &serde_json::json!({"code":error.code.as_str(), "message":error.message, "details":error.details, "request_sha256":request.identity()?, "candidate":request.candidate}),
                );
                file.write_all(
                    &serde_json::to_vec(&diagnostic)
                        .map_err(|error| Error::internal_json(error.to_string(), None))?,
                )
                .map_err(|error| Error::internal_io(error.to_string(), None))?;
                let store = homeboy_core::observation::ObservationStore::open_initialized()?;
                let artifact = store.record_artifact_with_metadata(&run_id, "lab-gate-diagnostic", file.path(), serde_json::json!({"visibility":request.visibility, "source":"native_gate_transport"}))?;
                let mut public = lab_gate_public_error(
                    &error,
                    format!("homeboy://run/{run_id}/artifact/{}", artifact.id),
                );
                if public.retryable.is_none() {
                    public.retryable = error.retryable;
                }
                homeboy_agents::agent_task_lifecycle::finish_runner_exec_pre_handoff_failure(
                    &run_id,
                    "lab_gate",
                    "transport",
                    public.details["accepted_job_unsettled"] == true,
                    &public,
                )?;
                Err(public)
            }
        }
    }
}

/// Read the receipt of a finished gate job a controller submitted but did not
/// live to see finish, through the same terminal projection that controller
/// would have applied (#18727). The submission record names the request the
/// job ran, the closure it sealed and where it wrote its receipt; a job
/// without one, or submitted for
/// another request, has nothing to adopt. Never waits on a running gate.
fn finished_gate_job_receipt(
    request: &LabGateRequest,
    job: &LabGateSubmittedJob,
) -> Result<Option<LabGateReceipt>> {
    adopt_finished_gate_job(request, job, || {
        crate::execution::observe_daemon_job_until_terminal(
            &job.runner_id,
            &job.job_id,
            std::time::Duration::from_secs(30),
            &|| false,
        )
    })
}

/// Settle an adopted job against the extension closure its submitting
/// controller sealed and recorded with the submission, never against the
/// controller's current extension directories (#20098).
fn adopt_finished_gate_job(
    request: &LabGateRequest,
    job: &LabGateSubmittedJob,
    observe_terminal: impl FnOnce() -> Result<crate::execution::DaemonTerminalObservation>,
) -> Result<Option<LabGateReceipt>> {
    let text = |key: &str| job.submission.get(key).and_then(serde_json::Value::as_str);
    if text("schema")
        != Some(homeboy_agents::agent_task_gate::placement::LAB_GATE_JOB_SUBMISSION_SCHEMA)
        || job.runner_id != request.runner_id
    {
        return Ok(None);
    }
    let (Some(controller_run_id), Some(receipt_file), Some(sealed_provenance)) = (
        text("controller_run_id"),
        text("receipt_file"),
        job.submission.get("sealed_provenance"),
    ) else {
        return Ok(None);
    };
    let sealed_provenance: Vec<
        homeboy_agents::agent_task_gate::AgentTaskGateExtensionInputProvenance,
    > = serde_json::from_value(sealed_provenance.clone()).map_err(|error| {
        Error::invalid_argument(
            "gate.resources",
            format!("submitted Lab gate job has an unreadable sealed closure: {error}"),
        )
    })?;
    if text("request_sha256") != Some(request.identity()?.as_str()) {
        return Err(Error::invalid_argument(
            "gate.receipt",
            "finished Lab gate job ran another request than this gate",
        ));
    }
    let terminal = observe_terminal()?;
    let resource_run = homeboy_core::engine::run_dir::RunDir::create()?;
    let invocation = homeboy_core::engine::invocation::InvocationGuard::acquire(
        &resource_run,
        &Default::default(),
    )?;
    let tmp_dir = invocation.context().tmp_dir.clone();
    std::fs::create_dir_all(&tmp_dir)
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    let receipt = settle_terminal_gate_job(
        TerminalGateJob {
            request,
            job_id: &job.job_id,
            controller_run_id,
            evidence_run_id: text("evidence_run_id"),
            receipt_file,
            sealed_provenance: &sealed_provenance,
            tmp_dir: &tmp_dir,
            materialization: job
                .submission
                .get("materialization")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        },
        terminal,
    )?;
    resource_run.finish(true);
    Ok(Some(receipt))
}

/// The daemon stamps `started_at_ms` when it admits a job out of its capacity
/// queue; a job reaped or cancelled while queued never gets one (#18709).
fn gate_job_state(job: &homeboy_core::api_jobs::Job) -> LabGateJobState {
    LabGateJobState {
        status: job.status,
        started: job.started_at_ms.is_some()
            || job.status == homeboy_core::api_jobs::JobStatus::Running,
    }
}

/// Controller and runner release versions, when they differ. Build commits
/// are not compared: one release is one gate protocol.
fn runner_build_skew(controller: &str, runner: &str) -> Option<RunnerBuildSkew> {
    let release = |identity: &str| {
        let token = identity.split_whitespace().last().unwrap_or_default();
        token.split('+').next().unwrap_or_default().to_string()
    };
    let (controller, runner) = (release(controller), release(runner));
    (!controller.is_empty() && !runner.is_empty() && controller != runner)
        .then_some(RunnerBuildSkew { controller, runner })
}

const LAB_GATE_PUBLIC_MESSAGE: &str =
    "Lab gate transport did not produce verified passing evidence";

/// Allow runner startup, workspace verification and receipt transfer in
/// addition to the independent dependency setup and gate command budgets.
const LAB_GATE_RECEIPT_MARGIN: std::time::Duration = std::time::Duration::from_secs(120);

fn gate_job_budget(request: &LabGateRequest) -> std::time::Duration {
    let command = std::time::Duration::from_secs(request.timeout_seconds.max(1));
    if request.environment.hydrate_dependencies && !request.preflight_only {
        command.saturating_add(LAB_GATE_SETUP_LIMIT)
    } else {
        command
    }
}

/// Whether a transport failure is a controller-side configuration error that
/// was rejected before any runner job existed (for example a missing runner
/// `secret_env` ref). It carries no gate output, so its message is safe to
/// surface, and nothing changes between retries, so it is not retryable
/// (#16121).
fn is_pre_handoff_configuration_error(error: &Error) -> bool {
    error.code.as_str().starts_with("validation.")
        && error.retryable != Some(true)
        && error
            .details
            .get("job_id")
            .is_none_or(serde_json::Value::is_null)
}

/// Carry the redacted cause through the public transport error so the gate
/// report does not replace actionable diagnostics with a generic message.
fn lab_gate_public_error(error: &Error, artifact_ref: String) -> Error {
    let mut details = serde_json::json!({
        "entry_path": error.details.get("entry_path"),
        "stage": error.details.get("stage"),
        "classification": error.details.get("classification"),
        "attempts": error.details.get("attempts"),
        "last_error": error.details.get("last_error"),
        "gate_disposition": error.details.get("gate_disposition"),
        "job_id": error.details.get("job_id"),
        "readiness_reasons": error.details.get("readiness_reasons"),
        // The admission verdict must survive the public wrapper, or the
        // substrate wait classifies a pressure refusal as permanent (#18058).
        "reasons": error.details.get("reasons"),
        "transient": error.details.get("transient"),
        "pre_spawn_failure": error.details.get("pre_spawn_failure"),
        "accepted_job_unsettled": error.details.get("accepted_job_unsettled"),
        "artifact_ref": artifact_ref,
    });
    details["diagnostic"] = homeboy_core::redaction::redact_json(&serde_json::json!({
        "code": error.code.as_str(), "message": error.message, "details": error.details,
    }));
    let replaced = homeboy_agents::agent_task_gate::GATE_REPLACED_DETAIL;
    if error.details[replaced] == true {
        details[replaced] = serde_json::json!(true);
    }
    if error.code == homeboy_core::ErrorCode::RunnerJobCancelled {
        details["problem"] = homeboy_core::redaction::redact_json(&error.details["problem"]);
    }
    let cause = homeboy_core::redaction::redact_string(&error.message);
    let configuration_error = is_pre_handoff_configuration_error(error);
    if configuration_error {
        details["pre_handoff_configuration_error"] = serde_json::json!(true);
    }
    details["cause_message"] = serde_json::json!(cause);
    let mut public = Error::new(
        error.code,
        format!("{LAB_GATE_PUBLIC_MESSAGE}: {cause}"),
        details,
    );
    public.retryable = if configuration_error {
        Some(false)
    } else {
        error.retryable
    };
    public
}

/// A terminal job without receipt evidence did not judge the candidate. Keep
/// this out of the validation/configuration class so Cook's existing transport
/// retry budget can regate it (#17841).
fn missing_terminal_receipt(job_id: &str, problem: &str) -> Error {
    Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        problem,
        serde_json::json!({
            "field": "gate.receipt",
            "problem": problem,
            "job_id": job_id,
            "stage": "terminal_projection",
            "gate_disposition": "unavailable",
        }),
    )
    .with_retryable(true)
}

/// A gate job cancelled on the runner (for example an operator cancelling a
/// hung job) never judged the candidate, whatever its events or exit code
/// say. It is one non-execution: the gate is unavailable and the candidate
/// stays `candidate_recoverable` for `agent-task recover <run> --regate`. It
/// is not a transport failure, which would block the Cook on a runner
/// connection that is healthy (#19703).
fn cancelled_terminal_gate(job_id: &str, reason: Option<&str>) -> Error {
    let reason = reason.unwrap_or("runner did not report a cancellation cause");
    Error::new(
        homeboy_core::ErrorCode::RunnerJobCancelled,
        format!("Lab gate job `{job_id}` was cancelled on the runner before it reported a verdict ({reason}); the candidate is preserved unverified"),
        serde_json::json!({
            "field": "gate.receipt",
            "problem": reason,
            "job_id": job_id,
            "stage": "terminal_projection",
            "gate_disposition": "unavailable",
        }),
    )
    .with_retryable(true)
}

/// A gate job that printed nothing ended before gate-execute could report:
/// name its exit code, the runner's resource-guard verdict that stopped it,
/// and its stderr tail, instead of a receipt parse error.
fn gate_printed_nothing(
    job_id: &str,
    result: &serde_json::Value,
    stderr: &str,
    private: bool,
) -> Error {
    let exit_code = result.get("exit_code").and_then(serde_json::Value::as_i64);
    let violation = result
        .pointer("/metrics/guard_violation")
        .cloned()
        .and_then(|value| {
            serde_json::from_value::<homeboy_runner_contract::RunnerResourceGuardViolation>(value)
                .ok()
        });
    let exit = exit_code.map_or("without an exit code".to_string(), |code| {
        format!("with exit code {code}")
    });
    let cause = match (&violation, private) {
        (Some(violation), _) => format!(": {}", violation.operator_message()),
        (None, false) if !stderr.trim().is_empty() => {
            let lines = stderr.lines().collect::<Vec<_>>();
            format!(
                "; stderr: {}",
                homeboy_core::redaction::redact_string(
                    &lines[lines.len().saturating_sub(20)..].join("\n")
                )
            )
        }
        _ => String::new(),
    };
    let message = format!("Lab gate job `{job_id}` ended {exit} before printing its result{cause}");
    Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        message,
        serde_json::json!({
            "stage": "terminal_projection",
            "job_id": job_id,
            "exit_code": exit_code,
            "resource_guard": violation,
            "gate_disposition": "unavailable",
        }),
    )
    .with_retryable(true)
}

/// A terminal gate job without a receipt never judged the candidate. Preserve
/// an explicit validation refusal; otherwise the missing evidence is a
/// retryable transport failure (#18121).
fn missing_terminal_artifact_evidence(
    job_id: &str,
    receipt_file: &str,
    envelope: &serde_json::Value,
    stdout_bytes: usize,
    stderr: &str,
    private: bool,
) -> Error {
    let code = terminal_envelope_error_code(envelope).and_then(serde_json::Value::as_str);
    let envelope_message = || {
        envelope
            .pointer("/diagnostics/message")
            .or_else(|| envelope.pointer("/error/message"))
            .or_else(|| envelope.get("message"))
            .or_else(|| envelope.get("summary"))
            .and_then(serde_json::Value::as_str)
    };
    if code == Some(homeboy_core::ErrorCode::StorageExhausted.as_str())
        || envelope_message().is_some_and(homeboy_core::error::message_reports_storage_exhaustion)
    {
        return Error::storage_exhausted("Lab runner gate setup ran out of space", None)
            .with_retryable(true);
    }
    // The runner reported that it never judged the candidate (for example a
    // workspace that is not the admitted candidate): keep its named cause and
    // stage, retryable, so the same candidate is re-gated (#20079).
    if code == Some(homeboy_core::ErrorCode::RunnerLabTransportFailure.as_str()) {
        let details = envelope
            .pointer("/diagnostics/details")
            .or_else(|| envelope.pointer("/error/details"));
        let stage = details
            .and_then(|details| details.get("stage"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("terminal_projection");
        return Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            homeboy_core::redaction::redact_string(
                envelope_message().unwrap_or("runner did not judge the Lab gate candidate"),
            ),
            serde_json::json!({
                "stage": stage,
                "job_id": job_id,
                "gate_disposition": "unavailable",
                "runner_details": details.map(homeboy_core::redaction::redact_json),
            }),
        )
        .with_retryable(true);
    }
    if let Some(code) = code.filter(|code| code.starts_with("validation.")) {
        let message = envelope_message().unwrap_or("runner rejected the Lab gate request");
        return Error::new(
            homeboy_core::ErrorCode::from_str(code)
                .unwrap_or(homeboy_core::ErrorCode::ValidationInvalidArgument),
            homeboy_core::redaction::redact_string(message),
            serde_json::json!({
                "stage": "terminal_projection",
                "job_id": job_id,
                "error_code": code,
            }),
        )
        .with_retryable(false);
    }
    let diagnostic = terminal_envelope_diagnostic(envelope, stdout_bytes);
    let location = format!("runner job `{job_id}` wrote no receipt location for `{receipt_file}`");
    let message = if private {
        format!("private runner gate did not return terminal artifact evidence: {location}")
    } else {
        format!(
            "runner gate did not return terminal artifact evidence: {location}; envelope {diagnostic}; stderr: {}",
            homeboy_core::redaction::redact_string(stderr)
        )
    };
    Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        message,
        serde_json::json!({
            "stage": "terminal_projection",
            "operation": "read terminal gate receipt location",
            "job_id": job_id,
            "receipt_path": receipt_file,
            "gate_disposition": "unavailable",
            "diagnostic": diagnostic,
        }),
    )
    .with_retryable(true)
}

/// A job that terminated before spawning its child (an expired pre-spawn
/// reservation) has no receipt because it never ran the gate. Name that, so
/// the placement layer re-admits it instead of reporting a lost receipt.
fn terminal_receipt_stream<'a>(result: &'a serde_json::Value, job_id: &str) -> Result<&'a str> {
    if let Ok(failure) = serde_json::from_value::<homeboy_core::api_jobs::RemoteRunnerPreSpawnFailure>(
        result.clone(),
    ) {
        return Err(
            homeboy_agents::agent_task_gate::placement::gate_job_never_spawned(job_id, &failure),
        );
    }
    result
        .get("stdout")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            missing_terminal_receipt(job_id, "terminal runner gate has no receipt stream")
        })
}

fn terminal_envelope_error_code(value: &serde_json::Value) -> Option<&serde_json::Value> {
    value
        .pointer("/diagnostics/code")
        .or_else(|| value.pointer("/error/code"))
        .or_else(|| value.get("error_code"))
}

/// Summarize a non-receipt envelope without copying arbitrary gate output.
fn terminal_envelope_diagnostic(value: &serde_json::Value, stdout_bytes: usize) -> String {
    let diagnostic = homeboy_core::redaction::redact_json(&serde_json::json!({
        "schema": value.get("schema"),
        "success": value.get("success"),
        "summary": value.get("summary"),
        "error_code": terminal_envelope_error_code(value),
        "stdout_bytes": stdout_bytes,
    }));
    diagnostic.to_string()
}

/// Secret identity names the admitted component's and the gate-tested
/// components' test capabilities declare.
///
/// A Lab gate runs `homeboy review test <component>` on the runner, where the
/// extension child requires its declared `test.secret_env` (for example a test
/// database). Declaring the names on the exec lets the runner resolve them from
/// its own runner-deferred `secret_env` refs; no controller value crosses
/// (#15824). On a monorepo the gate may test a nested component other than the
/// admitted one, so its declarations are included too (#19187). Only names a
/// relevant component's test extension declares are requested, so unrelated
/// runner secrets never reach a gate. An unresolvable component or declaration
/// yields no names and the gate reports its own error, as before.
fn gate_test_secret_env_names(
    environment: &homeboy_agents::agent_task_gate::AgentTaskGateEnvironmentPolicy,
    cwd: &Path,
    gate_argv: &[String],
) -> Vec<String> {
    use homeboy_agents::agent_task_gate::{gate_test_secret_env_names, resolve_gate_component};
    gate_test_secret_env_names(
        resolve_gate_component(environment, cwd).as_ref(),
        cwd,
        [gate_argv],
    )
}

fn lab_gate_exec_options(
    command: Vec<String>,
    run_id: &str,
    secret_env_names: Vec<String>,
) -> crate::RunnerExecOptions {
    crate::RunnerExecOptions {
        command,
        run_id: Some(run_id.to_string()),
        job_kind: Some("gate"),
        print_handoff: false,
        detach_after_handoff: true,
        secret_env_names,
        ..Default::default()
    }
}

/// One submitted gate job, from the daemon's capacity queue to admission.
///
/// A queued job has started nothing: the client reports what it waits for,
/// and a stop withdraws the job without a start fence. The start fence is
/// written once, when the daemon first reports the job out of its queue,
/// rather than at submission, so a client that never got capacity leaves no
/// fence behind (#18042, the Lab half of #16283).
struct GateJobStart<'a> {
    runner_id: &'a str,
    admitted: std::cell::Cell<bool>,
}

impl<'a> GateJobStart<'a> {
    fn new(runner_id: &'a str) -> Self {
        Self {
            runner_id,
            admitted: std::cell::Cell::new(false),
        }
    }

    fn observe(
        &self,
        status: homeboy_core::api_jobs::JobStatus,
        job_id: &str,
        fence: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if status == homeboy_core::api_jobs::JobStatus::Queued {
            homeboy_core::foreground_wait::waiting(
                homeboy_core::foreground_wait::WaitSubject::runner_queue(self.runner_id, job_id),
            );
            return Ok(());
        }
        if !self.admitted.replace(true) {
            homeboy_core::foreground_wait::admitted();
            fence()?;
        }
        Ok(())
    }

    fn admitted(&self) -> bool {
        self.admitted.get()
    }
}

/// When an admitted Lab gate job last showed output. The daemon stamps the
/// job's `updated_at_ms` with every event it appends, each gate output line
/// included, so a changed stamp is the gate's activity. The change is timed on
/// this controller's clock, so runner clock skew cannot age it (#20241).
#[derive(Default)]
struct LabGateActivity {
    last: std::cell::Cell<Option<(u64, std::time::Instant)>>,
}

impl LabGateActivity {
    /// Time since the job's last observed activity. A job still queued for
    /// capacity has produced no output yet.
    fn last_progress_ms_ago(
        &self,
        job: &homeboy_core::api_jobs::Job,
        now: std::time::Instant,
    ) -> Option<u128> {
        if job.status == homeboy_core::api_jobs::JobStatus::Queued {
            return None;
        }
        let changed_at = match self.last.get() {
            Some((stamp, at)) if stamp == job.updated_at_ms => at,
            _ => now,
        };
        self.last.set(Some((job.updated_at_ms, changed_at)));
        Some(now.saturating_duration_since(changed_at).as_millis())
    }
}

/// The gate's supervisor cancelled it, or the foreground client running it
/// was signalled or outlived its admission bound (#18042).
fn gate_stop_requested(supervision: Option<&GateSupervision>) -> bool {
    supervision.is_some_and(|policy| (policy.is_cancelled)())
        || homeboy_core::foreground_wait::stop_requested().is_some()
}

/// Losing sight of an admitted gate job is not evidence against it: the job
/// keeps running on the Lab, and cancelling it needs the same transport that
/// was just lost. Cancel only for a supervisor cancellation, a heartbeat
/// failure, an overrun budget, or an authoritative observation failure.
fn observation_failure_cancels_job(
    error: &Error,
    supervisor_cancelled: bool,
    heartbeat_failed: bool,
) -> bool {
    supervisor_cancelled
        || heartbeat_failed
        || !crate::execution::daemon_observation_was_lost(error)
}

/// One Lab workspace a gate materializes (its declared resource package or
/// its candidate snapshot).
///
/// The gate's durable controller run (`lab-gate-*`) owns the workspace lease,
/// so prune can resolve the owner's authority, and the run-scoped
/// [`crate::MaterializedWorkspace`] handle releases it on drop: reaped when the
/// gate fails before any runner job exists or once the accepted job's terminal
/// state is observed, and retained for job reconciliation when that terminal
/// state is never observed.
struct GateWorkspace {
    sync: crate::RunnerWorkspaceSyncOutput,
    handle: Option<crate::MaterializedWorkspace>,
    cleanup_phase: String,
}

impl Drop for GateWorkspace {
    fn drop(&mut self) {
        homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time_ok(self.cleanup_phase.clone(), || drop(self.handle.take()));
    }
}

impl GateWorkspace {
    /// The runner accepted the gate job that executes against this workspace.
    /// Until its terminal state is observed, the live job keeps the workspace.
    fn admitted(&mut self, job_id: &str, daemon_generation: Option<&str>) {
        self.handle
            .as_mut()
            .expect("active workspace")
            .retain_for_reconciliation(job_id, daemon_generation);
    }

    /// The accepted gate job reached an authoritatively observed terminal state.
    fn terminal(&mut self, outcome: crate::WorkspaceTerminalOutcome) {
        self.handle
            .as_mut()
            .expect("active workspace")
            .set_terminal_outcome(outcome);
    }

    /// A dependency install that failed in this workspace is reproduced
    /// where it ran (the `cwd` its failure names), so the workspace outlives
    /// the gate as failure evidence instead of being reaped with it.
    fn settled_setup(
        &mut self,
        setup: &[homeboy_agents::agent_task_gate::AgentTaskGateSetupEvidence],
    ) {
        if setup
            .iter()
            .any(|step| step.status == homeboy_core::deps::DependencyHydrationStatus::Failed)
        {
            self.handle
                .as_mut()
                .expect("active workspace")
                .retain_failure_evidence();
        }
    }
}

fn materialize_gate_workspace(
    runner_id: &str,
    path: &Path,
    run_id: &str,
    options: crate::RunnerWorkspaceSyncOptions,
    phase: &str,
    control: &crate::WorkspaceControl,
) -> Result<GateWorkspace> {
    let (sync, _) = crate::sync_workspace(
        runner_id,
        crate::RunnerWorkspaceSyncOptions {
            path: path.display().to_string(),
            run_isolation_token: Some(run_id.to_string()),
            ..options
        },
        &control.clone().with_transfer_phase(phase),
    )?;
    Ok(owned_gate_workspace(runner_id, sync, phase))
}

fn owned_gate_workspace(
    runner_id: &str,
    sync: crate::RunnerWorkspaceSyncOutput,
    phase: &str,
) -> GateWorkspace {
    let handle = crate::MaterializedWorkspace::new(
        runner_id.to_string(),
        sync.remote_path.clone(),
        None,
        crate::WorkspaceCleanupPolicy::DeleteAlways,
    );
    GateWorkspace {
        sync,
        handle: Some(handle),
        cleanup_phase: format!("{phase}.cleanup"),
    }
}

/// Materialize the gate's candidate workspace from a private checkout of
/// exactly the admitted candidate, never the controller checkout's current
/// state, so a branch or base that advances after the candidate was
/// fingerprinted cannot change what the gate sees (#20079). The checkout is
/// the repository root the fingerprint names; a subdirectory candidate gates
/// from its subpath inside it (#17235).
fn gate_materialize_phase(request: &LabGateRequest) -> &'static str {
    if request.preflight_only {
        "stage.gate_toolchain_preflight.lab.materialize"
    } else {
        "gate.lab.materialize"
    }
}

fn materialize_gate_candidate(
    request: &LabGateRequest,
    cwd: &Path,
    run_id: &str,
    control: &crate::WorkspaceControl,
) -> Result<GateWorkspace> {
    let phase = gate_materialize_phase(request);
    if let Some(sync) = crate::workspace::sync_gate_tree(request, cwd, run_id, phase, control)? {
        return Ok(owned_gate_workspace(&request.runner_id, sync, phase));
    }
    let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::current();
    let checkout = timer.time_live(format!("{phase}.checkout"), || {
        control.checkpoint()?;
        request.pinned_candidate_checkout_with(
            cwd,
            Some(&|| control.checkpoint()),
            |path, args, action| control.run_git(path, args, action),
        )
    })?;
    timer.time_live(format!("{phase}.prepare.snapshot_fallback"), || {
        let changed_since_base = match crate::workspace::gate_checkout_base(request) {
            // Preserve a named lint ref for snapshot sync, not just its commit.
            Some(base) if base.required => Some(base.revision.to_owned()),
            Some(base) => base.resolve(checkout.root(), control)?,
            None => None,
        };
        materialize_gate_workspace(
            &request.runner_id,
            checkout.root(),
            run_id,
            crate::RunnerWorkspaceSyncOptions {
                mode: crate::RunnerWorkspaceSyncMode::SnapshotGit,
                changed_since_base,
                ..Default::default()
            },
            phase,
            control,
        )
    })
}

fn materialize_gate_resources(
    runner_id: &str,
    path: &Path,
    run_id: &str,
    phase: &str,
    control: &crate::WorkspaceControl,
) -> Result<GateWorkspace> {
    materialize_gate_workspace(
        runner_id,
        path,
        run_id,
        crate::RunnerWorkspaceSyncOptions {
            mode: crate::RunnerWorkspaceSyncMode::Snapshot,
            exact_snapshot: true,
            ..Default::default()
        },
        phase,
        control,
    )
}

struct GateResources {
    workspace: GateWorkspace,
    inputs: Vec<homeboy_agents::agent_task_gate::AgentTaskGateExtensionInput>,
    sealed: homeboy_agents::agent_task_gate::placement::SealedExtensionResources,
}

fn select_gate_resources(
    request: &LabGateRequest,
    tmp_dir: &Path,
    run_id: &str,
    setup: Option<&mut workspace_reuse::AttemptSetup>,
    step: &impl Fn(&str) -> Result<crate::WorkspaceControl>,
    require_features: impl FnOnce(&[String]) -> Result<()>,
) -> Result<GateResources> {
    let inputs = &request.environment.extension_inputs;
    if let Some(setup) = setup {
        if let Some(resources) = setup.resources.take() {
            if workspace_reuse::live_workspace(&resources.workspace).is_ok() {
                if resources.workspace.sync.runner_id == request.runner_id
                    && resources.inputs == *inputs
                {
                    require_features(&resources.sealed.required_features)?;
                    return Ok(resources);
                }
                setup.resources = Some(resources);
            }
        }
    }
    let root = tmp_dir.join("declared-gate-resources");
    std::fs::create_dir_all(&root).map_err(|error| Error::internal_io(error.to_string(), None))?;
    let mut sealed =
        seal_extension_resources_with_features(&root, inputs).map_err(|mut error| {
            error.details["stage"] = serde_json::json!("extension_materialization");
            error
        })?;
    // Verify the actual sealed closure even if the declared requirements were empty.
    require_features(&sealed.required_features)?;
    // A non-secret descriptor gives even an empty closure an owned snapshot.
    std::fs::write(root.join("resources.json"), b"{}")
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    let workspace = materialize_gate_resources(
        &request.runner_id,
        &root,
        run_id,
        gate_materialize_phase(request),
        &step("transferring resources")?,
    )
    .map_err(gate_materialization_error)?;
    for resource in &mut sealed.inputs {
        let relative = Path::new(&resource.source)
            .strip_prefix(&root)
            .map_err(|_| {
                Error::invalid_argument(
                    "gate.resources",
                    "sealed extension is outside its owned resource package",
                )
            })?;
        resource.source = Path::new(&workspace.sync.remote_path)
            .join(relative)
            .display()
            .to_string();
    }
    Ok(GateResources {
        workspace,
        inputs: inputs.clone(),
        sealed,
    })
}

fn gate_materialization_control(
    base: &crate::WorkspaceControl,
    supervision: Option<&GateSupervision>,
    status: AgentTaskGateLiveStatus,
) -> crate::WorkspaceControl {
    let supervision = supervision.cloned();
    // A workspace fallback can check control again after an error. Once a
    // heartbeat write fails, that check must still stop the materialization.
    let heartbeat = std::sync::Mutex::new(Ok(None::<std::time::Instant>));
    base.clone().with_checkpoint_observer(Arc::new(move || {
        if gate_stop_requested(supervision.as_ref()) {
            return Err(Error::new(
                homeboy_core::ErrorCode::InternalUnexpected,
                "Lab gate materialization cancelled",
                serde_json::json!({"gate_disposition": "cancelled", "stage": "materialization"}),
            ));
        }
        if let Some(policy) = &supervision {
            let mut heartbeat = heartbeat
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let last = heartbeat.as_ref().map_err(Error::clone)?;
            if last.is_none_or(|last| last.elapsed() >= policy.heartbeat_interval) {
                *heartbeat = policy
                    .before_submission_heartbeat(&status, "materialization")
                    .map(|()| Some(std::time::Instant::now()));
                heartbeat.as_ref().map_err(Error::clone)?;
            }
        }
        Ok(())
    }))
}

fn gate_materialization_error(mut error: Error) -> Error {
    if error.details["workspace_sync"]["timed_out"] == true {
        error.details["stage"] = serde_json::json!("source_materialization");
        error.details["classification"] = serde_json::json!(DEPENDENCY_SETUP_TIMEOUT);
        error.details["gate_disposition"] = serde_json::json!("unavailable");
    }
    error
}

// The candidate couldn't be installed, and no gate job was submitted. Do
// not mistake a missing pinned object closure for a capacity/admission wait.
fn gate_candidate_materialization_error(mut error: Error) -> Error {
    if error.details["reason"] == "controller_git_object_closure_unavailable" {
        error.details["stage"] = serde_json::json!("candidate_materialization");
        error.details["gate_disposition"] = serde_json::json!("unavailable");
        return error.with_retryable(false);
    }
    gate_materialization_error(error)
}

/// Placement discovery only offers runners that are ready now; it does not
/// wait or reconnect on behalf of a gate that has not been placed yet.
fn observe_ready_gate_runner(
    runner: &crate::Runner,
) -> Result<Option<crate::RunnerAdmissionSnapshot>> {
    let snapshot = crate::runner_admission_snapshot(
        &runner.id,
        None,
        crate::RunnerAdmissionReadiness::Observation,
    )?;
    let exact = require_exact_runner_version(&runner.settings);
    Ok((snapshot.summary.accepting_jobs
        && snapshot.status.connected
        && lab_runner_admission_refusal(&snapshot.status, exact).is_none())
    .then_some(snapshot))
}

// Observe identity/freshness, not a prediction of host capacity. The
// executing daemon owns the durable capacity queue.
fn require_gate_admission(snapshot: &crate::RunnerAdmissionSnapshot, exact: bool) -> Result<()> {
    let status = &snapshot.status;
    let runner_id = &status.runner_id;
    let refusal = lab_runner_admission_refusal(status, exact);
    let next_action = snapshot.summary.next_action.as_deref();
    match refusal {
        // A disconnected tunnel cannot establish current lease freshness.
        // Keep the existing reconnect wait, even if its last lease was stale.
        None | Some(LabRunnerAdmissionRefusal::LeaseNotFresh { .. }) if !status.connected => {
            let action =
                homeboy_core::substrate_wait::runner_wait_next_action(runner_id, "not_connected");
            Err(lab_gate_admission_error(
                runner_id,
                "not_connected",
                if refusal.is_some() {
                    "not_observed"
                } else {
                    "fresh"
                },
                Some(&action),
            ))
        }
        Some(refusal) => {
            let transient = refusal.transient_reason();
            let freshness = match refusal {
                LabRunnerAdmissionRefusal::LeaseNotFresh { .. } if transient.is_some() => {
                    "not_observed"
                }
                _ => refusal.code(),
            };
            Err(lab_gate_admission_error(
                runner_id,
                transient.unwrap_or_else(|| refusal.code()),
                freshness,
                next_action,
            ))
        }
        None => {
            let disk_pressure = homeboy_core::lab_capacity::WORKSPACE_DISK_PRESSURE;
            if snapshot
                .summary
                .reasons
                .iter()
                .any(|reason| reason == disk_pressure)
            {
                return Err(lab_gate_admission_error(
                    runner_id,
                    disk_pressure,
                    "fresh",
                    next_action,
                ));
            }
            Ok(())
        }
    }
}

/// Stage admitted data once per digest, independently of candidate workspaces.
pub(crate) fn materialize_gate_inputs(
    runner: &crate::Runner,
    inputs: &[homeboy_agents::agent_task_gate::data_inputs::GateInput],
) -> Result<Option<(String, Vec<serde_json::Value>)>> {
    if inputs.is_empty() {
        return Ok(None);
    }
    let root = format!(
        "{}/_homeboy_gate_inputs",
        runner
            .workspace_root
            .as_deref()
            .ok_or_else(|| Error::invalid_argument("gate_input", "runner needs workspace_root"))?
            .trim_end_matches('/')
    );
    let local_root = homeboy_agents::agent_task_gate::data_inputs::store_root()?;
    if runner.kind == crate::RunnerKind::Local {
        let mut evidence = Vec::new();
        for input in inputs {
            let (local, _lease) = input.open(&local_root)?;
            let hit = input.materialize(&local, Path::new(&root))?;
            evidence.push(serde_json::json!({"id":input.id,"digest":input.digest,"size_bytes":input.size_bytes,"store_hit":hit}));
        }
        return Ok(Some((root, evidence)));
    }
    let transfer = crate::transport::RunnerFileTransfer::for_runner(runner)?;
    let mut evidence = Vec::new();
    for input in inputs {
        let (local, _lease) = input.open(&local_root)?;
        let store_hit = materialize_remote_gate_input(&transfer, input, &local, Path::new(&root))?;
        evidence.push(serde_json::json!({"id":input.id,"digest":input.digest,"size_bytes":input.size_bytes,"store_hit":store_hit}));
    }
    Ok(Some((root, evidence)))
}

pub(crate) const GATE_INPUT_TRANSFER_TIMEOUT: std::time::Duration = LAB_GATE_SETUP_LIMIT;

/// A hit only needs a shared lock, even while a gate is reading this digest.
fn materialize_remote_gate_input(
    transfer: &crate::transport::RunnerFileTransfer,
    input: &homeboy_agents::agent_task_gate::data_inputs::GateInput,
    local: &Path,
    root: &Path,
) -> Result<bool> {
    let destination = input.path_in(root)?;
    let remote = destination.to_string_lossy();
    if transfer.gate_input_store_hit(&remote, &input.digest, input.directory) {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        transfer.publish_gate_input(local, &remote, &input.digest, input.directory)
    }
    #[cfg(not(unix))]
    {
        let _ = local;
        Err(Error::invalid_argument(
            "gate_input",
            "remote gate input transfer requires Unix",
        ))
    }
}

fn observe_gate_runner_capabilities(
    session: Option<&crate::RunnerSession>,
) -> GateRunnerCapabilities {
    let body = session
        .and_then(|session| session.local_url.as_deref())
        .and_then(|url| crate::connection::daemon_version_body(url).ok());
    let mut advertised = gate_runner_capabilities(body.as_ref());
    if advertised.version.is_none() {
        advertised.version = session.map(|session| session.homeboy_version.clone());
    }
    advertised
}

fn gate_runner_capabilities(body: Option<&serde_json::Value>) -> GateRunnerCapabilities {
    let data = body.map(|body| body.get("data").unwrap_or(body));
    GateRunnerCapabilities {
        version: data
            .and_then(|data| data["version"].as_str())
            .map(str::to_owned),
        optional: data
            .and_then(|data| data.get("runner_optional_capabilities"))
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default(),
    }
}

/// Fail closed before staging or sending readiness contracts (#18051).
fn require_resolve_only_capability(
    runner_id: &str,
    advertised: &GateRunnerCapabilities,
) -> Result<()> {
    let id = homeboy_lab_contract::GATE_READINESS_RESOLVE_ONLY_CAPABILITY;
    if advertised
        .optional
        .iter()
        .any(|capability| capability.id == id && capability.version >= 1)
    {
        return Ok(());
    }
    let command = format!("homeboy runner refresh-homeboy {runner_id}");
    // `controller_version`/`runner_version` mark this as runner build skew,
    // so the gate waits for convergence (#18477) instead of failing the Cook.
    let runner_version = advertised.version.as_deref().unwrap_or("unknown");
    Err(Error::new(
        homeboy_core::ErrorCode::RunnerVersionSkew,
        format!("runner `{runner_id}` does not advertise `{id}` v1; run `{command}`"),
        serde_json::json!({
            "runner_id": runner_id,
            "controller_version": crate::controller_identity::compatibility_controller_identity().version,
            "runner_version": runner_version,
            "required_capability": {"id": id, "version": 1},
            "gate_disposition": "unavailable",
            "stage": "readiness_capability",
            "convergence_commands": [command],
        }),
    )
    .with_retryable(true))
}

fn confirm_daemon_gate_tools(session: &crate::RunnerSession, names: &[&str]) -> bool {
    let Ok(data) = crate::execution::daemon_api_post_json_for_session_with_timeout(
        session,
        homeboy_core::daemon::gate_tool_lookup::PATH,
        &serde_json::json!({"names": names}),
        None,
        crate::readonly_probe::DEFAULT_READONLY_PROBE_TIMEOUT,
    ) else {
        return false;
    };
    crate::execution::canonical_daemon_body(&data, "resolve gate tools")
        .ok()
        .and_then(|body| body.get("resolved"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|resolved| {
            resolved
                .iter()
                .map(serde_json::Value::as_str)
                .eq(names.iter().copied().map(Some))
        })
}

fn admit_gate_runner(
    request: &LabGateRequest,
    supervision: Option<&GateSupervision>,
) -> Result<(
    crate::Runner,
    crate::RunnerAdmissionSnapshot,
    Option<GateRunnerCapabilities>,
)> {
    if gate_stop_requested(supervision)
        || supervision.is_some_and(|policy| policy.replaces_lab_runner(&request.runner_id))
    {
        let mut error =
            Error::invalid_argument("gate.placement", "Lab gate was cancelled before admission");
        error.details["gate_disposition"] = serde_json::json!("cancelled");
        error.details["stage"] = serde_json::json!("admission");
        return Err(error);
    }
    let runner = crate::load(&request.runner_id)?;
    let snapshot = crate::runner_admission_snapshot(
        &request.runner_id,
        None,
        crate::RunnerAdmissionReadiness::Observation,
    )?;
    require_gate_admission(&snapshot, require_exact_runner_version(&runner.settings))?;
    let status = &snapshot.status;
    let resolve_only = request.toolchains.iter().any(|tool| tool.resolve_only);
    let mut advertised = None;
    if resolve_only || !request.required_environment_features.is_empty() {
        // Observe the executing daemon, not the installed CLI or a cached version.
        let capabilities = observe_gate_runner_capabilities(status.session.as_ref());
        require_environment_features(
            &request.runner_id,
            &request.required_environment_features,
            &capabilities,
        )?;
        if resolve_only {
            require_resolve_only_capability(&request.runner_id, &capabilities)?;
        }
        advertised = Some(capabilities);
    }
    Ok((runner, snapshot, advertised))
}

fn execute_owned(
    cwd: &Path,
    request: &LabGateRequest,
    supervision: Option<&GateSupervision>,
    run_id: &str,
    mut setup: Option<&mut workspace_reuse::AttemptSetup>,
) -> Result<LabGateReceipt> {
    let (runner, snapshot, advertised) = admit_gate_runner(request, supervision)?;
    let status = &snapshot.status;
    let base =
        crate::WorkspaceControl::before(Some(std::time::Instant::now() + LAB_GATE_SETUP_LIMIT))
            .with_no_progress_timeout(LAB_GATE_SETUP_NO_PROGRESS_LIMIT);
    let step = |name: &str| {
        let control = gate_materialization_control(
            &base,
            supervision,
            AgentTaskGateLiveStatus {
                preparation_step: Some(String::from(name)),
                visibility: request.visibility,
                reveal_policy: request.reveal_policy,
                ..Default::default()
            },
        );
        control.checkpoint().map_err(gate_materialization_error)?;
        Ok::<_, Error>(control)
    };
    step("preparing resources")?;
    let phase = gate_materialize_phase(request);
    let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::current();
    let mut resource_timing = timer.clone().into_guard(format!("{phase}.resources"));
    resource_timing.observe();
    let mut materialization_timing = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .into_guard(phase)
        .with_child_run(Some(run_id.to_string()));
    let resource_run = homeboy_core::engine::run_dir::RunDir::create()?;
    let resource_invocation = homeboy_core::engine::invocation::InvocationGuard::acquire(
        &resource_run,
        &Default::default(),
    )?;
    let tmp_dir = &resource_invocation.context().tmp_dir;
    let mut resources = select_gate_resources(
        request,
        tmp_dir,
        run_id,
        setup.as_deref_mut(),
        &step,
        |features| {
            if features.is_empty() {
                return Ok(());
            }
            let advertised = advertised
                .unwrap_or_else(|| observe_gate_runner_capabilities(status.session.as_ref()));
            require_environment_features(&request.runner_id, features, &advertised)
        },
    )?;
    let snapshot = &resources.workspace.sync;
    let sealed_provenance = &resources.sealed.provenance;
    resource_timing.complete(false);
    step("staging gate inputs")?;
    let input_store = timer.time(format!("{phase}.cache_hydration"), || {
        materialize_gate_inputs(&runner, &request.environment.data_inputs)
    })?;
    let control = step("transferring the candidate")?;
    let (mut candidate, reused, skip_hydration) = workspace_reuse::select_candidate_workspace(
        request,
        cwd,
        run_id,
        &control,
        setup.as_deref_mut(),
    )
    .map_err(gate_candidate_materialization_error)?;
    // Capture the expected provider plan before running the gate, not from its outputs.
    let plan = setup
        .as_deref_mut()
        .filter(|_| request.environment.hydrate_dependencies && !skip_hydration)
        .and_then(|setup| setup.dependency_plan(cwd, request).ok());
    let control = step("preparing the gate request")?;
    let binary = runner.settings.homeboy_path.as_deref().ok_or_else(|| {
        Error::invalid_argument(
            "gate.runtime",
            "Lab gate runner has no pinned Homeboy executable",
        )
    })?;
    let request_json = serde_json::to_vec(request).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("encode admitted Lab gate".to_string()),
        )
    })?;
    let request_file =
        private_input_file(tmp_dir, &format!("{run_id}-request.json"), &request_json)?;
    let resources_file = private_input_file(
        tmp_dir,
        &format!("{run_id}-resources.json"),
        &serde_json::to_vec(&resources.sealed.inputs)
            .map_err(|error| Error::internal_json(error.to_string(), None))?,
    )?;
    let receipt_file = homeboy_lab_contract::lab::handoff::runner_workspace_gate_receipt_path(
        &snapshot.remote_path,
        &uuid::Uuid::new_v4().to_string(),
    );
    let mut command = vec![
        binary.to_string(),
        "--placement".to_string(),
        "local".to_string(),
        "agent-task".to_string(),
        "gate-execute".to_string(),
        "--request".to_string(),
        format!("@{}", request_file.display()),
        "--resources".to_string(),
        format!("@{}", resources_file.display()),
        "--receipt-file".to_string(),
        receipt_file.clone(),
    ];
    let mut at_files = crate::lab_args::lab_at_file_specs(&command, cwd, &snapshot.remote_path)?;
    for spec in &mut at_files {
        spec.require_private();
    }
    timer.time(format!("{phase}.transfer.private_inputs"), || {
        crate::lab::offload::materialize_lab_at_files_on_runner(&request.runner_id, &at_files)
    })?;
    control.checkpoint().map_err(gate_materialization_error)?;
    materialization_timing.complete(false);
    command = crate::lab_args::remap_lab_at_file_args(&command, &at_files);
    let secret_env_names = gate_test_secret_env_names(&request.environment, cwd, &request.argv);
    let mut options = lab_gate_exec_options(command, run_id, secret_env_names);
    if setup
        .as_ref()
        .is_some_and(|setup| setup.should_capture_setup_paths(request, reused, skip_hydration))
    {
        options.env.insert(
            homeboy_agents::agent_task_gate::placement::LAB_GATE_CAPTURE_SETUP_PATHS_ENV
                .to_string(),
            "1".to_string(),
        );
    }
    if skip_hydration {
        options.env.insert(
            homeboy_agents::agent_task_gate::placement::LAB_GATE_REUSED_DEPENDENCY_ROOTS_ENV
                .to_string(),
            serde_json::to_string(&candidate.prepared_dependency_roots()?)?,
        );
    }
    if let Some((root, _)) = &input_store {
        options
            .env
            .insert("HOMEBOY_GATE_INPUT_STORE".to_string(), root.clone());
    }
    // The Lab charges this gate to its workflow/Cook owner's share, with the
    // runner job budget as its declared budget for queue ETAs. A Cook that itself
    // runs in a Lab job names that job as parent so the gate rides its slot.
    options
        .env
        .extend(homeboy_core::lab_capacity::runner_job_claim_env(
            &homeboy_agents::agent_task_gate::lab_admission_owner(&cwd.display().to_string()),
            request.environment.lab_priority.unwrap_or_else(|| {
                homeboy_core::lab_capacity::LabPriority::from_env_value(
                    std::env::var(homeboy_core::lab_capacity::LAB_PRIORITY_ENV)
                        .ok()
                        .as_deref(),
                )
            }),
            Some(gate_job_budget(request).as_secs()),
            homeboy_agents::agent_task_gate::lab_parent_job_id().as_deref(),
        ));
    // A readiness probe never runs the gate command: the Lab admits it through
    // its bounded readiness lane, not full gate capacity (#20123). A real gate
    // reserves its measured or declared CPU demand, not one slot (#19800,
    // #20171); the runner clamps it to its own CPUs.
    let weight = (!request.preflight_only).then(|| {
        homeboy_agents::agent_task_gate::gate_weight::resolve(
            &request.argv,
            request.declared_plan.as_ref(),
            &request.label,
            &request.environment,
            usize::MAX,
        )
    });
    match &weight {
        Some(weight) => options.env.extend(weight.lab_env()),
        None => {
            options.env.insert(
                homeboy_core::runner_pressure::ADMISSION_CLASS_ENV.to_string(),
                homeboy_core::runner_pressure::READINESS_ADMISSION_CLASS.to_string(),
            );
        }
    }
    // Materialization evidence for the receipt, known before the job exists,
    // so a later controller adopting the finished job records the same (#18727).
    let materialization = serde_json::json!({
        "gate_inputs": input_store
            .as_ref()
            .map(|(_, evidence)| evidence.clone())
            .unwrap_or_default(),
        "candidate_snapshot": candidate.workspace.sync.snapshot_identity,
        "candidate_workspace": if reused { "gate_workspace_reused" } else { &candidate.workspace.sync.workspace_cleanliness },
        "resource_snapshot": snapshot.snapshot_identity,
        "private_input_sha256": at_files.iter().map(|spec| &spec.content_sha256).collect::<Vec<_>>(),
    });
    let submission = |evidence_run_id: Option<&str>| {
        gate_job_submission(
            request,
            run_id,
            evidence_run_id,
            &receipt_file,
            &materialization,
            sealed_provenance,
        )
    };
    let mut execution = crate::RunnerExecRequest::new(&request.runner_id, options);
    execution.workspace_ref = Some(candidate.workspace_ref().to_string());
    let daemon_generation = status
        .session
        .as_ref()
        .and_then(|session| session.remote_daemon_lease_id.clone());
    // The start fence is not written here: the daemon may queue this job for
    // capacity, and a queued job has started nothing. It is written once the
    // daemon admits the job (see `on_status` below, #18042).
    step("submitting the gate")?;
    let output = match crate::exec_request(execution) {
        Ok((output, _)) => output,
        Err(error) => {
            // A lost exec response may still have been accepted by the daemon.
            // Keep that job's workspaces until reconciliation proves it ended.
            if let Some(job) =
                crate::lab::offload::accepted_runner_job_id(&request.runner_id, run_id)
            {
                let _ = homeboy_agents::agent_task_gate::execution_start::owned_job_submitted(
                    &request.runner_id,
                    &job.id,
                    run_id,
                );
                if gate_stop_requested(supervision) {
                    let _ = crate::runner_job_cancel(
                        &request.runner_id,
                        &job.id,
                        "gate cancelled during submission",
                    );
                }
                if !request.preflight_only {
                    // Best effort: recovery can still read this job's start.
                    if let Ok(submission) = submission(None) {
                        let _ = homeboy_agents::agent_task_gate::execution_start::job_submitted(
                            &request.runner_id,
                            &job.id,
                            &submission,
                        );
                    }
                }
                resources
                    .workspace
                    .admitted(&job.id, job.daemon_generation.as_deref());
                candidate
                    .workspace
                    .admitted(&job.id, job.daemon_generation.as_deref());
                return Err(gate_observation_error(error, &job.id));
            }
            return Err(error);
        }
    };
    let job_id = output.job_id.as_deref().ok_or_else(|| {
        Error::invalid_argument(
            "gate.receipt",
            "Lab gate output is missing its accepted job identity",
        )
    })?;
    resources
        .workspace
        .admitted(job_id, daemon_generation.as_deref());
    candidate
        .workspace
        .admitted(job_id, daemon_generation.as_deref());
    // Record the accepted job before waiting for the daemon to admit it, so a
    // controller that dies before its next poll leaves recovery the job whose
    // daemon start record stands in for the fence (#18709). A job that cannot
    // be recorded is withdrawn rather than left to start untracked.
    let tracked = homeboy_agents::agent_task_gate::execution_start::owned_job_submitted(
        &request.runner_id,
        job_id,
        run_id,
    );
    let tracked = tracked.and_then(|()| {
        if request.preflight_only {
            return Ok(());
        }
        submission(output.mirror_run_id.as_deref()).and_then(|submission| {
            homeboy_agents::agent_task_gate::execution_start::job_submitted(
                &request.runner_id,
                job_id,
                &submission,
            )
        })
    });
    if let Err(error) = tracked {
        let _ = crate::runner_job_cancel(
            &request.runner_id,
            job_id,
            "gate controller could not record the submitted job",
        );
        return Err(gate_observation_error(error, job_id));
    }
    let last_heartbeat = std::cell::Cell::new(None::<std::time::Instant>);
    let heartbeat_error = std::cell::RefCell::new(None);
    let stop_requested = std::cell::Cell::new(false);
    let job_start = GateJobStart::new(&request.runner_id);
    let mut followed_job_id = job_id.to_string();
    let previous_wait = std::cell::RefCell::new(None::<String>);
    let admission_wait = std::cell::RefCell::new(None::<(&'static str, _)>);
    let mut command_started_at = None;
    let activity = LabGateActivity::default();
    let mut runner_phase = None;
    let mut hydration = None;
    let on_status = |job: &homeboy_core::api_jobs::Job,
                     waiting_for: Option<&str>,
                     admission: &serde_json::Value,
                     events: &[homeboy_core::api_jobs::JobEvent]|
     -> Result<()> {
        let observed_id = job.id.to_string();
        let changed = followed_job_id != observed_id;
        if changed {
            followed_job_id.clone_from(&observed_id);
            resources
                .workspace
                .admitted(&observed_id, job.daemon_lease_id.as_deref());
            candidate
                .workspace
                .admitted(&observed_id, job.daemon_lease_id.as_deref());
            let record_replacement = || -> Result<()> {
                homeboy_agents::agent_task_gate::execution_start::owned_job_submitted(
                    &request.runner_id,
                    &observed_id,
                    run_id,
                )?;
                homeboy_agents::agent_task_lifecycle::record_runner_exec_job_identity(
                    run_id,
                    &request.runner_id,
                    &observed_id,
                    &output.remote_cwd,
                    &output.argv,
                )?;
                if !request.preflight_only {
                    homeboy_agents::agent_task_gate::execution_start::job_submitted(
                        &request.runner_id,
                        &observed_id,
                        &submission(output.mirror_run_id.as_deref())?,
                    )?;
                }
                Ok(())
            };
            record_replacement().inspect_err(|_| stop_requested.set(true))?;
        }
        if changed || waiting_for.is_some() {
            runner_phase = None;
            hydration = None;
            command_started_at = None;
        }
        let previous_phase = runner_phase;
        runner_phase = events
            .iter()
            .rev()
            .filter(|event| event.kind == homeboy_core::api_jobs::JobEventKind::Progress)
            .find_map(|event| match event.data.as_ref()?.get("phase")?.as_str()? {
                phase @ ("gate.lab.command" | "gate.lab.materialize.dependency_hydration") => {
                    Some(phase)
                }
                _ => None,
            })
            .map(|phase| phase == "gate.lab.command")
            .or(runner_phase);
        if runner_phase == Some(false) && hydration.is_none() && !job.status.is_terminal() {
            let mut guard = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                .into_wall_guard("gate.lab.materialize.dependency_hydration_observation");
            guard.observe();
            hydration = Some(guard);
        } else if runner_phase == Some(true) || job.status.is_terminal() {
            if let Some(mut guard) = hydration.take() {
                guard.complete(runner_phase != Some(true));
            }
        }
        command_started_at = command_started_at.or_else(|| {
            events
                .iter()
                .find(|event| {
                    event.kind == homeboy_core::api_jobs::JobEventKind::Progress
                        && event
                            .data
                            .as_ref()
                            .is_some_and(|data| data["phase"] == "gate.lab.command")
                })
                .map(|event| event.timestamp_ms)
        });
        let now = chrono::Utc::now();
        let elapsed_ms = gate_run_ms(
            command_started_at,
            job.finished_at_ms
                .unwrap_or(now.timestamp_millis().max(0) as u64),
        );
        if job.status == homeboy_core::api_jobs::JobStatus::Queued {
            let phase = lab_admission_wait_phase(request.preflight_only, waiting_for);
            let mut current = admission_wait.borrow_mut();
            if current.as_ref().is_none_or(|(timed, _)| *timed != phase) {
                // Close the previous wait before timing the next one.
                drop(current.take());
                *current = Some((
                    phase,
                    homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                        .into_guard(phase)
                        .with_child_run(Some(run_id.to_string())),
                ));
            }
        } else {
            drop(admission_wait.borrow_mut().take());
        }
        let waiting_for = (job.status == homeboy_core::api_jobs::JobStatus::Queued)
            .then(|| waiting_for.unwrap_or("admission"));
        let last_progress_ms_ago = activity.last_progress_ms_ago(job, std::time::Instant::now());
        if let Some(policy) = supervision {
            if changed
                || runner_phase != previous_phase
                || previous_wait.borrow().as_deref() != waiting_for
                || last_heartbeat
                    .get()
                    .is_none_or(|last| last.elapsed() >= policy.heartbeat_interval)
            {
                previous_wait.replace(waiting_for.map(str::to_owned));
                last_heartbeat.set(Some(std::time::Instant::now()));
                let status = homeboy_agents::agent_task_gate::AgentTaskGateLiveStatus {
                    command_started: runner_phase == Some(true),
                    visibility: request.visibility,
                    reveal_policy: request.reveal_policy,
                    elapsed_ms: u128::from(elapsed_ms),
                    queued_ms: job
                        .started_at_ms
                        .map(|start| u128::from(start.saturating_sub(job.created_at_ms))),
                    runner_job_id: Some(observed_id.clone()),
                    lab_run_id: Some(run_id.to_string()),
                    last_progress_ms_ago,
                    progress: None,
                    admission_wait: waiting_for.map(|reason| {
                        homeboy_agents::agent_task_gate::GateAdmissionWait {
                            waiting_for: reason.to_owned(),
                            next_check_at: chrono::Utc::now()
                                + crate::execution::DAEMON_TERMINAL_WAIT_MAX_BACKOFF,
                            cpu_weight: weight.as_ref().map(|weight| weight.cpus),
                            weight_source: weight.as_ref().map(|weight| weight.source.clone()),
                            runner_id: Some(request.runner_id.clone()),
                            detail: lab_admission_wait_detail(admission),
                            waiting_since: i64::try_from(job.created_at_ms)
                                .ok()
                                .and_then(chrono::DateTime::from_timestamp_millis),
                            budget_seconds: Some(request.timeout_seconds.max(1)),
                            held_since: admission["held_since_ms"]
                                .as_i64()
                                .and_then(chrono::DateTime::from_timestamp_millis),
                            queue_position: admission["queue_position"].as_u64(),
                            holders: admission["holders"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|id| id.as_str().map(str::to_owned))
                                .collect(),
                        }
                    }),
                    output_tail: String::new(),
                    preparation_step: None,
                };
                if let Err(error) = (policy.on_heartbeat)(&status) {
                    *heartbeat_error.borrow_mut() = Some(error.clone());
                    stop_requested.set(true);
                    return Err(error);
                }
            }
        }
        job_start.observe(job.status, &observed_id, || {
            if request.preflight_only {
                return Ok(());
            }
            // A fence that cannot be written must not leave the admitted job
            // running unfenced: the stop cancels it.
            homeboy_agents::agent_task_gate::execution_start::before_command_start()
                .inspect_err(|_| stop_requested.set(true))
        })
    };
    let cancelled = || {
        // A job still queued here started nothing; an operator who re-placed
        // the gate withdraws it so the gate runs at its new placement (#20563).
        let cancelled = stop_requested.get()
            || gate_stop_requested(supervision)
            || (!job_start.admitted()
                && supervision
                    .is_some_and(|policy| policy.replaces_lab_runner(&request.runner_id)));
        if cancelled {
            stop_requested.set(true);
        }
        cancelled
    };
    let terminal = crate::execution::observe_daemon_job_until_terminal_with(
        &request.runner_id,
        job_id,
        Some(run_id),
        gate_job_budget(request).saturating_add(LAB_GATE_RECEIPT_MARGIN),
        &cancelled,
        on_status,
    );
    drop(admission_wait.into_inner());
    let job_id = followed_job_id.as_str();
    let terminal = match terminal {
        Ok(terminal) => terminal,
        Err(error)
            if !observation_failure_cancels_job(
                &error,
                gate_stop_requested(supervision),
                heartbeat_error.borrow().is_some(),
            ) =>
        {
            // The job is still the runner's to finish. Both workspaces stay
            // retained for reconciliation (see `GateWorkspace::admitted`), and
            // the gate is deferred, not failed.
            return Err(gate_observation_error(error.with_retryable(true), job_id).with_hint(format!(
                "Lab gate job `{job_id}` may still be running after the controller lost its daemon transport. Reconnect with `homeboy runner connect {}` and recover the run to read its result.",
                request.runner_id
            )));
        }
        Err(error) => 'settled: {
            let settlement = settle_gate_observation_failure(
                error.clone(),
                job_id,
                stop_requested.get(),
                || {
                    crate::runner_job_cancel(
                        &request.runner_id,
                        job_id,
                        &format!("gate controller requested stop: {}", error.message),
                    )?;
                    Ok(())
                },
                || {
                    crate::execution::observe_daemon_job_until_terminal(
                        &request.runner_id,
                        job_id,
                        std::time::Duration::from_secs(60),
                        &|| false,
                    )
                },
            )?;
            let cancelled_terminal = match settlement {
                // The job finished before the cancel landed: its own
                // terminal record is the gate's verdict.
                GateObservationSettlement::Finished(terminal) => break 'settled terminal,
                GateObservationSettlement::Cancelled(terminal) => terminal,
            };
            resources
                .workspace
                .terminal(crate::WorkspaceTerminalOutcome::Cancelled);
            candidate
                .workspace
                .terminal(crate::WorkspaceTerminalOutcome::Cancelled);
            let store =
                homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
            homeboy_agents::agent_task_lifecycle::project_terminal_runner_result_in_store(
                &store,
                run_id,
                &homeboy_core::api_jobs::RunnerJobLogSnapshot {
                    job: cancelled_terminal.job,
                    events: cancelled_terminal.events,
                },
            )?;
            let mut error = heartbeat_error.borrow_mut().take().unwrap_or(error);
            error.details["job_id"] = serde_json::json!(job_id);
            error.details["stage"] = serde_json::json!("terminal_wait");
            if gate_stop_requested(supervision) {
                error.details["gate_disposition"] = serde_json::json!("cancelled");
            }
            if !job_start.admitted() {
                // Withdrawn while still queued: no gate process ever started.
                error.details["withdrawn_before_start"] = serde_json::json!(true);
                if supervision.is_some_and(|policy| policy.replaces_lab_runner(&request.runner_id))
                {
                    error.details[homeboy_agents::agent_task_gate::GATE_REPLACED_DETAIL] =
                        serde_json::json!(true);
                }
            }
            return Err(error);
        }
    };
    let outcome = if terminal.job.status == homeboy_core::api_jobs::JobStatus::Succeeded {
        crate::WorkspaceTerminalOutcome::Success
    } else {
        crate::WorkspaceTerminalOutcome::Failure
    };
    resources.workspace.terminal(outcome);
    candidate.workspace.terminal(outcome);
    let receipt = settle_terminal_gate_job(
        TerminalGateJob {
            request,
            job_id,
            controller_run_id: run_id,
            evidence_run_id: output.mirror_run_id.as_deref(),
            receipt_file: &receipt_file,
            sealed_provenance,
            tmp_dir,
            materialization,
        },
        terminal,
    )?;
    // Dependency setup runs in the candidate workspace.
    candidate.workspace.settled_setup(&receipt.setup);
    if let Some(setup) = setup {
        let paths: Vec<_> = at_files.into_iter().map(|spec| spec.remote_path).collect();
        let removed = workspace_reuse::run_on_runner(
            &request.runner_id,
            &resources.workspace.sync.remote_path,
            "rm -f -- \"$@\"",
            &paths,
        )
        .is_ok();
        if removed && setup.resources.is_none() {
            setup.resources = Some(resources);
        }
        setup.settle_candidate(request, candidate, &receipt, plan, skip_hydration);
    }
    resource_run.finish(true);
    Ok(receipt)
}

fn gate_run_ms(command_started_at: Option<u64>, through: u64) -> u64 {
    command_started_at.map_or(0, |start| through.saturating_sub(start))
}

/// The phase a queued Lab gate's wait is timed under (#20561): a daemon hold
/// on host load/IO/memory pressure is `pressure_wait`, any slot or lane hold
/// is `capacity_wait`.
fn lab_admission_wait_phase(preflight_only: bool, waiting_for: Option<&str>) -> &'static str {
    let pressure = waiting_for
        .is_some_and(homeboy_core::pending_admission::PendingAdmission::is_pressure_reason);
    match (preflight_only, pressure) {
        (true, true) => "stage.gate_toolchain_preflight.lab.pressure_wait",
        (true, false) => "stage.gate_toolchain_preflight.lab.capacity_wait",
        (false, true) => "gate.lab.pressure_wait",
        (false, false) => "gate.lab.capacity_wait",
    }
}

/// The daemon's own account of a queued job's hold, from its pending
/// admission report: `held by homeboy-lab pressure (observed load …)`.
fn lab_admission_wait_detail(admission: &serde_json::Value) -> Option<String> {
    let message = admission["message"].as_str()?.trim();
    let message = message.strip_prefix("queued: ").unwrap_or(message);
    (!message.is_empty()).then(|| message.to_string())
}

/// What a later controller needs to read a submitted job's receipt back and
/// bind it to the request it ran, recorded with the submitted job (#18727).
/// It carries the closure the job runs, so adoption settles against the
/// sealed package rather than the controller's live extensions (#20098).
fn gate_job_submission(
    request: &LabGateRequest,
    controller_run_id: &str,
    evidence_run_id: Option<&str>,
    receipt_file: &str,
    materialization: &serde_json::Value,
    sealed_provenance: &[homeboy_agents::agent_task_gate::AgentTaskGateExtensionInputProvenance],
) -> Result<serde_json::Value> {
    Ok(serde_json::json!({
        "schema": homeboy_agents::agent_task_gate::placement::LAB_GATE_JOB_SUBMISSION_SCHEMA,
        "request_sha256": request.identity()?,
        "candidate": request.candidate,
        "gate_index": request.index,
        "controller_run_id": controller_run_id,
        "evidence_run_id": evidence_run_id,
        "receipt_file": receipt_file,
        "materialization": materialization,
        "sealed_provenance": sealed_provenance,
    }))
}

/// What a controller needs to turn a gate job's terminal daemon record into
/// its verified receipt: the request it submitted and where the job writes
/// its receipt. A controller watching the job to its end and a later
/// controller adopting a finished job (#18727) read it the same way.
struct TerminalGateJob<'a> {
    request: &'a LabGateRequest,
    job_id: &'a str,
    /// The `lab-gate-*` run that submitted the job; the receipt names it.
    controller_run_id: &'a str,
    /// The durable run that owns the receipt artifact.
    evidence_run_id: Option<&'a str>,
    receipt_file: &'a str,
    sealed_provenance:
        &'a [homeboy_agents::agent_task_gate::AgentTaskGateExtensionInputProvenance],
    tmp_dir: &'a Path,
    /// Materialization evidence known at submission; the runner's extension
    /// sources are added from the receipt.
    materialization: serde_json::Value,
}

/// The result event of a terminal gate job. A job cancelled on the runner has
/// no verdict whatever events it carries (#19703).
fn terminal_gate_result(
    job_id: &str,
    terminal: &crate::execution::DaemonTerminalObservation,
) -> Result<serde_json::Value> {
    if terminal.job.status == homeboy_core::api_jobs::JobStatus::Cancelled {
        return Err(cancelled_terminal_gate(
            job_id,
            terminal.job.stale_reason.as_deref(),
        ));
    }
    crate::execution::result_event_data(&terminal.events).ok_or_else(|| {
        // Setup may fail before the receipt-producing command starts.
        let evidence = serde_json::to_string(&terminal.events).unwrap_or_default();
        if homeboy_core::error::message_reports_storage_exhaustion(&evidence)
            || evidence.contains(homeboy_core::ErrorCode::StorageExhausted.as_str())
        {
            Error::storage_exhausted("Lab runner gate materialization ran out of space", None)
                .with_retryable(true)
        } else {
            missing_terminal_receipt(job_id, "terminal runner gate has no result event")
        }
    })
}

/// Read, bind and record the receipt of a gate job the daemon reported
/// terminal. Projection and authority checks are the same for every reader.
fn settle_terminal_gate_job(
    job: TerminalGateJob<'_>,
    terminal: crate::execution::DaemonTerminalObservation,
) -> Result<LabGateReceipt> {
    let request = job.request;
    let job_id = job.job_id;
    let receipt_file = job.receipt_file;
    let result = terminal_gate_result(job_id, &terminal)?;
    let stdout = terminal_receipt_stream(&result, job_id)?;
    let private =
        request.visibility == homeboy_agents::agent_task_gate::AgentTaskGateVisibility::Private;
    let stderr = result
        .get("stderr")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if stdout.trim().is_empty() {
        if homeboy_core::error::message_reports_storage_exhaustion(stderr) {
            return Err(
                Error::storage_exhausted("Lab runner gate ran out of space", None)
                    .with_retryable(true),
            );
        }
        return Err(gate_printed_nothing(job_id, &result, stderr, private));
    }
    // gate-execute that printed no envelope still names its stderr (#17649).
    let value: serde_json::Value = decode_gate_json("gate_stdout", stdout.as_bytes(), private)
        .map_err(|mut error| {
            error.code = homeboy_core::ErrorCode::RunnerLabTransportFailure;
            error.retryable = Some(true);
            error.details["gate_disposition"] = serde_json::json!("unavailable");
            error.details["stage"] = serde_json::json!("terminal_projection");
            error.details["job_id"] = serde_json::json!(job_id);
            if !private {
                let lines = stderr.lines().collect::<Vec<_>>();
                let tail = lines[lines.len().saturating_sub(20)..].join("\n");
                error.details["stderr_tail"] =
                    serde_json::json!(homeboy_core::redaction::redact_string(&tail));
            }
            error
        })?;
    let location = value.get("data").unwrap_or(&value);
    if location.get("schema").and_then(serde_json::Value::as_str)
        != Some("homeboy/lab-gate-receipt-location/v1")
    {
        return Err(missing_terminal_artifact_evidence(
            job_id,
            receipt_file,
            &value,
            stdout.len(),
            stderr,
            private,
        ));
    }
    let receipt_path = job.tmp_dir.join("received-gate-receipt.json");
    download_gate_receipt(|| {
        crate::lab::offload::lab_runner_file_transfer(&request.runner_id)?
            .download_file(receipt_file, &receipt_path.display().to_string())
    })?;
    let bytes = std::fs::read(&receipt_path).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!(
                "read downloaded gate receipt {} (runner job {job_id})",
                receipt_path.display()
            )),
        )
    })?;
    if location.get("sha256").and_then(serde_json::Value::as_str)
        != Some(homeboy_engine_primitives::content_hash::sha256_hex(&bytes).as_str())
    {
        return Err(Error::invalid_argument(
            "gate.receipt",
            "terminal gate artifact content identity changed during transport",
        ));
    }
    let mut receipt: LabGateReceipt = decode_gate_json("gate_receipt", &bytes, private)?;
    request.verify_terminal_receipt(
        &receipt,
        &terminal.job,
        job_id,
        job.controller_run_id,
        result.get("exit_code").and_then(serde_json::Value::as_i64),
    )?;
    if receipt.report.status != homeboy_agents::agent_task_gate::AgentTaskGateStatus::Unavailable
        && !request.preflight_only
    {
        homeboy_agents::agent_task_gate::placement::verify_extension_resource_closure(
            job.sealed_provenance,
            &receipt.report.environment.extension_inputs,
        )?;
    }
    let actual_sources = serde_json::to_value(&receipt.report.environment.extension_inputs)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    for (actual, original) in receipt
        .report
        .environment
        .extension_inputs
        .iter_mut()
        .zip(job.sealed_provenance)
    {
        actual.source = original.source.clone();
        for asset in &mut actual.shared_assets {
            let source = original
                .shared_assets
                .iter()
                .find(|original| original.path == asset.path)
                .ok_or_else(|| {
                    Error::invalid_argument(
                        "gate.resources",
                        "receipt widened the declared shared closure",
                    )
                })?;
            asset.source = source.source.clone();
        }
    }
    let mut materialization = job.materialization;
    import_gate_hydration_spans(job_id, &receipt, &mut materialization);
    materialization["runner_extension_sources"] = actual_sources;
    receipt.materialization = Some(materialization);
    let run_id = job.evidence_run_id.ok_or_else(|| {
        Error::invalid_argument(
            "gate.receipt",
            "native gate receipt has no durable evidence owner",
        )
    })?;
    let store = homeboy_core::observation::ObservationStore::open_initialized()?;
    for (index, evidence) in receipt.report.test_artifacts.iter_mut().enumerate() {
        let path = job.tmp_dir.join(format!("test-artifact-{index}.log"));
        std::fs::write(&path, &evidence.contents)
            .map_err(|error| Error::internal_io(error.to_string(), None))?;
        let artifact = store.record_artifact_with_metadata(
            run_id,
            "lab-gate-test-artifact",
            &path,
            serde_json::json!({"source_ref": evidence.reference, "runner_job_id": job_id}),
        )?;
        let reference = format!("homeboy://run/{run_id}/artifact/{}", artifact.id);
        receipt.report.stdout = receipt
            .report
            .stdout
            .replace(&evidence.reference, &reference);
        receipt.report.stderr = receipt
            .report
            .stderr
            .replace(&evidence.reference, &reference);
        evidence.reference = reference;
        evidence.contents.clear();
    }
    let path = job.tmp_dir.join("terminal-gate-receipt.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&receipt)
            .map_err(|error| Error::internal_json(error.to_string(), None))?,
    )
    .map_err(|error| Error::internal_io(error.to_string(), None))?;
    let artifact = store.record_artifact_with_metadata(run_id, "admitted-lab-gate-receipt", &path, serde_json::json!({"candidate": request.candidate, "request_sha256": request.identity()?, "runner_job_id": job_id, "visibility": request.visibility}))?;
    receipt.artifact_ref = Some(format!("homeboy://run/{run_id}/artifact/{}", artifact.id));
    let lifecycle =
        homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    homeboy_agents::agent_task_lifecycle::record_runner_exec_artifact_refs_in_store(
        &lifecycle,
        run_id,
        &[artifact],
    )?;
    homeboy_agents::agent_task_lifecycle::project_terminal_runner_result_in_store(
        &lifecycle,
        run_id,
        &homeboy_core::api_jobs::RunnerJobLogSnapshot {
            job: terminal.job,
            events: terminal.events,
        },
    )?;
    Ok(receipt)
}

fn import_gate_hydration_spans(
    job_id: &str,
    receipt: &LabGateReceipt,
    materialization: &mut serde_json::Value,
) {
    use homeboy_core::observation::{phase_context, ObservationStore};
    use homeboy_engine_primitives::phase_timing::{PhaseTimingReport, MAX_PHASE_SPANS_PER_EVENT};

    let Some(spans) = receipt
        .materialization
        .as_ref()
        .and_then(|value| value.get("phase_spans"))
    else {
        return;
    };
    let Ok(report) = serde_json::from_value::<PhaseTimingReport>(spans.clone()) else {
        return;
    };
    if let Some((path, owner)) = phase_context::current() {
        let result = ObservationStore::open_initialized_at(path).and_then(|store| {
            let operation = format!("gate-hydration:{job_id}");
            for (index, chunk) in report.spans.chunks(MAX_PHASE_SPANS_PER_EVENT).enumerate() {
                let id = if index == 0 {
                    operation.clone()
                } else {
                    format!("{operation}:{index}")
                };
                store.record_phase_spans(
                    &owner,
                    &id,
                    &PhaseTimingReport {
                        spans: chunk.to_vec(),
                    },
                )?;
            }
            Ok(())
        });
        if let Err(error) = result {
            homeboy_core::log_status!(
                "observe",
                "gate hydration timing persistence failed: {}",
                error
            );
        }
    }
    materialization["phase_spans"] = spans.clone();
}

/// Retry only transfer observation of an already-finished gate. Projection and
/// authority checks are deliberately outside this budget: retries cannot fix them.
pub(crate) fn download_gate_receipt(mut download: impl FnMut() -> Result<()>) -> Result<()> {
    const MAX_ATTEMPTS: usize = 3;
    for attempt in 1..=MAX_ATTEMPTS {
        let Err(mut error) = download() else {
            return Ok(());
        };
        let retryable = error.code == homeboy_core::ErrorCode::RunnerLabTransportFailure
            && error.retryable == Some(true)
            && error
                .details
                .get("stage")
                .and_then(serde_json::Value::as_str)
                != Some("terminal_projection");
        if !retryable || attempt == MAX_ATTEMPTS {
            let last_error = serde_json::json!({
                "code": error.code.as_str(), "message": error.message, "details": error.details,
            });
            error.message = format!(
                "Lab gate receipt download failed after {attempt} attempt(s): {}",
                error.message
            );
            error.details["stage"] = serde_json::json!("download");
            error.details["attempts"] = serde_json::json!(attempt);
            error.details["last_error"] = last_error;
            error.details["gate_disposition"] = serde_json::json!("unavailable");
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_millis(100 * attempt as u64));
    }
    unreachable!("download budget is nonzero")
}

#[cfg(test)]
#[test]
fn receipt_download_recovers_the_real_receipt_after_a_retryable_failure() {
    use homeboy_agents::agent_task_gate::legacy_gate_argv;
    use homeboy_agents::agent_task_promotion::AgentTaskPromotionCandidate;

    let root = tempfile::tempdir().unwrap();
    // Receipt transfer starts after execution. Building the fixture by running
    // a local gate makes this test wait on host admission before testing transfer.
    let report = serde_json::from_value(serde_json::json!({
        "id": "gate-1",
        "status": "succeeded",
        "command": legacy_gate_argv("printf real-receipt"),
        "exit_code": 0,
        "stdout": "real-receipt",
    }))
    .unwrap();
    let receipt = LabGateReceipt {
        schema: "homeboy/lab-gate-receipt/v1".into(),
        request_sha256: "request".into(),
        candidate: AgentTaskPromotionCandidate::NonGit {
            disposition: "not_a_git_worktree".into(),
        },
        execution_context: serde_json::json!({}),
        report,
        readiness: None,
        materialization: None,
        artifact_ref: None,
        setup: vec![],
    };
    let remote = root.path().join("runner-receipt.json");
    let local = root.path().join("received.json");
    std::fs::write(&remote, serde_json::to_vec(&receipt).unwrap()).unwrap();
    let mut attempts = 0;
    download_gate_receipt(|| {
        attempts += 1;
        if attempts == 1 {
            return Err(Error::new(
                homeboy_core::ErrorCode::RunnerLabTransportFailure,
                "opaque transfer failure",
                serde_json::json!({"operation":"download"}),
            )
            .with_retryable(true));
        }
        std::fs::copy(&remote, &local).unwrap();
        Ok(())
    })
    .unwrap();
    let received: LabGateReceipt =
        decode_gate_json("gate_receipt", &std::fs::read(local).unwrap(), false).unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(
        serde_json::to_value(received).unwrap(),
        serde_json::to_value(receipt).unwrap()
    );
}

#[cfg(test)]
#[test]
fn gate_receipt_import_records_all_hydration_spans_once() {
    use homeboy_core::observation::{phase_context, NewRunRecordBuilder, ObservationStore};
    use homeboy_engine_primitives::phase_timing::{PhaseTimer, MAX_PHASE_SPANS_PER_EVENT};

    let root = tempfile::tempdir().unwrap();
    let store = ObservationStore::open_initialized_at(root.path().join("timing.db")).unwrap();
    let run = store
        .start_run(NewRunRecordBuilder::new("test").build())
        .unwrap();
    let mut timer = PhaseTimer::new();
    for index in 0..MAX_PHASE_SPANS_PER_EVENT {
        timer.record_ok(
            format!("stage.dependency_hydration.install.{index}"),
            std::time::Duration::from_millis(1),
        );
    }
    timer.record_ok(
        "gate.lab.materialize.dependency_hydration",
        std::time::Duration::from_millis(64),
    );
    let report = timer.into_report();
    let receipt: LabGateReceipt = serde_json::from_value(serde_json::json!({
        "schema": "homeboy/lab-gate-receipt/v1",
        "request_sha256": "request",
        "candidate": {"kind": "non_git", "disposition": "not_a_git_worktree"},
        "execution_context": {},
        "report": {"id": "gate-1", "status": "succeeded", "command": ["true"],
                   "exit_code": 0, "stdout": "", "stderr": ""},
        "materialization": {"phase_spans": report},
    }))
    .unwrap();
    let _scope = phase_context::for_run(&store, &run.id);
    for _ in 0..2 {
        let mut materialization = serde_json::json!({});
        import_gate_hydration_spans("job-1", &receipt, &mut materialization);
        assert_eq!(store.recorded_phase_spans(&run.id).unwrap(), report);
        assert_eq!(Some(materialization), receipt.materialization);
    }
}

/// How a gate job settled after the controller asked to stop it.
enum GateObservationSettlement {
    /// The job is cancelled on the runner and has no verdict.
    Cancelled(crate::execution::DaemonTerminalObservation),
    /// The job reached `Succeeded` or `Failed` on its own before the cancel
    /// landed; its terminal record is the gate's verdict (#16830).
    Finished(crate::execution::DaemonTerminalObservation),
}

/// Observation alone never authorizes stopping a remote job. Only an explicit
/// supervision stop (including a heartbeat failure) or the gate deadline does.
/// Until cancellation and terminal observation both succeed, workspace handles
/// remain admitted and are retained for reconciliation on drop.
///
/// The job's observed terminal status decides the settlement, not the cancel
/// response: a cancel the daemon refuses because the job already finished
/// still yields that job's verdict.
fn settle_gate_observation_failure(
    error: Error,
    job_id: &str,
    stop_requested: bool,
    cancel: impl FnOnce() -> Result<()>,
    observe_terminal: impl FnOnce() -> Result<crate::execution::DaemonTerminalObservation>,
) -> Result<GateObservationSettlement> {
    let deadline = error.details.get("daemon_terminal_wait_timeout").is_some();
    if !stop_requested && !deadline {
        return Err(gate_observation_error(error, job_id));
    }
    let cancelled = cancel();
    let terminal = match (cancelled, observe_terminal()) {
        (_, Ok(terminal)) => terminal,
        (Err(error), Err(_)) | (Ok(()), Err(error)) => {
            return Err(gate_observation_error(error, job_id))
        }
    };
    Ok(match terminal.job.status {
        homeboy_core::api_jobs::JobStatus::Succeeded
        | homeboy_core::api_jobs::JobStatus::Failed => {
            GateObservationSettlement::Finished(terminal)
        }
        _ => GateObservationSettlement::Cancelled(terminal),
    })
}

/// Gate payloads keep the `gate.receipt` contract; private gates withhold the
/// payload excerpt while retaining stage, position, category and size.
fn decode_gate_json<T: serde::de::DeserializeOwned>(
    stage: &str,
    payload: &[u8],
    private: bool,
) -> Result<T> {
    homeboy_core::transport_json::decode(stage, payload).map_err(|decode| {
        let mut details = decode.details;
        if private {
            details["payload_excerpt"] = serde_json::json!("private gate payload withheld");
        }
        let mut error = Error::invalid_argument(
            "gate.receipt",
            format!(
                "Lab gate {stage} unparseable ({} bytes) at line {} column {}: {}",
                payload.len(),
                details["line"],
                details["column"],
                details["error"].as_str().unwrap_or("invalid JSON")
            ),
        );
        error.details["transport_json"] = details;
        error
    })
}

#[cfg(test)]
#[test]
fn private_gate_decode_withholds_payload_excerpt() {
    for private in [false, true] {
        let error = decode_gate_json::<serde_json::Value>("gate_stdout", b"{secret-token", private)
            .unwrap_err();
        assert_eq!(error.details["field"], "gate.receipt");
        assert_eq!(error.details["transport_json"]["stage"], "gate_stdout");
        let excerpt = error.details["transport_json"]["payload_excerpt"].to_string();
        assert_eq!(excerpt.contains("secret-token"), !private, "{excerpt}");
    }
}

fn gate_observation_error(mut error: Error, job_id: &str) -> Error {
    // After admission, a lost or retryable transport is an observation gap,
    // not a gate outcome or a configuration refusal.
    let transport_lost = crate::daemon_health::runner_daemon_health_failure(&error).is_some()
        || error.code == homeboy_core::ErrorCode::RunnerControllerDisconnected
        || error.retryable == Some(true);
    if transport_lost {
        error.code = homeboy_core::ErrorCode::RunnerLabTransportFailure;
        error.retryable = Some(true);
        error.details["gate_disposition"] = serde_json::json!("unavailable");
    }
    error.details["job_id"] = serde_json::json!(job_id);
    error.details["stage"] = serde_json::json!("terminal_wait");
    error.details["accepted_job_unsettled"] = serde_json::json!(true);
    error
}

fn private_input_file(root: &Path, name: &str, bytes: &[u8]) -> Result<std::path::PathBuf> {
    #[cfg(not(unix))]
    return Err(Error::invalid_argument(
        "gate.private_input",
        "private Lab inputs require owner-only filesystem guarantees",
    ));
    use std::io::Write;
    let path = root.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    Ok(path)
}

pub fn register() {
    homeboy_agents::agent_task_gate::placement::register_lab_gate_transport(Arc::new(
        NativeLabGateTransport,
    ));
    homeboy_agents::agent_task_gate::placement::register_runner_identity_scope(
        || Box::new(crate::connection::StagingIdentityScope::enter()),
        || Box::new(crate::connection::StagingIdentityScope::suspend()),
    );
}

#[cfg(test)]
mod native_tests;

#[cfg(test)]
mod input_store_tests;

mod workspace_reuse;

#[cfg(test)]
mod workspace_reuse_tests;

#[cfg(test)]
mod workspace_tests;

#[cfg(test)]
mod observation_tests;

#[cfg(test)]
mod settlement_tests;

#[cfg(test)]
mod secret_env_tests {
    use super::*;

    #[test]
    fn unresolvable_admitted_component_declares_no_secret_names() {
        let dir = tempfile::tempdir().expect("cwd");
        assert!(gate_test_secret_env_names(
            &homeboy_agents::agent_task_gate::AgentTaskGateEnvironmentPolicy {
                admitted_component_id: Some("homeboy-15824-no-such-component".into()),
                ..Default::default()
            },
            dir.path(),
            &[]
        )
        .is_empty());
    }

    /// #19187: a gate on an admitted monorepo root that tests a nested
    /// component requests that component's declared test secret names.
    #[test]
    fn gate_exec_carries_tested_subcomponent_secret_names() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let names = ["WP_CODEBOX_DB_HOST", "WP_CODEBOX_DB_PASSWORD"];
            let extension = home
                .path()
                .join(".config/homeboy/extensions/secret-wp-fixture");
            std::fs::create_dir_all(&extension).unwrap();
            std::fs::write(
                extension.join("secret-wp-fixture.json"),
                serde_json::json!({
                    "name": "Secret WP fixture",
                    "version": "1.0.0",
                    "test": {
                        "extension_script": "test.sh",
                        "secret_env": {names[0]: names[0], names[1]: names[1]},
                    }
                })
                .to_string(),
            )
            .unwrap();
            homeboy_test_support::write_executable(
                extension.join("test.sh"),
                "#!/bin/sh\nexit 0\n",
                0o755,
            )
            .unwrap();
            let root = tempfile::tempdir().unwrap();
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"mono-root-19187"}"#,
            )
            .unwrap();
            let events = root.path().join("plugins/mono-events-19187");
            std::fs::create_dir_all(&events).unwrap();
            std::fs::write(
                events.join("homeboy.json"),
                r#"{"id":"mono-events-19187","extensions":{"secret-wp-fixture":{}}}"#,
            )
            .unwrap();

            let argv = homeboy_agents::agent_task_gate::legacy_gate_argv(
                "homeboy review test mono-events-19187",
            );
            let options = lab_gate_exec_options(
                vec!["homeboy".to_string()],
                "run",
                gate_test_secret_env_names(&Default::default(), root.path(), &argv),
            );
            assert_eq!(options.secret_env_names, names);
        });
    }
}

#[cfg(all(test, unix))]
mod tool_lookup_tests;

#[cfg(test)]
mod resolve_only_capability_tests {
    #[test]
    fn refuses_resolve_only_for_runner_without_capability() {
        for body in [
            None,
            Some(serde_json::json!({"data": {"version": "0.1.0"}})),
        ] {
            let advertised = super::gate_runner_capabilities(body.as_ref());
            let error = super::require_resolve_only_capability("lab", &advertised)
                .expect_err("old runner must not receive resolve_only");
            assert_eq!(error.code, homeboy_core::ErrorCode::RunnerVersionSkew);
            assert_eq!(error.details["gate_disposition"], "unavailable");
            // Both versions mark this as runner build skew, which the gate
            // waits through as convergence rather than failing.
            assert!(error.details["controller_version"].is_string());
            assert!(error.details["runner_version"].is_string());
            assert_eq!(
                error.details["convergence_commands"][0],
                "homeboy runner refresh-homeboy lab"
            );
        }
        let current = serde_json::json!({"data": {
            "runner_optional_capabilities": homeboy_lab_contract::runner_optional_capabilities(),
        }});
        let advertised = super::gate_runner_capabilities(Some(&current));
        super::require_resolve_only_capability("lab", &advertised).unwrap();
    }
}

#[cfg(test)]
mod observation_failure_tests {
    use super::*;
    use crate::daemon_http_get::{daemon_transport_error, DaemonHttpErrorKind};

    #[test]
    fn only_a_decisive_observation_failure_cancels_the_gate_job() {
        let lost = || {
            daemon_transport_error(
                DaemonHttpErrorKind::Connect,
                "/jobs/x",
                None,
                "query runner daemon",
                "refused",
            )
        };
        let mut overran =
            Error::internal_unexpected("runner job `x` did not reach a terminal status");
        overran.details =
            serde_json::json!({"daemon_terminal_wait_timeout": {"runner_job_id": "x"}});
        overran.retryable = Some(true);
        let cases = [
            ("lost transport", lost(), false, false, false),
            (
                "no current session",
                crate::connection::no_current_daemon_session_error("lab"),
                false,
                false,
                false,
            ),
            ("budget overrun", overran, false, false, true),
            (
                "unknown job",
                Error::validation_invalid_argument("job", "job not found", None, None),
                false,
                false,
                true,
            ),
            ("supervisor cancelled", lost(), true, false, true),
            ("heartbeat failed", lost(), false, true, true),
        ];
        for (name, error, supervisor_cancelled, heartbeat_failed, cancels) in cases {
            assert_eq!(
                observation_failure_cancels_job(&error, supervisor_cancelled, heartbeat_failed),
                cancels,
                "{name}"
            );
        }
    }
}

#[cfg(test)]
mod gate_job_start_tests {
    use super::*;
    use homeboy_core::api_jobs::JobStatus;
    use homeboy_core::foreground_wait::{self, ForegroundWaitPolicy, WaitStop};
    use std::sync::{Arc, Mutex};

    #[test]
    fn gate_runtime_starts_at_the_command_marker_not_admission_or_materialization() {
        assert_eq!(gate_run_ms(None, 6_671_000), 0);
        assert_eq!(gate_run_ms(Some(6_680_000), 6_685_000), 5_000);
        assert_eq!(gate_run_ms(Some(6_680_000), 6_679_000), 0);
    }

    /// A job still queued for runner capacity reports what the client
    /// waits for and writes no start fence; the fence is written once, when
    /// the daemon admits the job. A foreground stop cancels the gate, so the
    /// queued job is withdrawn.
    #[test]
    fn queued_gate_job_reports_its_wait_and_is_fenced_only_once_admitted() {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = {
            let lines = lines.clone();
            Arc::new(move |line: &str| lines.lock().unwrap().push(line.to_string()))
        };
        foreground_wait::with_foreground_wait_reporting(
            ForegroundWaitPolicy::default(),
            sink,
            || {
                let fences = std::cell::Cell::new(0);
                let fence = || {
                    fences.set(fences.get() + 1);
                    Ok(())
                };
                let start = GateJobStart::new("lab-a");
                start.observe(JobStatus::Queued, "job-1", fence).unwrap();
                start.observe(JobStatus::Queued, "job-1", fence).unwrap();
                assert_eq!(fences.get(), 0, "a queued job started nothing");
                assert!(!start.admitted());
                let line = lines.lock().unwrap()[0].clone();
                assert!(line.contains("runner `lab-a`"), "{line}");
                assert!(line.contains("job job-1"), "{line}");

                start.observe(JobStatus::Running, "job-1", fence).unwrap();
                start.observe(JobStatus::Succeeded, "job-1", fence).unwrap();
                assert_eq!(fences.get(), 1, "fenced once, at admission");
                assert!(start.admitted());

                assert!(!gate_stop_requested(None));
                foreground_wait::current()
                    .unwrap()
                    .request_stop(WaitStop::Signal(15));
                assert!(
                    gate_stop_requested(None),
                    "a signalled client stops its gate"
                );
                assert!(observation_failure_cancels_job(
                    &daemon_terminal_wait_cancelled(),
                    gate_stop_requested(None),
                    false,
                ));
            },
        );
    }

    /// #20241: a Lab gate's last progress is its last output, timed on the
    /// controller's clock, not the time since the gate started.
    #[test]
    fn lab_gate_last_progress_is_the_age_of_its_last_output() {
        let job = |status: &str, updated_at_ms: u64| -> homeboy_core::api_jobs::Job {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::nil(),
                "operation": "runner.exec",
                "status": status,
                "created_at_ms": 1,
                "updated_at_ms": updated_at_ms,
                "event_count": 0,
            }))
            .unwrap()
        };
        let activity = LabGateActivity::default();
        let start = std::time::Instant::now();
        let at = |seconds| start + std::time::Duration::from_secs(seconds);

        assert_eq!(
            activity.last_progress_ms_ago(&job("queued", 5), at(0)),
            None
        );
        assert_eq!(
            activity.last_progress_ms_ago(&job("running", 10), at(10)),
            Some(0)
        );
        // No new output: the age grows.
        assert_eq!(
            activity.last_progress_ms_ago(&job("running", 10), at(70)),
            Some(60_000)
        );
        // An output line restamps the job; the age restarts, however long
        // the gate has run and whatever the runner's clock says.
        assert_eq!(
            activity.last_progress_ms_ago(&job("running", 3), at(900)),
            Some(0)
        );
        assert_eq!(
            activity.last_progress_ms_ago(&job("running", 3), at(941)),
            Some(41_000)
        );
    }

    fn daemon_terminal_wait_cancelled() -> Error {
        Error::internal_unexpected("cancelled while waiting for runner job `job-1`")
    }
}

#[cfg(test)]
mod public_error_tests {
    use super::*;

    #[test]
    fn non_receipt_envelope_names_the_refusal_and_stream_size() {
        let value = serde_json::json!({
            "schema":"homeboy/command-result/v1", "success":false,
            "summary":"Lab gate workspace differs from the controller candidate",
            "diagnostics":{"code":"validation.invalid_argument"},
            "stdout":"arbitrary private gate output",
        });
        let diagnostic = terminal_envelope_diagnostic(&value, 14000000);
        assert!(diagnostic.contains("validation.invalid_argument"));
        assert!(diagnostic.contains("workspace differs"));
        assert!(diagnostic.contains("14000000"));
        assert!(!diagnostic.contains("arbitrary private gate output"));
    }

    fn missing_secret_ref() -> Error {
        Error::validation_invalid_argument(
            "secret_env",
            "missing runner secret env ref for WP_CODEBOX_DB_HOST",
            None,
            None,
        )
    }

    #[test]
    fn gate_admission_verdict_survives_the_public_error() {
        let refusal = lab_gate_admission_error("homeboy-lab", "pressure", "fresh", None);
        assert_public_admission_refusal(&refusal, "pressure", true);
    }

    fn gate_runner_status() -> crate::RunnerStatusReport {
        crate::RunnerStatusReport {
            runner_id: "homeboy-lab".into(),
            connected: true,
            state: crate::RunnerSessionState::Connected,
            session: None,
            stale_daemon: None,
            configured_job_binary_build_identity: None,
            daemon_freshness: None,
            active_jobs: Vec::new(),
            active_runner_jobs: Vec::new(),
            stale_runner_jobs: Vec::new(),
            active_job_count: 0,
            stale_runner_job_count: 0,
            active_job_state: crate::RunnerActiveJobState::Available,
            active_job_source: None,
            active_job_error: None,
            recent_observation_failure: None,
            session_path: String::new(),
        }
    }

    fn gate_refusal(status: crate::RunnerStatusReport, exact: bool) -> Error {
        let snapshot = crate::runner_admission_snapshot_for_status(
            status,
            crate::RunnerAdmissionReadiness::Observation,
        );
        require_gate_admission(&snapshot, exact).expect_err("runner must refuse the gate")
    }

    fn assert_public_admission_refusal(refusal: &Error, reason: &str, waits: bool) {
        let public = lab_gate_public_error(refusal, "homeboy://run/x/artifact/y".into());
        assert_eq!(public.details["reasons"], serde_json::json!([reason]));
        assert_eq!(public.details["transient"], waits);
        assert!(public.message.contains(&format!("reasons: {reason};")));
        assert_eq!(
            homeboy_core::admission_verdict::AdmissionVerdict::for_error(&public).is_wait(),
            waits,
            "{public:?}"
        );
    }

    #[test]
    fn gate_waits_while_the_daemon_is_unverified() {
        let unread_lease = gate_refusal(gate_runner_status(), false);
        assert_public_admission_refusal(&unread_lease, "daemon_freshness_unavailable", true);

        let mut unverified = gate_runner_status();
        unverified.stale_daemon = Some(crate::RunnerStaleDaemonWarning::probe_failed(
            "homeboy-lab",
            "1.2.3".into(),
            None,
            "/srv/homeboy/bin/homeboy",
            "daemon identity probe did not answer".into(),
        ));
        assert_public_admission_refusal(
            &gate_refusal(unverified, false),
            "daemon_unverified",
            true,
        );
    }

    #[test]
    fn gate_still_refuses_a_real_daemon_fault() {
        let mut stale_paths = gate_runner_status();
        let mut warning = crate::RunnerStaleDaemonWarning::new(
            "homeboy-lab",
            "1.2.3".into(),
            "1.2.3".into(),
            None,
            None,
        );
        warning
            .stale_runtime_paths
            .push(crate::RunnerStaleRuntimePath {
                env: "HOMEBOY_EXTENSION_PATH".into(),
                path: "/srv/extensions".into(),
                loaded_fingerprint: "old".into(),
                current_fingerprint: "new".into(),
            });
        stale_paths.stale_daemon = Some(warning);
        assert_public_admission_refusal(
            &gate_refusal(stale_paths, false),
            "stale_runtime_paths",
            false,
        );

        let mut drifted = gate_runner_status();
        drifted.session = Some(crate::test_support::direct_ssh_session("lease-stale"));
        assert_public_admission_refusal(
            &gate_refusal(drifted.clone(), true),
            "version_drift",
            false,
        );
        // A disconnected runner with known exact-version drift still refuses.
        drifted.connected = false;
        drifted.state = crate::RunnerSessionState::Disconnected;
        assert_public_admission_refusal(&gate_refusal(drifted, true), "version_drift", false);

        let mut stale_lease = gate_runner_status();
        stale_lease.daemon_freshness = Some(homeboy_core::daemon::DaemonFreshnessReport {
            fresh: false,
            stale_reason_code: Some(
                homeboy_core::daemon::DaemonStaleReasonCode::LabContractVersionMismatch,
            ),
            restartable: true,
            lease_id: Some("lease-stale".into()),
            pid: Some(4242),
            recovery_evidence: None,
            ownership_evidence: None,
            daemon_version: Some("1.2.3".into()),
            daemon_build_identity: None,
            runtime_paths: None,
            active_jobs: 0,
            termination_evidence: None,
            repair_plan: Vec::new(),
        });
        assert_public_admission_refusal(
            &gate_refusal(stale_lease.clone(), false),
            "lease_not_fresh",
            false,
        );
        // With only a lease fault and no connection, preserve the outage wait.
        stale_lease.connected = false;
        stale_lease.state = crate::RunnerSessionState::Disconnected;
        let refusal = gate_refusal(stale_lease, false);
        assert_public_admission_refusal(&refusal, "not_connected", true);
        assert_eq!(
            refusal.details["next_action"],
            "homeboy runner connect homeboy-lab"
        );
    }

    #[test]
    fn pre_handoff_configuration_error_surfaces_cause_and_is_terminal() {
        let public =
            lab_gate_public_error(&missing_secret_ref(), "homeboy://run/x/artifact/y".into());

        assert!(
            public
                .message
                .contains("missing runner secret env ref for WP_CODEBOX_DB_HOST"),
            "{}",
            public.message
        );
        assert!(public.message.starts_with(LAB_GATE_PUBLIC_MESSAGE));
        assert_eq!(public.details["pre_handoff_configuration_error"], true);
        assert_eq!(public.retryable, Some(false));
        assert_eq!(public.code.as_str(), "validation.invalid_argument");
    }

    #[test]
    fn errors_after_runner_handoff_preserve_the_redacted_cause() {
        let mut execution = missing_secret_ref();
        execution.details = serde_json::json!({"job_id": "job-1", "stage": "execution"});
        let transport = Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            "ssh: connection reset",
            serde_json::json!({"stage": "transport"}),
        );

        for error in [execution, transport] {
            let public = lab_gate_public_error(&error, "homeboy://run/x/artifact/y".into());

            assert!(public.message.contains(&error.message));
            assert_eq!(public.details["diagnostic"]["code"], error.code.as_str());
            assert_eq!(public.details["diagnostic"]["details"], error.details);
            assert_eq!(public.retryable, None);
        }
    }

    #[test]
    fn content_refusal_preserves_workspace_relative_entry_path() {
        let mut error = Error::validation_invalid_argument(
            "workspace",
            "workspace content hash refused a symlink cycle at 'tracked/cycle'",
            Some("tracked/cycle".into()),
            None,
        );
        error.details["entry_path"] = serde_json::json!("tracked/cycle");
        let public = lab_gate_public_error(&error, "homeboy://run/x/artifact/y".into());
        assert!(public.message.contains("tracked/cycle"));
        assert_eq!(public.details["entry_path"], "tracked/cycle");
    }

    /// A gate job whose reservation expired before spawn is a retryable
    /// never-spawned failure, not a lost receipt stream.
    #[test]
    fn reservation_expired_gate_job_is_a_retryable_never_spawned_failure() {
        let result = serde_json::json!({
            "reason": "local_child_reservation_expired",
            "status": "failed",
            "retryable": true,
            "reservation_id": "reservation-1",
            "reservation_expires_at_ms": 60_000_u64,
        });
        let error = terminal_receipt_stream(&result, "job-expired").unwrap_err();
        let public = lab_gate_public_error(&error, "homeboy://diagnostic".into());

        assert_eq!(
            public.code,
            homeboy_core::ErrorCode::RunnerLabTransportFailure
        );
        assert_eq!(public.retryable, Some(true));
        assert_eq!(public.details["job_id"], "job-expired");
        assert_eq!(
            public.details["stage"],
            homeboy_agents::agent_task_gate::placement::LAB_GATE_PRE_SPAWN_STAGE
        );
        assert_eq!(
            public.details["pre_spawn_failure"]["reason"],
            "local_child_reservation_expired"
        );
        assert!(public
            .message
            .contains("never spawned: local_child_reservation_expired"));
        assert!(!public.message.contains("no receipt stream"));
    }

    /// #19703: a gate job cancelled on the runner reads as one gate
    /// non-execution whether or not it carries a result event, never as a
    /// transport failure that blocks the Cook.
    #[test]
    fn cancelled_gate_job_is_one_non_execution_not_a_transport_failure() {
        let job_id = uuid::Uuid::nil();
        let terminal = |status: &str, events: Vec<serde_json::Value>| {
            crate::execution::DaemonTerminalObservation {
                job: serde_json::from_value(serde_json::json!({
                    "id": job_id, "operation": "gate", "status": status,
                    "created_at_ms": 0, "updated_at_ms": 0, "event_count": events.len(),
                }))
                .unwrap(),
                events: events
                    .into_iter()
                    .map(|event| serde_json::from_value(event).unwrap())
                    .collect(),
            }
        };
        let killed = serde_json::json!({
            "sequence": 1, "job_id": job_id, "kind": "result", "timestamp_ms": 0,
            "data": {"exit_code": 130, "stdout": ""},
        });
        for events in [Vec::new(), vec![killed]] {
            let error =
                terminal_gate_result("job-cancelled", &terminal("cancelled", events)).unwrap_err();
            let public = lab_gate_public_error(&error, "homeboy://diagnostic".into());
            assert_eq!(public.code, homeboy_core::ErrorCode::RunnerJobCancelled);
            assert_eq!(public.retryable, Some(true));
            assert_eq!(public.details["gate_disposition"], "unavailable");
            assert_eq!(public.details["job_id"], "job-cancelled");
            assert!(!is_pre_handoff_configuration_error(&public));
        }
        // A job that ended on its own without a result is still a lost receipt.
        let lost = terminal_gate_result("job-lost", &terminal("failed", Vec::new())).unwrap_err();
        assert_eq!(
            lost.code,
            homeboy_core::ErrorCode::RunnerLabTransportFailure
        );
    }

    #[test]
    fn terminal_gate_without_receipt_is_retryable_transport_not_configuration() {
        for result in [
            serde_json::json!({"exit_code": 1}),
            serde_json::json!({"stdout": null}),
        ] {
            let error = terminal_receipt_stream(&result, "job-no-receipt").unwrap_err();
            let public = lab_gate_public_error(&error, "homeboy://diagnostic".into());
            assert_eq!(
                public.code,
                homeboy_core::ErrorCode::RunnerLabTransportFailure
            );
            assert_eq!(public.retryable, Some(true));
            assert_eq!(public.details["job_id"], "job-no-receipt");
            assert_eq!(public.details["stage"], "terminal_projection");
            assert_eq!(public.details["gate_disposition"], "unavailable");
            assert!(!is_pre_handoff_configuration_error(&public));
            assert!(public
                .message
                .contains("terminal runner gate has no receipt stream"));
        }
        // A present stream is left to receipt verification, not reclassified
        // based on the runner's failing exit status.
        let result = serde_json::json!({"exit_code": 3, "stdout": "failing receipt"});
        assert_eq!(
            terminal_receipt_stream(&result, "job-failed").unwrap(),
            "failing receipt"
        );
        let absent_result =
            missing_terminal_receipt("job-no-result", "terminal runner gate has no result event");
        assert_eq!(absent_result.retryable, Some(true));
        assert!(!is_pre_handoff_configuration_error(&absent_result));
    }

    /// A terminal job without terminal artifact evidence never judged
    /// the candidate. It names the job and the receipt path, and stays a
    /// retryable non-execution through the public wrapper so Cook defers the
    /// gate with the candidate preserved instead of failing the run.
    #[test]
    fn missing_terminal_artifact_evidence_is_a_named_retryable_transport_failure() {
        let envelope = serde_json::json!({"success": false, "summary": "no receipt"});
        for private in [false, true] {
            let error = missing_terminal_artifact_evidence(
                "job-artifact",
                "/runner/workspace/.homeboy/gate-receipt.json",
                &envelope,
                12,
                "stderr line",
                private,
            );
            let public = lab_gate_public_error(&error, "homeboy://run/x/artifact/y".into());
            assert_eq!(public.retryable, Some(true));
            assert_eq!(public.details["gate_disposition"], "unavailable");
            assert_eq!(public.details["stage"], "terminal_projection");
            assert!(!is_pre_handoff_configuration_error(&public));
            assert!(
                homeboy_agents::agent_task_gate::placement::is_lab_gate_transport_failure(&public),
                "{public:?}"
            );
            assert!(public.message.contains("runner job `job-artifact`"));
            assert!(public
                .message
                .contains("/runner/workspace/.homeboy/gate-receipt.json"));
            assert_eq!(
                public.details["diagnostic"]["details"]["receipt_path"],
                "/runner/workspace/.homeboy/gate-receipt.json"
            );
            assert_eq!(public.message.contains("stderr line"), !private);
        }
    }

    #[test]
    fn terminal_validation_envelope_without_receipt_preserves_non_retryable_cause() {
        let message = "Invalid argument 'gate.environment': Lab gates require private HOME and XDG directories";
        for envelope in [
            serde_json::json!({"error_code": "validation.invalid_argument", "message": message}),
            serde_json::json!({"success": false, "diagnostics": {
                "code": "validation.invalid_argument", "message": message, "retryable": true
            }}),
        ] {
            let error = missing_terminal_artifact_evidence(
                "job-validation",
                "gate-receipt.json",
                &envelope,
                42,
                "",
                false,
            );
            let public = lab_gate_public_error(&error, "homeboy://run/x/artifact/y".into());
            assert_eq!(public.code.as_str(), "validation.invalid_argument");
            assert_eq!(public.retryable, Some(false));
            assert_eq!(public.details["diagnostic"]["message"], message);
            assert!(public.message.contains(message));
            assert!(
                !homeboy_agents::agent_task_gate::placement::is_lab_gate_transport_failure(&public)
            );
        }
    }

    /// #20079: a runner that found its workspace is not the candidate never
    /// judged it. The cause stays named and the gate is re-gated, not refused.
    #[test]
    fn runner_candidate_materialization_fault_is_a_retryable_transport_failure() {
        let message = "Lab gate workspace differs from the controller candidate (candidate HEAD a, workspace HEAD b): Cargo.toml";
        let envelope = serde_json::json!({"success": false, "diagnostics": {
            "code": "runner.lab_transport_failure", "message": message,
            "details": {"stage": "candidate_materialization", "expected_head": "a", "actual_head": "b"}
        }});
        let error = missing_terminal_artifact_evidence(
            "job-materialization",
            "gate-receipt.json",
            &envelope,
            42,
            "",
            false,
        );
        let public = lab_gate_public_error(&error, "homeboy://run/x/artifact/y".into());
        assert_eq!(public.code.as_str(), "runner.lab_transport_failure");
        assert_eq!(public.retryable, Some(true));
        assert_eq!(public.details["stage"], "candidate_materialization");
        assert!(public.message.contains(message));
        assert!(homeboy_agents::agent_task_gate::placement::is_lab_gate_transport_failure(&public));
    }

    /// A gate the runner stopped before it printed anything reports the
    /// runner's verdict, not a receipt parse error.
    #[test]
    fn a_gate_that_printed_nothing_names_its_exit_and_resource_guard() {
        let result = serde_json::json!({
            "exit_code": 1, "stdout": "", "stderr": "",
            "metrics": {"guard_violation": {
                "reason": "process_count_limit_exceeded", "message": "stopped",
                "rss_bytes": 8, "rss_limit_bytes": 16,
                "process_count": 1024, "process_count_limit": 1024,
                "top_processes": [{"name": "chrome-headless", "count": 79}]
            }}
        });
        let error = gate_printed_nothing("job-1", &result, "", false);
        let public = lab_gate_public_error(&error, "homeboy://run/x/artifact/y".into());
        assert!(
            public
                .message
                .contains("job `job-1` ended with exit code 1")
                && public
                    .message
                    .contains("resource_guard.process_count_limit_exceeded")
                && public.message.contains("chrome-headless"),
            "{}",
            public.message
        );
        assert_eq!(error.details["exit_code"], 1);
        assert_eq!(
            error.details["resource_guard"]["reason"],
            "process_count_limit_exceeded"
        );
        assert_eq!(public.details["gate_disposition"], "unavailable");
        assert!(
            homeboy_agents::agent_task_gate::placement::is_lab_gate_transport_failure(&public),
            "{public:?}"
        );

        let plain = gate_printed_nothing(
            "job-2",
            &serde_json::json!({"exit_code": 137, "stdout": ""}),
            "line 1\nKilled",
            false,
        );
        assert!(plain.message.contains("exit code 137") && plain.message.contains("Killed"));
    }
}

#[cfg(test)]
mod admission_wait_tests {
    use super::*;

    /// #20561: pressure holds and slot holds are timed as distinct phases, and
    /// the daemon's hold message becomes the wait detail.
    #[test]
    fn queued_gate_times_pressure_apart_from_slots_and_keeps_the_daemon_reason() {
        assert_eq!(
            lab_admission_wait_phase(false, Some("pressure")),
            "gate.lab.pressure_wait"
        );
        assert_eq!(
            lab_admission_wait_phase(false, Some("gate_load")),
            "gate.lab.pressure_wait"
        );
        assert_eq!(
            lab_admission_wait_phase(false, Some("gate_cpu_weight")),
            "gate.lab.capacity_wait"
        );
        assert_eq!(
            lab_admission_wait_phase(false, None),
            "gate.lab.capacity_wait"
        );
        assert_eq!(
            lab_admission_wait_phase(true, Some("pressure")),
            "stage.gate_toolchain_preflight.lab.pressure_wait"
        );
        let admission = serde_json::json!({
            "pending_admission_reason": "pressure",
            "message": "queued: held by homeboy-lab pressure (observed load 1.02/CPU ≥ budget 1.00/CPU)",
        });
        assert_eq!(
            lab_admission_wait_detail(&admission).as_deref(),
            Some("held by homeboy-lab pressure (observed load 1.02/CPU ≥ budget 1.00/CPU)")
        );
        assert_eq!(lab_admission_wait_detail(&serde_json::Value::Null), None);
    }
}
