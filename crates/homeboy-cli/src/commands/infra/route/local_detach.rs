//! Local-placement Cook detachment.
//!
//! Cook advertises a durable run id "persisted before materialization" as the
//! handle that makes a cook observable and recoverable independently of the
//! caller. A Cook running in the calling client's process group dies with
//! that client (#11476), so a local Cook runs as a daemon `step` instead: the
//! launcher admits its environment, submits the step, and returns a bounded
//! handoff (or, with `--wait`, follows the step's log to completion).
//!
//! The daemon spawns `homeboy agent-task cook --wait --cook-id <id> ...` with
//! `env_clear()` plus the environment admitted by
//! [`agent_task_service::admitted_cook_environment`], so the daemon's own
//! environment never decides which credentials a Cook gets. The step child
//! binds itself to the durable handoff with its exact PID and start identity
//! before it routes anything; the detached launcher returns after durable submission.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use homeboy::agents::agent_task_lifecycle;
use homeboy::agents::agent_task_service;
use homeboy::cli_surface::{Cli, Commands};
use homeboy::core::daemon::step_job;
use homeboy::core::Error;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::core::io::output_file::write_output_file;

const HANDOFF_SCHEMA: &str = "homeboy/agent-task-cook-local-detach-handoff/v1";

/// Bound on how long an attached launcher waits for the step child to bind.
const DEFAULT_HANDOFF_TIMEOUT_MS: u64 = 30_000;
const HANDOFF_POLL: Duration = Duration::from_millis(100);
const CHILD_DIAGNOSTIC_LOG_BYTES: u64 = 16 * 1024;
const CHILD_DIAGNOSTIC_TEXT_CHARS: usize = 2_048;

/// Test and operator override for the bounded handoff wait.
const HANDOFF_TIMEOUT_ENV: &str = "HOMEBOY_COOK_DETACH_HANDOFF_TIMEOUT_MS";
/// The step job that supervises this Cook; read when its attempt materializes.
use step_job::LOCAL_COOK_SUPERVISOR_JOB_ID_ENV;
const TEST_LOCAL_COOK_PAUSE_AFTER_CONTROLLER_START_PATH_ENV: &str =
    "HOMEBOY_TEST_LOCAL_COOK_PAUSE_AFTER_CONTROLLER_START_PATH";

/// Set once this process has bound itself to the step that runs it. Later
/// interception calls in the same process are execution, not a new launch.
static STEP_CHILD_BOUND: AtomicBool = AtomicBool::new(false);

/// A parent is persisted before the step exists. Until the step child binds
/// itself to it, an interrupted launcher must terminalize that parent instead
/// of leaving an unactionable pending handoff behind.
struct DetachedCookAdmission {
    store: agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: String,
    launcher_id: String,
    pending: bool,
    /// The error that stopped this launcher, recorded as the parent's diagnostic.
    failure: Option<String>,
}

impl DetachedCookAdmission {
    fn establish(cook_id: &str) -> homeboy::core::Result<Self> {
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
        let launcher_id = std::env::var(crate::cli_runtime::COOK_STARTUP_LAUNCHER_ID_ENV)
            .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
        agent_task_lifecycle::claim_detached_cook_handoff_parent_in_store(
            &store,
            cook_id,
            &launcher_id,
        )?;
        Ok(Self {
            store,
            cook_id: cook_id.to_string(),
            launcher_id,
            pending: true,
            failure: None,
        })
    }

    fn release(&mut self) {
        self.pending = false;
    }

    /// Keep the error that stops this launcher so the failed parent names it.
    fn record<T>(&mut self, result: homeboy::core::Result<T>) -> homeboy::core::Result<T> {
        if let Err(error) = &result {
            self.failure = Some(error.message.clone());
        }
        result
    }
}

impl Drop for DetachedCookAdmission {
    fn drop(&mut self) {
        if self.pending {
            let _ = agent_task_lifecycle::fail_claimed_detached_cook_handoff_parent_in_store(
                &self.store,
                &self.cook_id,
                &self.launcher_id,
                self.failure
                    .as_deref()
                    .unwrap_or("detached Cook launcher stopped before its step bound the handoff"),
            );
        }
    }
}

/// The step job this process runs as, when a daemon step launched it and it
/// has not yet bound itself.
fn unbound_step_job_id() -> Option<String> {
    if STEP_CHILD_BOUND.load(Ordering::SeqCst) {
        return None;
    }
    std::env::var(step_job::STEP_JOB_ID_ENV)
        .ok()
        .filter(|job_id| !job_id.trim().is_empty())
}

/// Mark this process as the bound step child. The job id leaves the
/// environment so a nested Cook (a gate running `homeboy agent-task cook`)
/// is an ordinary invocation rather than a second claim on this step.
fn mark_step_child_bound(job_id: &str) {
    STEP_CHILD_BOUND.store(true, Ordering::SeqCst);
    std::env::remove_var(step_job::STEP_JOB_ID_ENV);
    std::env::set_var(LOCAL_COOK_SUPERVISOR_JOB_ID_ENV, job_id);
}

pub(super) fn is_cook_step_child(cli: &Cli) -> bool {
    matches!(&cli.command, Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
    }) if cook.cook_id.is_some())
        && unbound_step_job_id().is_some()
}

pub(super) fn bound_supervisor_job_id() -> Option<String> {
    STEP_CHILD_BOUND
        .load(Ordering::SeqCst)
        .then(|| std::env::var(LOCAL_COOK_SUPERVISOR_JOB_ID_ENV).ok())
        .flatten()
}

fn emit_cook_receipt(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    output_file: Option<&str>,
) -> homeboy::core::Result<()> {
    let cook_id = &record.run_id;
    let status_command = format!("homeboy agent-task status {cook_id}");
    let mut receipt =
        json!({"run_id": cook_id, "state": record.state(), "status_command": status_command});
    let wait = record
        .detached_handoff()
        .and_then(|handoff| handoff.step_wait());
    if let Some((waiting_for, reason)) = wait {
        receipt["waiting_for"] = json!(waiting_for);
        receipt["reason"] = json!(reason);
    }
    let receipt = format!("{receipt}\n");
    if let Some(path) = output_file {
        write_output_file(path, &receipt)?;
    }
    // `--human` reads the queued wait as a line of text, so a launch is
    // never silent to an operator shell, TTY or not (#20476).
    let stdout_text = if crate::commands::utils::response::human_output() {
        let reason = wait.map_or(String::new(), |(_, reason)| format!("{reason} "));
        format!("Cook {cook_id} queued. {reason}Follow it: {status_command}\n")
    } else {
        receipt
    };
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(stdout_text.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|error| {
            Error::internal_io(error.to_string(), Some("write Cook receipt".to_string()))
        })
}

pub(crate) fn detach_cook_before_admission(
    cli: &Cli,
    argv: &[String],
    output_file: Option<&str>,
) -> homeboy::core::Result<()> {
    match intercept_local_detached_cook(cli, argv, output_file, false, None)? {
        Some(0) => Ok(()),
        _ => Err(Error::internal_unexpected(
            "Cook did not transfer to its controller step",
        )),
    }
}

fn own_process_identity(
) -> homeboy::core::Result<(u32, homeboy::core::process::ProcessStartIdentity)> {
    let pid = std::process::id();
    let identity = homeboy::core::process::process_start_identity(pid)
        .map_err(Error::internal_unexpected)?
        .ok_or_else(|| Error::internal_unexpected("Cook step has no kernel start identity"))?;
    Ok((pid, identity))
}

/// Whether this is a Cook requesting detached supervision.
fn is_unsupervised_local_cook(cli: &Cli) -> bool {
    cli.detach_after_handoff()
        && matches!(
            &cli.command,
            Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
                command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
            }) if !cook.preview
        )
}

fn local_cook_needs_supervision(cli: &Cli, provider_placement: Option<&str>) -> bool {
    matches!(
        cli.placement,
        homeboy::cli_surface::Placement::Auto
            | homeboy::cli_surface::Placement::Local
            | homeboy::cli_surface::Placement::LabOrLocal
    ) && (provider_placement == Some("local")
        || (cli.placement.allows_local_fallback() && provider_placement == Some("lab")))
        && matches!(
            &cli.command,
            Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
                command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
            }) if !cook.preview
        )
}

/// Durable local supervision needs both a separate child session and an exact
/// process identity for safe cancellation. Platforms without both retain the
/// normal foreground Cook path rather than making an ownership promise they
/// cannot enforce.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn local_cook_supervision_supported() -> bool {
    true
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn local_cook_supervision_supported() -> bool {
    false
}

/// Run a local Cook as a daemon `step` once its durable handoff exists. By
/// default return the handoff acknowledgement; `--wait` follows that same
/// durable step until it completes.
///
/// `runner_side` is true when this process is a Lab offload subprocess, a
/// managed-runner placement, or a runner-resident execution. Those children
/// complete the attempt under their existing owner without another handoff.
pub(super) fn intercept_local_detached_cook(
    cli: &Cli,
    normalized_args: &[String],
    output_file: Option<&str>,
    runner_side: bool,
    provider_placement: Option<&str>,
) -> homeboy::core::Result<Option<i32>> {
    let launch = || {
        intercept_local_detached_cook_once(
            cli,
            normalized_args,
            output_file,
            runner_side,
            provider_placement,
        )
    };
    let error = match launch() {
        Err(error) if is_platform_trust_failure(&error) => error,
        result => return result,
    };
    let requested_cook_id = match &cli.command {
        Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
        }) => cook.dispatch.run_id.is_some(),
        _ => false,
    };
    match recover_daemon_platform_trust() {
        // The replacement inherits this launcher's working session. A
        // generated Cook ID is free to launch again; an operator-chosen one
        // is already claimed by the failed handoff, so hand it back.
        DaemonTrustRecovery::Restarted if !requested_cook_id => launch(),
        recovery => Err(recovery.annotate(error)),
    }
}

/// macOS trust evaluation failing inside daemon-spawned `gh`/`git` while the
/// operator's own shell verifies the same hosts. The daemon's security session
/// has gone stale; only a daemon started from a healthy session recovers.
fn is_platform_trust_failure(error: &Error) -> bool {
    let text = format!("{} {}", error.message, error.details);
    text.contains("x509: OSStatus") || text.contains("errSecInternalComponent")
}

enum DaemonTrustRecovery {
    Restarted,
    /// This launcher fails the same verification, so the fault is not the
    /// daemon's and restarting it would not help.
    LauncherAlsoFails,
    Busy,
    Failed(String),
}

impl DaemonTrustRecovery {
    fn annotate(self, mut error: Error) -> Error {
        let (state, hint) = match self {
            Self::Restarted => (
                "daemon_restarted",
                "The daemon was restarted from this shell; launch the Cook again.".to_string(),
            ),
            Self::LauncherAlsoFails => (
                "launcher_also_fails",
                "This shell also fails TLS verification; repair the system trust store or network before retrying.".to_string(),
            ),
            Self::Busy => (
                "daemon_busy",
                "The daemon owns running work, so it was not restarted. Once it is idle, run `homeboy daemon stop && homeboy daemon ensure-running` from a login shell.".to_string(),
            ),
            Self::Failed(reason) => (
                "restart_failed",
                format!("Restarting the daemon failed ({reason}); run `homeboy daemon stop && homeboy daemon ensure-running` from a login shell."),
            ),
        };
        error.details["daemon_platform_trust"] = json!({ "recovery": state });
        error.with_hint(hint)
    }
}

fn recover_daemon_platform_trust() -> DaemonTrustRecovery {
    let launcher_verifies = homeboy_core::git::GhClient::for_default_host()
        .output(&["api", "rate_limit", "--silent"])
        .map(|output| {
            output.status.success() || !String::from_utf8_lossy(&output.stderr).contains("x509")
        })
        .unwrap_or(true);
    if !launcher_verifies {
        return DaemonTrustRecovery::LauncherAlsoFails;
    }
    match homeboy::core::daemon::restart_idle_daemon() {
        Ok(true) => {
            eprintln!(
                "homeboy: the daemon failed TLS trust verification that this shell passes; restarted it from this shell and relaunching the Cook"
            );
            DaemonTrustRecovery::Restarted
        }
        Ok(false) => DaemonTrustRecovery::Busy,
        Err(error) => DaemonTrustRecovery::Failed(error.message),
    }
}

fn intercept_local_detached_cook_once(
    cli: &Cli,
    normalized_args: &[String],
    output_file: Option<&str>,
    runner_side: bool,
    provider_placement: Option<&str>,
) -> homeboy::core::Result<Option<i32>> {
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
    }) = &cli.command
    else {
        return Ok(None);
    };
    if STEP_CHILD_BOUND.load(Ordering::SeqCst) {
        return Ok(None);
    }
    // The step child binds its exact identity to the handoff it runs before
    // it can persist an attempt, so cancellation can signal it and the
    // launcher can prove ownership.
    if let Some(job_id) = unbound_step_job_id() {
        if cook.cook_id.is_none() {
            return Ok(None);
        }
        #[cfg(feature = "test-support")]
        homeboy::core::test_support::wait_at_file_gate("HOMEBOY_TEST_COOK_ADMISSION_GATE")?;
        bind_cook_step_child(&job_id, cook)?;
        return Ok(None);
    }
    // Runner-owned attempts must complete in their existing owner's process.
    if runner_side {
        return Ok(None);
    }
    let durable_local_ownership = local_cook_needs_supervision(cli, provider_placement);
    if !is_unsupervised_local_cook(cli) && !durable_local_ownership {
        return Ok(None);
    }
    if !local_cook_supervision_supported() {
        return if cli.detach_after_handoff() || durable_local_ownership {
            Err(Error::validation_invalid_argument(
                "placement",
                "local Cook detachment requires a platform with session detachment and exact process start identity support",
                None,
                None,
            ))
        } else {
            Ok(None)
        };
    }

    let cook_id = cook
        .dispatch
        .run_id
        .clone()
        .unwrap_or_else(super::new_cook_id);
    let key_guard = match cook
        .admission_key
        .as_deref()
        .filter(|_| cli.detach_after_handoff())
    {
        Some(key) => match agent_task_service::acquire_cook_admission_key(key, &cook_id)? {
            agent_task_service::CookAdmissionKeyClaim::Available(guard) => Some(guard),
            agent_task_service::CookAdmissionKeyClaim::InFlight(report) => {
                let report = serde_json::to_value(report)
                    .map_err(|error| Error::internal_json(error.to_string(), None))?;
                return Ok(Some(super::super::output_runtime::emit_existing_cook(
                    report,
                    output_file,
                )));
            }
        },
        None => None,
    };
    // Bind the caller's replay inputs before claiming a run or submitting a
    // notification-capable job. Dropping the stage leaves no admission record.
    if cli.detach_after_handoff() {
        super::stage_cook_admission_inputs(
            normalized_args,
            &cook_id,
            detached_route(cli).as_ref(),
            cook.prompt_snapshot
                .as_ref()
                .map(|snapshot| snapshot.content.as_str()),
        )?;
    }
    let mut child_args =
        detached_cook_child_args(normalized_args, &cook_id, cli.detach_after_handoff());
    // A step child cannot answer a `--prompt -`: its stdin is closed and the
    // bytes live only in the launcher's pipe. Capture them here so the exact
    // prompt survives the handoff instead of the cook stalling on an empty read.
    let stdin_prompt_snapshot = cook
        .prompt_snapshot
        .as_ref()
        .filter(|snapshot| snapshot.source == "stdin")
        .map(|snapshot| snapshot.content.clone());
    match stdin_prompt_snapshot {
        Some(prompt) => materialize_stdin_prompt_content(&mut child_args, &cook_id, &prompt)?,
        None => materialize_stdin_prompt(&mut child_args, &cook_id)?,
    };

    let mut admission = DetachedCookAdmission::establish(&cook_id)?;
    // When authoritative daemon status authorizes a confirmation-free idle
    // restart, recover under the exact lease and continue this same request
    // instead of making the operator reconstruct it (#13513).
    let controller_client = admission
        .record(homeboy::core::daemon::LocalControllerJobClient::connect_current_build())?;
    let mut overrides = vec![(
        crate::cli_runtime::COOK_STARTUP_LAUNCHER_ID_ENV.to_string(),
        admission.launcher_id.clone(),
    )];
    overrides.extend(
        homeboy::core::notification_route::child_env(detached_route(cli).as_ref())
            .into_iter()
            .map(|(name, value)| (name.to_string(), value)),
    );
    let environment = agent_task_service::admitted_cook_environment(overrides)?;
    let (program, cwd) = step_program_and_cwd()?;
    let request = agent_task_service::cook_launch_step_request(
        &cook_id,
        &admission.launcher_id,
        &program,
        child_args,
        &cwd,
        environment,
    );
    let submission = admission.record(
        request
            .submission()
            .and_then(|submission| controller_client.submit_with_disposition(submission)),
    )?;
    let job_id = submission.job.id.to_string();
    // Transfer custody to the step: a slow one must not lose its admission
    // when the launcher exits before the child can project its own identity.
    // Submission already started it, so its child may have bound first.
    let admitted = agent_task_lifecycle::record_claimed_detached_cook_step_admission_in_store(
        &admission.store,
        &cook_id,
        &admission.launcher_id,
        &job_id,
    )?;
    // A held admission (a reservation) persists the step in
    // `pending_resource_admission`; the daemon starts it once released, and
    // its child binds this handoff.
    if cli.detach_after_handoff() {
        if let Some(guard) = key_guard {
            admission.record(guard.claim(&cook_id))?;
        }
        if submission.pending_admission.is_none() {
            admission.record(controller_client.start(&job_id))?;
        }
        admission.release();
        emit_cook_receipt(&admitted, output_file)?;
        return Ok(Some(0));
    }
    if let Some(reason) = submission.pending_admission {
        admission.release();
        let envelope = homeboy::core::pending_admission::PendingAdmission::held(Some(reason))
            .record(json!({
                "schema": HANDOFF_SCHEMA,
                "cook_id": cook_id,
                "controller_job": { "state": "queued", "job_id": job_id },
                "status_command": format!("homeboy agent-task status {cook_id}"),
                "cancel_command": format!("homeboy agent-task cancel {cook_id}"),
            }));
        print!("{}", finalize_handoff_envelope(&envelope, output_file)?);
        return Ok(Some(0));
    }
    controller_client.start(&job_id)?;
    let _suspended = crate::runner::StagingIdentityScope::suspend();
    pause_after_controller_start_for_test()?;
    let binding = await_step_binding(&controller_client, &job_id, handoff_timeout(), || {
        step_bound_handoff(&admission.store, &cook_id, &job_id)
    })?;
    let problem = match binding {
        StepBinding::Bound => None,
        StepBinding::Ended => Some("detached Cook step ended without binding its handoff"),
        StepBinding::TimedOut => {
            let _ =
                controller_client.cancel(&job_id, "detached Cook step did not bind its handoff");
            Some(
                "detached Cook step did not bind its handoff before the bounded admission deadline",
            )
        }
    };
    if let Some(problem) = problem {
        return Err(detached_child_pre_admission_error(
            &job_id,
            durable_run_id_for_cook(&cook_id, Some(&job_id)).as_deref(),
            &step_log_path(&job_id),
            problem,
        ));
    }
    // The step child owns the handoff now. Later client-side observation
    // failures must not rewrite the authoritative parent.
    admission.release();
    // Attachment is observation only. The step owns the Cook, so losing this
    // client cannot cancel provider work.
    follow_step_log(&controller_client, &job_id)
}

/// Bind this step child to the detached handoff it runs, with its exact
/// process identity. Re-entry by the same child is a no-op.
fn bind_cook_step_child(
    job_id: &str,
    cook: &crate::commands::agent_task::AgentTaskCookArgs,
) -> homeboy::core::Result<()> {
    let cook_id = cook.dispatch.run_id.clone().ok_or_else(|| {
        Error::validation_invalid_argument(
            "cook_id",
            "a Cook step must name its durable Cook id",
            None,
            None,
        )
    })?;
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let launcher_id = match std::env::var(crate::cli_runtime::COOK_STARTUP_LAUNCHER_ID_ENV) {
        Ok(launcher_id) => launcher_id,
        // A workflow `cook` step has no launcher process: the step itself
        // launches the Cook, so it claims the handoff as its own launcher.
        Err(_) => {
            agent_task_lifecycle::claim_detached_cook_handoff_parent_in_store(
                &store, &cook_id, job_id,
            )?;
            std::env::set_var(crate::cli_runtime::COOK_STARTUP_LAUNCHER_ID_ENV, job_id);
            job_id.to_string()
        }
    };
    let (pid, identity) = own_process_identity()?;
    agent_task_lifecycle::record_claimed_detached_cook_handoff_supervision_in_store(
        &store,
        &cook_id,
        &launcher_id,
        pid,
        identity,
        job_id,
    )?;
    mark_step_child_bound(job_id);
    Ok(())
}

/// The program a step runs is this exact (pinned) runtime, from this exact
/// working directory, so the step executes what the operator invoked.
fn step_program_and_cwd() -> homeboy::core::Result<(PathBuf, PathBuf)> {
    let program = step_job::durable_step_program()?;
    let cwd = std::env::current_dir().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("resolve working directory for a Cook step".to_string()),
        )
    })?;
    Ok((program, cwd))
}

/// Submit and start one step, returning its job id. The key makes a replayed
/// submission converge on the same step instead of spawning a second child.
pub(super) fn submit_step(
    client: &homeboy::core::daemon::LocalControllerJobClient,
    request: &step_job::StepJobRequest,
) -> homeboy::core::Result<String> {
    let job = client.submit(request.submission()?)?;
    let job_id = job.id.to_string();
    client.start(&job_id)?;
    Ok(job_id)
}

fn step_bound_handoff(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    job_id: &str,
) -> bool {
    store.read_record_bounded(cook_id).is_ok_and(|record| {
        record
            .detached_handoff()
            .is_some_and(|handoff| handoff.was_supervised_by(job_id))
    })
}

enum StepBinding {
    Bound,
    Ended,
    TimedOut,
}

/// Observe binding even if the step materializes or ends between polls.
fn await_step_binding(
    client: &homeboy::core::daemon::LocalControllerJobClient,
    job_id: &str,
    timeout: Duration,
    bound: impl Fn() -> bool,
) -> homeboy::core::Result<StepBinding> {
    let started = Instant::now();
    loop {
        if bound() {
            return Ok(StepBinding::Bound);
        }
        if client.status(job_id)?.status.is_terminal() {
            return Ok(if bound() {
                StepBinding::Bound
            } else {
                StepBinding::Ended
            });
        }
        if started.elapsed() >= timeout {
            return Ok(StepBinding::TimedOut);
        }
        std::thread::sleep(HANDOFF_POLL);
    }
}

fn step_log_path(job_id: &str) -> PathBuf {
    step_job::step_job_dir(job_id)
        .map(|dir| dir.join(step_job::STEP_LOG_FILE))
        .unwrap_or_default()
}

/// Stream the step's log until the step ends, returning the child's exit code.
fn follow_step_log(
    client: &homeboy::core::daemon::LocalControllerJobClient,
    job_id: &str,
) -> homeboy::core::Result<Option<i32>> {
    let log_path = step_log_path(job_id);
    let mut offset = 0_u64;
    loop {
        let terminal = client.status(job_id)?;
        offset = print_log_from(&log_path, offset);
        if terminal.status.is_terminal() {
            print_log_from(&log_path, offset);
            let exit_code = step_job::recorded_step_exit_code(job_id).unwrap_or(
                if terminal.status == homeboy::core::api_jobs::JobStatus::Succeeded {
                    0
                } else {
                    1
                },
            );
            return Ok(Some(exit_code));
        }
        std::thread::sleep(HANDOFF_POLL);
    }
}

fn print_log_from(log_path: &Path, offset: u64) -> u64 {
    use std::io::{Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(log_path) else {
        return offset;
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return offset;
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return offset;
    }
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(&bytes);
    let _ = stdout.flush();
    offset + bytes.len() as u64
}

/// Pause the real launcher at the only boundary that has already started the
/// daemon step. The marker makes interruption coverage deterministic without
/// changing the production handoff sequence.
fn pause_after_controller_start_for_test() -> homeboy::core::Result<()> {
    let Some(path) = std::env::var_os(TEST_LOCAL_COOK_PAUSE_AFTER_CONTROLLER_START_PATH_ENV) else {
        return Ok(());
    };
    std::fs::write(&path, b"controller_started").map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(PathBuf::from(path).display().to_string()),
        )
    })?;
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Serialize once, then write that exact acknowledgement wherever the caller
/// requested it. This keeps stdout and `--output` from becoming competing
/// handoff contracts.
fn finalize_handoff_envelope(
    envelope: &Value,
    output_file: Option<&str>,
) -> homeboy::core::Result<String> {
    let stdout = serde_json::to_string_pretty(envelope).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize detached local cook handoff".to_string()),
        )
    })?;
    if let Some(path) = output_file {
        write_output_file(path, &stdout)?;
    }
    Ok(stdout)
}

/// The argv the Cook step executes.
///
/// Explicit `--wait` makes the child execute to terminal completion, and
/// `--cook-id` names the durable Cook it runs. Forwarded arguments stay
/// untouched; the launcher alone owns the handoff acknowledgement and its
/// output file.
fn detached_cook_child_args(
    normalized_args: &[String],
    cook_id: &str,
    consume_output: bool,
) -> Vec<String> {
    let mut args = vec!["--wait".to_string()];
    let owned_args = crate::command_capability::homeboy_owned_args(normalized_args);
    let mut values = owned_args.iter().skip(1);
    while let Some(arg) = values.next() {
        if arg == "--wait" || arg.starts_with("--wait=") {
            continue;
        }
        if arg == "--run-id" {
            let _ = values.next();
            continue;
        }
        if arg.starts_with("--run-id=") {
            continue;
        }
        // The launcher writes the handoff envelope to both destinations. The
        // child must not overwrite that durable acknowledgement at completion.
        if consume_output && (arg == "--output" || arg == "-o") {
            let _ = values.next();
            continue;
        }
        if consume_output && arg.starts_with("--output=") {
            continue;
        }
        args.push(arg.clone());
    }
    args.push("--cook-id".to_string());
    args.push(cook_id.to_string());
    args.extend_from_slice(&normalized_args[owned_args.len()..]);
    args
}

/// The destination the detached cook's notifications belong to.
///
/// Resolved from the launcher's own arguments rather than from
/// `notification_route::current()`, because detachment is intercepted during
/// argument routing — before the runtime binds the thread-local route — so the
/// thread-local is still empty here.
///
/// A route this process could not resolve is `None` rather than an error. The
/// runtime already validated this exact pair before routing, so a failure here
/// is unreachable; and notification routing is observability, which must never
/// take a cook down with it.
pub(super) fn detached_route(
    cli: &Cli,
) -> Option<homeboy::core::notification_route::NotificationRoute> {
    homeboy::core::notification_route::from_cli_or_env(
        cli.notification_transport.as_deref(),
        cli.notification_route.as_deref(),
    )
    .ok()
    .and_then(homeboy::core::notification_route::NotificationRouteContext::into_route)
}

/// Replace a `--prompt -` stdin request with a private file the step can read.
fn materialize_stdin_prompt(args: &mut [String], cook_id: &str) -> homeboy::core::Result<()> {
    if stdin_prompt_index(args).is_none() {
        return Ok(());
    }
    let prompt =
        homeboy::agents::agent_task_prompts::read_prompt_input_bounded("-", handoff_timeout())?;
    materialize_stdin_prompt_content(args, cook_id, &prompt)
}

fn materialize_stdin_prompt_content(
    args: &mut [String],
    cook_id: &str,
    prompt: &str,
) -> homeboy::core::Result<()> {
    let Some(index) = stdin_prompt_index(args) else {
        return Ok(());
    };
    if prompt.is_empty() {
        return Err(Error::validation_invalid_argument(
            "prompt",
            "agent-task cook --prompt - received empty stdin",
            None,
            None,
        ));
    }
    let path = crate::cli_runtime::persist_cook_stdin_replay_prompt(
        &homeboy::core::paths::homeboy_data()?,
        cook_id,
        prompt,
    )?;
    rewrite_stdin_prompt_arg(args, index, &path);
    Ok(())
}

fn rewrite_stdin_prompt_arg(args: &mut [String], index: usize, path: &Path) {
    args[index] = if args[index] == "-" {
        format!("@{}", path.display())
    } else {
        format!("--prompt=@{}", path.display())
    };
}

/// Index of the argv element holding a stdin prompt request, if any.
///
/// Both spellings clap accepts are covered: a separated `--prompt -` names the
/// following element, an attached `--prompt=-` names itself.
fn stdin_prompt_index(args: &[String]) -> Option<usize> {
    args.iter().enumerate().find_map(|(index, arg)| {
        if arg == "--prompt" && args.get(index + 1).is_some_and(|value| value.trim() == "-") {
            Some(index + 1)
        } else if arg == "--prompt=-" {
            Some(index)
        } else {
            None
        }
    })
}

fn handoff_timeout() -> Duration {
    let millis = std::env::var(HANDOFF_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_HANDOFF_TIMEOUT_MS);
    Duration::from_millis(millis)
}

/// Return a child error only when the captured stream proves it is Homeboy's
/// typed command result. Arbitrary child output is evidence for the session log,
/// not safe structured data for an operator-facing error.
fn detached_child_pre_admission_error(
    job_id: &str,
    durable_run_id: Option<&str>,
    log_path: &Path,
    problem: &str,
) -> Error {
    let diagnostic = detached_child_diagnostic(log_path);
    let (message, child_diagnostic, diagnostic_unavailable_reason) = match diagnostic {
        Ok(diagnostic) => (
            format!(
                "{problem}: {}",
                diagnostic["message"]
                    .as_str()
                    .unwrap_or("child diagnostic unavailable")
            ),
            Some(diagnostic),
            None,
        ),
        Err(reason) => (problem.to_string(), None, Some(reason)),
    };
    let mut error = Error::validation_invalid_argument(
        "handoff",
        message,
        None,
        Some({
            let mut hints = vec![format!(
                "Inspect the controller job with: homeboy daemon status (controller job: {job_id})."
            )];
            hints.push(match durable_run_id {
                Some(run_id) => format!("Inspect the durable agent-task run with: homeboy agent-task status {run_id}."),
                None => "No durable agent-task run was created; re-run the original detached Cook command after addressing the failure.".to_string(),
            });
            hints
        }),
    );
    error.details = json!({
        "field": "handoff",
        "problem": problem,
        "classification": "detached_cook_pre_admission_failure",
        "controller_job": {
            "id": job_id,
            "reference_type": "controller_job",
            "agent_task_status_compatible": false,
            "follow_up": "homeboy daemon status",
        },
        "durable_agent_task_run": {
            "exists": durable_run_id.is_some(),
            "run_id": durable_run_id,
            "status_command": durable_run_id.map(|run_id| format!("homeboy agent-task status {run_id}")),
        },
        "child_diagnostic": child_diagnostic,
        "child_diagnostic_unavailable_reason": diagnostic_unavailable_reason,
        "launcher_log": log_path.display().to_string(),
        "replay": "re-run the original detached Cook command",
    });
    error
}

/// Read the last typed `homeboy/command-result/v3` failure out of a bounded
/// prefix of a redirected child log. Reused by the exact Cook execution-step
/// worker path (#15009) as well as the detached-launcher pre-admission path
/// this was written for, since both redirect the same JSON envelope to a log
/// file and need the same bounded, redacted extraction.
pub(super) fn detached_child_diagnostic(log_path: &Path) -> Result<Value, &'static str> {
    let file =
        std::fs::File::open(log_path).map_err(|_| "child diagnostic log could not be read")?;
    let mut bytes = Vec::new();
    file.take(CHILD_DIAGNOSTIC_LOG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "child diagnostic log could not be read")?;
    if bytes.is_empty() {
        return Err("child diagnostic log was empty");
    }
    if bytes.len() as u64 > CHILD_DIAGNOSTIC_LOG_BYTES {
        return Err("child diagnostic log exceeded the bounded diagnostic capture");
    }
    let error = bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'{')
        .find_map(|(start, _)| {
            let mut stream = serde_json::Deserializer::from_slice(&bytes[start..]);
            let value = Value::deserialize(&mut stream).ok()?;
            value
                .as_object()
                .filter(|result| {
                    result.get("schema").and_then(Value::as_str)
                        == Some("homeboy/command-result/v3")
                        && result.get("success").and_then(Value::as_bool) == Some(false)
                })
                // The real v3 envelope carries its typed failure under
                // `diagnostics`, not `error` (`CommandResultEnvelope::diagnostics`,
                // `homeboy-cli/src/commands/utils/response.rs`); only envelopes
                // without one fall through to the narrow fallback below.
                .and_then(|result| result.get("diagnostics"))
                .filter(|error| {
                    error.get("code").and_then(Value::as_str).is_some()
                        && error.get("message").and_then(Value::as_str).is_some()
                })
                .cloned()
        })
        .ok_or("child diagnostic log did not contain a typed command error")?;
    let mut error = homeboy::core::redaction::redact_json(&error);
    bound_child_diagnostic(&mut error, 0);
    Ok(error)
}

fn durable_run_id_for_cook(cook_id: &str, supervisor_job_id: Option<&str>) -> Option<String> {
    let parent = agent_task_lifecycle::exact_record(cook_id).ok();
    let handoff = parent
        .as_ref()
        .and_then(agent_task_lifecycle::AgentTaskRunRecord::detached_handoff);
    let run_id = agent_task_lifecycle::cook_index(cook_id)
        .ok()
        .map(|index| index.latest_run_id)
        .or_else(|| {
            handoff.and_then(|handoff| {
                handoff
                    .attempt_run_id
                    .clone()
                    .or_else(|| handoff.materializing_attempt_run_id.clone())
            })
        })?;
    if run_id.trim().is_empty() {
        return None;
    }
    let record = agent_task_lifecycle::exact_record(&run_id).ok()?;
    supervisor_job_id
        .is_none_or(|job_id| {
            record
                .execution_supervisor()
                .is_some_and(|supervisor| supervisor.job_id() == job_id)
                || handoff
                    .is_some_and(|handoff| handoff.supervisor_job_id.as_deref() == Some(job_id))
        })
        .then_some(run_id)
}

fn bound_child_diagnostic(value: &mut Value, depth: usize) {
    if depth >= 4 {
        *value = Value::String("[omitted: diagnostic depth limit]".to_string());
        return;
    }
    match value {
        Value::String(text) => {
            if text.chars().count() > CHILD_DIAGNOSTIC_TEXT_CHARS {
                *text = format!(
                    "{}...[truncated]",
                    text.chars()
                        .take(CHILD_DIAGNOSTIC_TEXT_CHARS)
                        .collect::<String>()
                );
            }
        }
        Value::Array(items) => {
            items.truncate(8);
            for item in items {
                bound_child_diagnostic(item, depth + 1);
            }
        }
        Value::Object(entries) => {
            for item in entries.values_mut() {
                bound_child_diagnostic(item, depth + 1);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {

    /// Tests are the entry point for their own unit of work, so the store
    /// resolves once here (#7505).
    fn test_lifecycle_store() -> homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore {
        homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .expect("lifecycle store")
    }
    use super::*;
    use clap::Parser;
    use std::process::Command;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn cook_cli(extra: &[&str]) -> (Cli, Vec<String>) {
        let mut argv = vec!["homeboy"];
        argv.extend_from_slice(extra);
        argv.extend_from_slice(&[
            "agent-task",
            "cook",
            "--prompt",
            "implement the fix",
            "--to-worktree",
            "repo@branch",
            "--verify",
            "true",
        ]);
        let cli = Cli::try_parse_from(argv.clone()).expect("parse cook invocation");
        (cli, args(&argv))
    }

    /// A detached cook is a different process, so the launcher's route reaches
    /// it only if something writes it onto the child environment.
    #[test]
    fn a_detached_cook_child_carries_an_explicit_route() {
        let (cli, _) = cook_cli(&[
            "--placement",
            "local",
            "--notification-transport",
            "extension.run-completion",
            "--notification-route",
            "opaque-destination",
        ]);

        let route = detached_route(&cli).expect("an explicit route resolves");

        assert_eq!(
            homeboy::core::notification_route::child_env(Some(&route)),
            vec![
                (
                    homeboy::core::notification_route::NOTIFICATION_TRANSPORT_ENV,
                    "extension.run-completion".to_string()
                ),
                (
                    homeboy::core::notification_route::NOTIFICATION_ROUTE_ENV,
                    "opaque-destination".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_runner_owned_execution_completes_without_recursive_detachment() {
        let (cli, normalized) = cook_cli(&["--placement", "local"]);

        assert_eq!(
            intercept_local_detached_cook(&cli, &normalized, None, true, Some("local"))
                .expect("runner retains execution ownership"),
            None
        );
    }

    /// Local placement transfers durable ownership before provider submission;
    /// the initiating client is only an observer. Non-local and preview Cooks
    /// must not enter this handoff.
    #[test]
    fn local_cook_ownership_is_not_optional() {
        let normalized = args(&[
            "homeboy",
            "--wait",
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--run-id",
            "attached",
            "--prompt",
            "implement the fix",
            "--to-worktree",
            "repo@branch",
            "--verify",
            "true",
        ]);
        let local = Cli::try_parse_from(&normalized).expect("parse local Cook");
        assert!(!is_unsupervised_local_cook(&local));
        assert!(local_cook_needs_supervision(&local, Some("local")));
        assert!(!local_cook_needs_supervision(&local, Some("lab")));

        let preview = Cli::try_parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "implement the fix",
            "--to-worktree",
            "repo@branch",
            "--verify",
            "true",
            "--preview",
        ])
        .expect("parse preview cook invocation");
        assert!(!is_unsupervised_local_cook(&preview));
        assert!(!local_cook_needs_supervision(&preview, Some("local")));

        let (fallback, _) = cook_cli(&["--placement", "lab-or-local", "--wait"]);
        assert!(local_cook_needs_supervision(&fallback, Some("local")));
        assert!(local_cook_needs_supervision(&fallback, Some("lab")));

        let (auto, normalized) = cook_cli(&["--placement", "auto", "--wait"]);
        assert!(!is_unsupervised_local_cook(&auto));
        assert!(local_cook_needs_supervision(&auto, Some("local")));
        assert_eq!(
            intercept_local_detached_cook(&auto, &normalized, None, false, Some("lab"))
                .expect("non-local route falls through"),
            None,
        );
    }

    #[test]
    fn detachment_owns_the_controller_for_cook_placements_only() {
        for placement in ["auto", "lab", "local", "lab-or-local"] {
            let (cli, _) = cook_cli(&["--placement", placement]);
            assert!(is_unsupervised_local_cook(&cli), "{placement}");
        }

        let status = Cli::try_parse_from(["homeboy", "--placement", "local", "project", "status"])
            .expect("parse status invocation");
        assert!(!is_unsupervised_local_cook(&status));
    }

    /// The observed failure: a daemon-spawned `gh` could not verify GitHub
    /// while the operator's shell could. Only that triggers a daemon restart;
    /// an ordinary network failure is not the daemon's to fix.
    #[test]
    fn only_platform_trust_failures_trigger_daemon_trust_recovery() {
        let mut trust = Error::validation_invalid_argument(
            "handoff",
            "detached Cook failed before durable admission: IO error",
            None,
            None,
        );
        trust.details["child_diagnostic"] = json!({
            "error": "GitHub was unreachable while resolving the issue's linked PRs; retry the Cook: Post \"https://api.github.com/graphql\": tls: failed to verify certificate: x509: OSStatus -26276"
        });
        assert!(is_platform_trust_failure(&trust));

        let dns = Error::internal_io(
            "GitHub was unreachable while resolving the issue's linked PRs; retry the Cook: dial tcp: lookup api.github.com: no such host".to_string(),
            None,
        );
        assert!(!is_platform_trust_failure(&dns));
    }

    /// The child pins exactly one `--cook-id`, whether generated or taken from
    /// an explicit `--run-id`, and runs attached (`--wait`).
    #[test]
    fn child_args_pin_a_single_cook_id_and_run_attached() {
        for (run_id_args, cook_id) in [
            (&[][..], "cook-generated"),
            (&["--run-id", "cook-explicit"][..], "cook-explicit"),
        ] {
            let mut normalized = args(&["homeboy", "--placement", "local", "agent-task", "cook"]);
            normalized.extend(args(run_id_args));
            normalized.extend(args(&["--prompt", "fix it"]));

            let child = detached_cook_child_args(&normalized, cook_id, true);

            assert_eq!(
                child,
                args(&[
                    "--wait",
                    "--placement",
                    "local",
                    "agent-task",
                    "cook",
                    "--prompt",
                    "fix it",
                    "--cook-id",
                    cook_id,
                ])
            );
        }
    }

    /// A detached launcher owns `--output` (the handoff envelope); an attached
    /// child keeps it for its terminal report.
    #[test]
    fn child_args_forward_output_only_when_attached() {
        let normalized = args(&[
            "homeboy",
            "--output",
            "/tmp/cook.json",
            "agent-task",
            "cook",
            "--prompt",
            "fix it",
        ]);

        let detached = detached_cook_child_args(&normalized, "cook-output", true);
        assert!(!detached
            .iter()
            .any(|arg| arg == "--output" || arg == "/tmp/cook.json"));

        let attached = detached_cook_child_args(&normalized, "cook-output", false);
        assert!(attached
            .windows(2)
            .any(|args| args == ["--output", "/tmp/cook.json"]));
    }

    /// The re-executed cook must be the requested cook. Anything the launcher
    /// silently drops is work the operator asked for and did not get.
    #[test]
    fn child_args_preserve_every_other_flag_verbatim() {
        let normalized = args(&[
            "homeboy",
            "--placement",
            "local",
            "--allow-dirty-lab-workspace",
            "agent-task",
            "cook",
            "--to-worktree",
            "repo@branch",
            "--verify",
            "true",
            "--max-attempts",
            "5",
            "--no-finalize",
        ]);

        let child = detached_cook_child_args(&normalized, "cook-generated", true);

        for expected in [
            "--allow-dirty-lab-workspace",
            "--to-worktree",
            "repo@branch",
            "--verify",
            "--max-attempts",
            "5",
            "--no-finalize",
        ] {
            assert!(child.iter().any(|arg| arg == expected), "{child:?}");
        }
    }

    /// A detached child's stdin is closed, and the piped bytes live only in the
    /// launcher's pipe. Losing them would strand the cook on an empty prompt.
    /// A literal `-` that is the value of some other option is not a prompt.
    #[test]
    fn only_the_prompt_option_claims_a_stdin_marker() {
        assert_eq!(
            stdin_prompt_index(&args(&["--base", "-", "--prompt", "@task.md"])),
            None
        );
        assert_eq!(
            stdin_prompt_index(&args(&["--prompt", "-", "--no-finalize"])),
            Some(1)
        );
        assert_eq!(
            stdin_prompt_index(&args(&["--prompt=-", "--no-finalize"])),
            Some(0)
        );
    }

    #[test]
    fn an_exited_child_preserves_a_bounded_redacted_typed_diagnostic() {
        let directory = tempfile::tempdir().expect("diagnostic directory");
        let log_path = directory.path().join("cook.log");
        let result = serde_json::to_string_pretty(&json!({
                "schema": "homeboy/command-result/v3",
                "success": false,
                "diagnostics": {
                    "code": "validation.invalid_argument",
                    "message": format!("provider token=super-secret was rejected {}", "x".repeat(CHILD_DIAGNOSTIC_TEXT_CHARS)),
                    "details": { "field": "provider", "nested": { "value": "x" } },
                    "hints": ["supply a valid provider"]
                }
            }))
            .expect("serialize typed child diagnostic");
        std::fs::write(&log_path, format!("progress: starting Cook\n{result}\n"))
            .expect("write child diagnostic");

        let error = detached_child_pre_admission_error(
            "controller-job-14376",
            Some("cook-14376-attempt-1"),
            &log_path,
            "detached Cook exited before materializing an executable plan",
        );

        assert_eq!(
            error.details["classification"],
            "detached_cook_pre_admission_failure"
        );
        assert_eq!(
            error.details["child_diagnostic"]["code"],
            "validation.invalid_argument"
        );
        assert_eq!(
            error.details["child_diagnostic"]["details"]["field"],
            "provider"
        );
        let child_message = error.details["child_diagnostic"]["message"]
            .as_str()
            .expect("typed message");
        assert!(child_message.contains("[REDACTED]"));
        assert!(child_message.ends_with("...[truncated]"));
        assert_eq!(error.details["durable_agent_task_run"]["exists"], true);
        assert_eq!(
            error.details["durable_agent_task_run"]["run_id"],
            "cook-14376-attempt-1"
        );
        assert_eq!(
            error.details["durable_agent_task_run"]["status_command"],
            "homeboy agent-task status cook-14376-attempt-1"
        );
        assert_eq!(
            error.details["controller_job"]["agent_task_status_compatible"],
            false
        );
        assert_eq!(
            error.details["controller_job"]["follow_up"],
            "homeboy daemon status"
        );
    }

    #[test]
    fn missing_child_diagnostic_uses_a_narrow_explained_fallback() {
        let directory = tempfile::tempdir().expect("diagnostic directory");
        let log_path = directory.path().join("absent-cook.log");

        let error = detached_child_pre_admission_error(
            "controller-job-absent",
            None,
            &log_path,
            "detached Cook exited before materializing an executable plan",
        );

        assert_eq!(error.details["child_diagnostic"], Value::Null);
        assert_eq!(
            error.details["child_diagnostic_unavailable_reason"],
            "child diagnostic log could not be read"
        );
        assert_eq!(error.details["durable_agent_task_run"]["exists"], false);
    }

    #[test]
    fn output_file_receives_the_exact_stdout_handoff_envelope() {
        let directory = tempfile::tempdir().expect("output directory");
        let path = directory.path().join("handoff.json");
        let envelope = serde_json::json!({ "schema": HANDOFF_SCHEMA, "cook_id": "cook-output" });

        let stdout = finalize_handoff_envelope(&envelope, Some(path.to_str().expect("utf-8 path")))
            .expect("finalize handoff");

        assert_eq!(std::fs::read_to_string(path).expect("read output"), stdout);
    }

    #[test]
    fn second_launcher_cannot_adopt_or_terminalize_pending_handoff_parent() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "cook-exclusive-launcher";
            let first = DetachedCookAdmission::establish(cook_id)
                .expect("first launcher owns pending parent");
            let second = DetachedCookAdmission::establish(cook_id);
            assert!(second.is_err(), "second launcher must be fenced out");

            let parent = agent_task_lifecycle::exact_record(cook_id)
                .expect("first parent remains discoverable");
            assert_eq!(
                parent.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            assert_eq!(
                parent
                    .detached_admission()
                    .map(agent_task_lifecycle::DetachedAdmission::handoff_label),
                Some("pending")
            );
            assert_eq!(
                parent.detached_admission(),
                Some(&agent_task_lifecycle::DetachedAdmission::PreSupervisor)
            );
            assert!(parent
                .detached_handoff()
                .unwrap()
                .launcher_id()
                .is_some_and(|id| !id.is_empty()));

            drop(first);
            let parent = agent_task_lifecycle::exact_record(cook_id)
                .expect("owner cleanup terminalizes parent");
            assert_eq!(
                parent.state(),
                homeboy_lifecycle_contract::RunExecutionState::Failed
            );
            assert_eq!(parent.detached_admission().unwrap().label(), "failed");
        });
    }

    #[test]
    fn a_pending_handoff_cook_id_resolves_to_its_lifecycle_parent() {
        crate::test_support::with_isolated_home(|_| {
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                "cook-pending",
            )
            .expect("persist handoff parent");

            let status = agent_task_lifecycle::reconcile_status("cook-pending")
                .expect("pending handoff status resolves");
            let logs =
                agent_task_lifecycle::logs("cook-pending").expect("pending handoff logs resolve");

            assert_eq!(status.run_id, "cook-pending");
            assert_eq!(
                status
                    .detached_admission()
                    .map(agent_task_lifecycle::DetachedAdmission::handoff_label),
                Some("pending")
            );
            assert_eq!(logs.run.as_str(), "cook-pending");
            assert_eq!(
                agent_task_lifecycle::cancel_run("cook-pending", None)
                    .expect("pending handoff cancel command resolves")
                    .run_id,
                "cook-pending"
            );
        });
    }

    #[test]
    fn cancelling_before_attempt_index_terminates_the_detached_child() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "cook-cancel-before-index";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("persist handoff parent");
            let child = Command::new("sh")
                .args(["-c", "sleep 30"])
                .spawn()
                .expect("spawn detached preparation fixture");
            agent_task_lifecycle::record_detached_cook_handoff_child_in_store(
                &test_lifecycle_store(),
                cook_id,
                child.id(),
                homeboy::core::process::process_start_identity(child.id())
                    .expect("inspect child")
                    .expect("capture child identity"),
            )
            .expect("persist detached child identity");

            let cancelled =
                agent_task_lifecycle::cancel_run(cook_id, None).expect("cancel pending handoff");
            assert_eq!(
                cancelled.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            assert!(
                cancelled
                    .terminal_evidence()
                    .detached_handoff_cancellation
                    .is_some(),
                "cancellation must record detached child termination"
            );
            assert!(
                matches!(
                    homeboy::core::process::process_identity_state(child.id(), None),
                    homeboy::core::process::ProcessIdentityState::Dead
                ),
                "cancelled child must be dead"
            );
        });
    }

    #[test]
    fn cancellation_during_pre_materialization_signals_the_supervised_child() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "cook-cancel-during-pre-materialization";
            let mut admission =
                DetachedCookAdmission::establish(cook_id).expect("claim handoff parent");
            let mut child = Command::new("sh")
                .args(["-c", "sleep 30"])
                .spawn()
                .expect("spawn pre-materialization child");
            let identity = homeboy::core::process::process_start_identity(child.id())
                .expect("inspect child")
                .expect("capture child identity");
            agent_task_lifecycle::record_claimed_detached_cook_handoff_supervision_in_store(
                &admission.store,
                cook_id,
                &admission.launcher_id,
                child.id(),
                identity,
                "supervisor-pre-materialization",
            )
            .expect("persist child and supervisor before guard release");

            let cancelled = agent_task_lifecycle::cancel_run(cook_id, None)
                .expect("cancel pending supervised handoff");
            assert_eq!(
                cancelled.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            assert_eq!(
                cancelled
                    .detached_handoff()
                    .unwrap()
                    .supervisor_job_id
                    .as_deref(),
                Some("supervisor-pre-materialization")
            );
            assert!(
                cancelled
                    .terminal_evidence()
                    .detached_handoff_cancellation
                    .is_some(),
                "cancellation must use the durable child identity"
            );
            let _ = child.wait();
            assert!(
                matches!(
                    homeboy::core::process::process_identity_state(child.id(), None),
                    homeboy::core::process::ProcessIdentityState::Dead
                ),
                "cancelled child must be dead"
            );
            admission.release();
        });
    }

    #[test]
    fn an_explicit_cook_id_cannot_overwrite_a_non_handoff_run() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "existing-non-handoff-run";
            let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
                "unrelated-run",
                Vec::new(),
            );
            agent_task_lifecycle::submit_plan(&plan, Some(cook_id)).expect("persist unrelated run");

            assert!(
                agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                    &test_lifecycle_store(),
                    cook_id
                )
                .is_err()
            );
            let record = agent_task_lifecycle::exact_record(cook_id)
                .expect("unrelated run remains readable");
            assert!(
                record.detached_handoff().is_none(),
                "collision must not overwrite unrelated metadata"
            );
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn step_binding_survives_handoff_materialization() {
        use agent_task_lifecycle::{
            claim_detached_cook_handoff_parent_in_store,
            record_claimed_detached_cook_handoff_supervision_in_store,
            record_cook_attempt_in_store, submit_plan, AgentTaskTransition, DetachedAdmission,
            DetachedFailureBoundary,
        };

        crate::test_support::with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let (pid, identity) = own_process_identity().expect("process identity");
            let job = "launcher-step";
            let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new("attempt", vec![]);
            for (cook_id, owner, phase, expected) in [
                ("supervising", job, "supervising", true),
                ("materialized-by-this-job", job, "materialized", true),
                (
                    "materialized-by-another-job",
                    "other-step",
                    "materialized",
                    false,
                ),
                ("failed", job, "failed", false),
            ] {
                claim_detached_cook_handoff_parent_in_store(&store, cook_id, "launcher")
                    .expect("claim handoff");
                record_claimed_detached_cook_handoff_supervision_in_store(
                    &store,
                    cook_id,
                    "launcher",
                    pid,
                    identity.clone(),
                    owner,
                )
                .expect("bind handoff");
                let attempt_id = format!("{cook_id}-attempt-1");
                if phase != "supervising" {
                    // Use a different execution supervisor in the failed row so only
                    // the handoff identifies the attempt as belonging to the launcher.
                    let _supervisor = (phase == "failed").then(|| {
                        homeboy::core::test_support::EnvVarGuard::set(
                            LOCAL_COOK_SUPERVISOR_JOB_ID_ENV,
                            "execution-step",
                        )
                    });
                    submit_plan(&plan, Some(&attempt_id)).expect("persist attempt");
                    record_cook_attempt_in_store(&store, cook_id, 1, &attempt_id)
                        .expect("materialize handoff");
                }
                if phase == "failed" {
                    // Model a missing Cook alias after publication, the step-exit
                    // failure path that preserves the published attempt on the handoff.
                    let observation = store.open_observation_initialized().unwrap();
                    let mut projection = observation
                        .control_plane_resource_projection_exact("agent_task_run", &attempt_id)
                        .unwrap()
                        .unwrap();
                    projection.aliases.retain(|alias| alias != cook_id);
                    observation
                        .upsert_control_plane_resource_projection(&projection)
                        .unwrap();
                    let parent = store.read_record_bounded(cook_id).unwrap();
                    let mut handoff = parent.detached_handoff().unwrap().clone();
                    handoff.admission = DetachedAdmission::Failed {
                        reason: "missing Cook index".into(),
                        boundary: DetachedFailureBoundary::MissingCookIndex,
                    };
                    store
                        .transition(
                            cook_id,
                            parent.revision,
                            AgentTaskTransition::EndDetachedHandoff {
                                handoff,
                                failure: None,
                            },
                        )
                        .expect("fail redirected handoff");
                    assert_eq!(
                        durable_run_id_for_cook(cook_id, Some(job)),
                        Some(attempt_id)
                    );
                }
                let parent = store.read_record_bounded(cook_id).expect("read handoff");
                let handoff = parent.detached_handoff().expect("handoff metadata");
                assert_eq!(handoff.admission.label(), phase, "{cook_id}");
                assert_eq!(
                    handoff.supervisor_job_id.as_deref(),
                    Some(owner),
                    "{cook_id}"
                );
                assert_eq!(
                    step_bound_handoff(&store, cook_id, job),
                    expected,
                    "{cook_id}"
                );
            }
        });
    }

    #[test]
    fn materialization_lock_first_makes_exit_failure_a_non_panicking_no_op() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "cook-materialized-parent-preserved";
            let attempt_id = "cook-materialized-parent-preserved-attempt-1";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("persist pending handoff parent");
            let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
                "materialized-parent-preserved-attempt",
                Vec::new(),
            );
            agent_task_lifecycle::submit_plan(&plan, Some(attempt_id))
                .expect("persist executable attempt");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                attempt_id,
            )
            .expect("publish durable Cook attempt ownership");

            agent_task_lifecycle::fail_detached_cook_handoff_parent_in_store(
                &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .expect("lifecycle store"),
                cook_id,
                "stale detached child exit observation",
            )
            .expect("protected materialized parent makes exit failure a no-op");

            let parent = agent_task_lifecycle::exact_record(cook_id)
                .expect("read materialized handoff parent");
            assert_eq!(
                parent.detached_admission(),
                Some(&agent_task_lifecycle::DetachedAdmission::Materialized)
            );
            assert_eq!(
                parent.detached_handoff().unwrap().attempt_run_id.as_deref(),
                Some(attempt_id)
            );
            assert_ne!(
                parent
                    .detached_admission()
                    .and_then(agent_task_lifecycle::DetachedAdmission::reason),
                Some("stale detached child exit observation")
            );
        });
    }

    #[test]
    fn exit_after_attempt_record_preserves_materialization_handoff() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "cook-exit-after-attempt-record";
            let attempt_id = "cook-exit-after-attempt-record-attempt-1";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("persist pending handoff parent");
            agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
                &test_lifecycle_store(),
                cook_id,
                attempt_id,
            )
            .expect("reserve materializing attempt identity");
            let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
                "exit-after-attempt-record",
                Vec::new(),
            );
            agent_task_lifecycle::submit_plan(&plan, Some(attempt_id))
                .expect("persist attempt before ownership arbitration");

            agent_task_lifecycle::fail_detached_cook_handoff_parent_in_store(
                &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .expect("lifecycle store"),
                cook_id,
                "detached Cook exited before materializing its first attempt",
            )
            .expect("durable attempt protects the handoff arbitration");

            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                attempt_id,
            )
            .expect("durable attempt publishes Cook ownership after child exit");
            let parent = agent_task_lifecycle::exact_record(cook_id)
                .expect("read redirected handoff parent");
            // A recorded handoff is not a successful Cook outcome (#19398).
            assert_eq!(
                parent.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            assert_eq!(
                parent.detached_admission(),
                Some(&agent_task_lifecycle::DetachedAdmission::Materialized)
            );
            assert!(
                agent_task_lifecycle::cook_index_exists_in_store(
                    &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                        .expect("lifecycle store"),
                    cook_id
                )
                .expect("materialization published the Cook index"),
                "the queued attempt remains continuable through its Cook alias"
            );
        });
    }

    #[test]
    fn detached_retry_after_first_handoff_does_not_rereserve_the_parent() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "cook-retry-after-handoff";
            let first_attempt = "cook-retry-after-handoff-attempt-1";
            let retry_attempt = "cook-retry-after-handoff-attempt-2";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("persist pending handoff parent");
            agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
                &test_lifecycle_store(),
                cook_id,
                first_attempt,
            )
            .expect("reserve first materialization");
            let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
                "first-handoff-attempt",
                Vec::new(),
            );
            agent_task_lifecycle::submit_plan(&plan, Some(first_attempt))
                .expect("persist first attempt");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                first_attempt,
            )
            .expect("redirect parent to first attempt");

            agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
                &test_lifecycle_store(),
                cook_id,
                retry_attempt,
            )
            .expect("a later detached retry bypasses the completed first-handoff reservation");
            agent_task_lifecycle::submit_plan(&plan, Some(retry_attempt))
                .expect("persist detached retry");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                2,
                retry_attempt,
            )
            .expect("redirected first handoff accepts later retry registration");
        });
    }

    #[test]
    fn cancellation_lock_first_blocks_later_attempt_materialization() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "cook-cancel-before-materialization";
            let attempt_id = "cook-cancel-before-materialization-attempt-1";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("persist pending handoff parent");
            let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
                "cancel-before-materialization-attempt",
                Vec::new(),
            );
            agent_task_lifecycle::submit_plan(&plan, Some(attempt_id))
                .expect("persist attempt before ownership arbitration");

            let cancelled = agent_task_lifecycle::cancel_run(cook_id, None)
                .expect("cancellation wins the handoff arbitration");
            assert_eq!(
                cancelled.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );

            assert!(
                agent_task_lifecycle::record_cook_attempt_in_store(
                    &test_lifecycle_store(),
                    cook_id,
                    1,
                    attempt_id
                )
                .is_err(),
                "a cancelled parent must prevent attempt and index publication"
            );
            let parent = agent_task_lifecycle::exact_record(cook_id)
                .expect("read cancellation-winning handoff parent");
            assert_eq!(
                parent.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            assert!(
                !agent_task_lifecycle::cook_index_exists_in_store(
                    &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                        .expect("lifecycle store"),
                    cook_id
                )
                .expect("cancel winner left no Cook index"),
                "a cancelled placeholder cannot resurrect a Cook alias"
            );
        });
    }

    #[test]
    fn materialization_lock_first_remains_cancel_resolvable() {
        crate::test_support::with_isolated_home(|_| {
            let cook_id = "cook-materialized-before-cancel";
            let attempt_id = "cook-materialized-before-cancel-attempt-1";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("persist pending handoff parent");
            let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
                "materialized-before-cancel-attempt",
                Vec::new(),
            );
            agent_task_lifecycle::submit_plan(&plan, Some(attempt_id))
                .expect("persist executable attempt");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                attempt_id,
            )
            .expect("materialization wins the handoff arbitration");

            let cancelled = agent_task_lifecycle::cancel_run(cook_id, None)
                .expect("Cook alias resolves to its materialized attempt");
            assert_eq!(cancelled.run_id, attempt_id);
            assert_eq!(
                cancelled.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            assert_eq!(
                agent_task_lifecycle::exact_record(attempt_id)
                    .expect("read materialized cancelled attempt")
                    .state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
        });
    }

    #[test]
    fn stdin_prompt_is_captured_verbatim_for_the_cook_step() {
        homeboy::core::test_support::with_isolated_home(|_| {
            let mut child = args(&["agent-task", "cook", "--prompt", "-"]);
            let piped = "fix `$THING`\n\nwith a trailing newline\n";

            materialize_stdin_prompt_content(&mut child, "cook-stdin", piped)
                .expect("materialize stdin prompt");

            let path = child
                .last()
                .and_then(|arg| arg.strip_prefix('@'))
                .expect("prompt rewritten to a file reference");
            assert_eq!(std::fs::read_to_string(path).expect("prompt file"), piped);

            let mut attached = args(&["agent-task", "cook", "--prompt=-", "--no-finalize"]);
            materialize_stdin_prompt_content(&mut attached, "cook-attached-prompt", "piped")
                .expect("materialize attached stdin prompt");
            assert!(attached[2].starts_with("--prompt=@"), "{attached:?}");

            let mut file_prompt = args(&["agent-task", "cook", "--prompt", "@task.md"]);
            materialize_stdin_prompt_content(&mut file_prompt, "cook-file-prompt", "unused")
                .expect("inspect prompt");
            assert_eq!(file_prompt.last().map(String::as_str), Some("@task.md"));
        });
    }

    #[test]
    fn launch_steps_run_this_runtime_with_a_pinned_cook_id_and_linked_run() {
        let child = detached_cook_child_args(
            &args(&[
                "homeboy",
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--run-id=cook-step",
                "--prompt",
                "fix it",
            ]),
            "cook-step",
            true,
        );
        let request = agent_task_service::cook_launch_step_request(
            "cook-step",
            "launcher-a",
            Path::new("/opt/homeboy/bin/homeboy"),
            child.clone(),
            Path::new("/work"),
            homeboy::core::env_materialization_plan::EnvMaterializationPlan::default(),
        );
        assert_eq!(request.args, child);
        assert_eq!(request.args.first().map(String::as_str), Some("--wait"));
        assert!(request
            .args
            .windows(2)
            .any(|pair| pair == ["--cook-id", "cook-step"]));
        assert!(!request.args.iter().any(|arg| arg.starts_with("--run-id")));
        assert_eq!(request.linked_durable_run_id.as_deref(), Some("cook-step"));
        let submission = request.submission().expect("valid step submission");
        assert_eq!(submission["type"], step_job::STEP_JOB_TYPE);
        assert_eq!(
            submission["idempotency_key"],
            "agent-task-cook-launch:cook-step:launcher-a"
        );
    }
}
