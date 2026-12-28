//! Runs one admitted runner execution on the daemon's capacity-queued worker:
//! stamp the child's identity, spawn it under a heartbeat-only stall watchdog,
//! and turn its output into the job's durable result.

use super::*;
use crate::runner_execution_envelope::PathMaterializationPlan;
use crate::source_snapshot::SourceSnapshot;

use super::runner_exec_liveness::{self, ExecLiveness, HEARTBEAT_ONLY_STALL_POLL};

/// Everything the worker needs, resolved at admission. The workspace owner
/// lease travels with the claim store it was registered through.
pub(super) struct RunnerExecWork {
    pub(super) plan: runner_exec_driver::PreparedDaemonExec,
    pub(super) controller_run_id: Option<String>,
    pub(super) controller_attempt_id: Option<String>,
    pub(super) accepted_handoff_id: Option<String>,
    pub(super) workspace_owner: Option<PendingOwnerRegistration>,
    pub(super) job_store: JobStore,
    pub(super) telemetry: Option<homeboy_lab_contract::LabHostTelemetryRequest>,
    pub(super) baseline: Option<patch_capture::BaselineCapture>,
    pub(super) source_snapshot: Option<SourceSnapshot>,
    pub(super) path_materialization_plan: Option<PathMaterializationPlan>,
}

impl RunnerExecWork {
    pub(super) fn run(self, job: crate::api_jobs::JobHandle) -> Result<serde_json::Value> {
        let Self {
            mut plan,
            controller_run_id,
            controller_attempt_id,
            accepted_handoff_id,
            workspace_owner,
            job_store,
            telemetry,
            baseline,
            source_snapshot,
            path_materialization_plan,
        } = self;
        if let Some(limit) = plan.concurrency_limit {
            plan.env.insert(
                "HOMEBOY_LAB_CONCURRENCY_LIMIT".to_string(),
                limit.to_string(),
            );
        }
        if let Some((claim_store, lease)) = &workspace_owner {
            if !claim_store.validate_owner(lease, workspace_claim_now_ms())? {
                return Err(Error::validation_invalid_argument(
                    "workspace_owner_lease",
                    "direct workspace owner lease is no longer live before process spawn",
                    Some(job.job_id().to_string()),
                    None,
                ));
            }
        }
        job.progress(json!({ "phase": "local_child_reservation_lookup_started" }))?;
        let reservation_id = match job.local_child_reservation_id() {
            Ok(reservation_id) => reservation_id,
            Err(error) => {
                let _ = job.progress(json!({
                    "phase": "local_child_reservation_lookup_failed",
                    "error": error.to_string(),
                }));
                return Err(error);
            }
        };
        let execution_context = crate::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon_with_dispatch_metadata(
            controller_run_id.as_deref(),
            controller_attempt_id.as_deref(),
            accepted_handoff_id.as_deref(),
            &plan.runner_id,
            &job.job_id().to_string(),
            plan.command.first().map(String::as_str).unwrap_or_default(),
            &reservation_id,
        )?;
        let execution_context_evidence = execution_context.evidence_record()?;
        // Durable progress makes the same receipt resolvable after a
        // controller restart without consulting process environment.
        job.progress(json!({
            "phase": "runner_job_execution_context_verified",
            "execution_context": execution_context_evidence,
        }))?;
        plan.env.insert(
            crate::runner_job_execution_context::RUNNER_CHILD_RESERVATION_ENV.to_string(),
            reservation_id,
        );
        // Runner-local supervisors need the durable job identity to
        // attach their child-service ledger to this daemon owner.
        plan.env.insert(
            crate::runner_job_execution_context::RUNNER_JOB_ID_ENV.to_string(),
            job.job_id().to_string(),
        );
        plan.env.insert(
            crate::runner_job_execution_context::RUNNER_JOB_EXECUTION_CONTEXT_ID_ENV.to_string(),
            execution_context.id().to_string(),
        );
        // The child authenticates against this daemon's store, whose
        // format is build-specific. Stamp the build so a skewed child
        // refuses with a named cause instead of "job not found".
        plan.env.insert(
            crate::runner_job_execution_context::DAEMON_CHILD_BUILD_IDENTITY_ENV.to_string(),
            crate::build_identity::current().display,
        );
        let liveness = Arc::new(Mutex::new(ExecLiveness::new(Instant::now())));
        let cancellation_requested = Arc::new(AtomicBool::new(false));
        // The heartbeat inherits the registration's authority rather
        // than resolving its own on the renewal thread.
        let _workspace_owner_renewer = workspace_owner.map(|(claim_store, lease)| {
            DirectWorkspaceOwnerRenewer::start(
                job.job_id(),
                lease,
                job_store.clone(),
                claim_store,
                Arc::clone(&cancellation_requested),
            )
        });
        let stall_evidence = Arc::new(Mutex::new(None));
        let progress_job = job.clone();
        let progress_liveness = Arc::clone(&liveness);
        let progress_sink = Arc::new(move |mut data: serde_json::Value| {
            if let Some(fields) = data.as_object_mut() {
                fields.remove(homeboy_lab_contract::LAB_HOST_TELEMETRY_KEY);
            }
            // Select a stall before accepting progress so a late wrapper
            // heartbeat cannot race a selected cancellation back to life.
            if !progress_liveness
                .lock()
                .expect("runner exec liveness lock")
                .observe(&data, Instant::now())
            {
                return Err(Error::internal_unexpected(
                    "runner exec progress arrived after heartbeat-only stall cancellation",
                ));
            }
            progress_job.progress(data).map(|_| ())
        });
        let resource_registration = Arc::new(runner_consumers::JobRegistration(job.job_id()));
        let started_registration = Arc::clone(&resource_registration);
        let command_name = plan
            .command
            .first()
            .and_then(|command| Path::new(command).file_name())
            .map(|name| {
                name.to_string_lossy()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(96)
                    .collect::<String>()
            })
            .unwrap_or_else(|| "runner job".to_string());
        let started_job = job.clone();
        let started_liveness = Arc::clone(&liveness);
        let child_identity = Arc::new(Mutex::new(None));
        let started_identity = Arc::clone(&child_identity);
        let child_started = Arc::new(move |identity: runner_exec_driver::RunnerChildIdentity| {
            *started_identity.lock().expect("runner child identity lock") = Some(identity.clone());
            let pid = identity.pid;
            let process_group_id = identity.process_group_id;
            let discriminator = match &identity.start_identity {
                Some(identity) => identity.clone().into(),
                None if cfg!(any(target_os = "linux", target_os = "macos")) => {
                    return Err(Error::internal_unexpected(
                        "runner child process start identity was not captured at spawn",
                    ))
                }
                None => crate::api_jobs::LocalChildStartDiscriminator::Unsupported {
                    evidence: "process start identity is unsupported on this platform".to_string(),
                },
            };
            started_liveness
                .lock()
                .expect("runner exec liveness lock")
                .record_child(pid, process_group_id, format!("{discriminator:?}"));
            started_job.start_with_reserved_child_identity(pid, process_group_id, discriminator)?;
            started_registration.started(identity, command_name.clone());
            Ok(())
        });
        let cancel_job = job.clone();
        let watchdog_liveness = Arc::clone(&liveness);
        let watchdog_cancellation = Arc::clone(&cancellation_requested);
        let watchdog_evidence = Arc::clone(&stall_evidence);
        let watchdog_job = job.clone();
        let stall_timeout = plan.heartbeat_only_stall.timeout();
        let (watchdog_stop, watchdog_stopped) = mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            let _cpu = crate::daemon::self_report::ThreadGroup::Jobs.enter();
            while watchdog_stopped
                .recv_timeout(HEARTBEAT_ONLY_STALL_POLL)
                .is_err()
            {
                let Some(timeout) = stall_timeout else {
                    return;
                };
                let evidence = {
                    let mut liveness = watchdog_liveness.lock().expect("runner exec liveness lock");
                    liveness.stall_evidence(timeout)
                };
                if let Some(evidence) = evidence {
                    // Latch before requesting cancellation. The worker
                    // remains active until its process tree confirms reap.
                    watchdog_cancellation.store(true, Ordering::SeqCst);
                    *watchdog_evidence
                        .lock()
                        .expect("runner exec stall evidence lock") = Some(evidence.clone());
                    runner_exec_liveness::cancellation_requested(&watchdog_job, &evidence);
                    return;
                }
            }
        });
        // Held until the outcome is captured; a restarted daemon re-adopts
        // a child whose custody was released by its daemon's death.
        let custody = runner_exec_job::RunnerExecCustody::acquire(job.job_id())?;
        plan.output_dir = Some(custody.dir().to_path_buf());
        job.progress(json!({ "phase": "local_child_driver_execution_started" }))?;
        job.progress(json!({ "phase": "local_child_command_spawn_attempted" }))?;
        let driver_cancellation = Arc::clone(&cancellation_requested);
        // Timed in memory: the submitter already owns this execution's
        // one run, and the controller links the published spans to it.
        let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::with_version(env!(
            "CARGO_PKG_VERSION"
        ));
        let telemetry = telemetry.map(|request| {
            super::runner_exec_telemetry::Capture::start(request, &plan.cwd, custody.dir())
        });
        let execute_started = std::time::Instant::now();
        let process_output = runner_exec_driver::execute_exec(
            &plan,
            &execution_context,
            Box::new(move || {
                driver_cancellation.load(Ordering::SeqCst)
                    || super::replacement_stop::cancellation_actionable(&cancel_job)
            }),
            Some(progress_sink),
            true,
            Some(child_started),
        );
        let command_elapsed = execute_started.elapsed();
        if process_output
            .as_ref()
            .is_ok_and(|output| output.exit_code == 0)
        {
            timer.record_ok("stage.lab.observe.runner.execute", command_elapsed);
        } else {
            timer.record_failed("stage.lab.observe.runner.execute", command_elapsed);
        }
        let mut report = timer.into_report();
        report.spans[0].usage = process_output
            .as_ref()
            .ok()
            .and_then(|output| output.metrics.as_ref())
            .and_then(|metrics| metrics.get("usage"))
            .and_then(|usage| serde_json::from_value(usage.clone()).ok());
        if let Some(usage) = &mut report.spans[0].usage {
            usage.runner_job_id = Some(job.job_id().to_string());
        }
        if let Err(error) = job.progress(json!({ "phase_spans": report })) {
            crate::log_status!("observe", "runner timing publication failed: {}", error);
        }
        let _ = watchdog_stop.send(());
        let _ = watchdog.join();
        let telemetry = telemetry.map(|capture| {
            let elapsed = command_elapsed.as_millis();
            let identity = child_identity
                .lock()
                .expect("runner child identity lock")
                .clone();
            capture.finish(
                identity,
                plan.command.first().map(String::as_str),
                elapsed,
                process_output
                    .as_ref()
                    .ok()
                    .and_then(|output| output.metrics.as_ref()),
            )
        });
        if let Some(evidence) = &telemetry {
            if let Err(error) =
                job.progress(json!({ (homeboy_lab_contract::LAB_HOST_TELEMETRY_KEY): evidence }))
            {
                crate::log_status!("observe", "Lab telemetry publication failed: {}", error);
            }
        }
        let process_output = match process_output {
            Ok(output) => output,
            Err(mut error) if cancellation_requested.load(Ordering::SeqCst) => {
                let evidence = stall_evidence
                    .lock()
                    .expect("runner exec stall evidence lock")
                    .clone();
                runner_exec_liveness::reap_unconfirmed(&job, &json!(evidence), &error);
                error.details["retain_active"] = serde_json::Value::Bool(true);
                custody.abandon();
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let stdout = process_output.stdout.clone();
        let stderr = process_output.stderr.clone();
        let exit_code = process_output.exit_code;
        let metrics = process_output.metrics.clone();
        let capture = process_output.capture.clone();
        let extension_env_provenance = process_output.extension_env_provenance.clone();
        let diagnostic_hints = process_output.diagnostic_hints.clone();
        if cancellation_requested.load(Ordering::SeqCst) {
            let evidence = stall_evidence
                .lock()
                .expect("runner exec stall evidence lock")
                .clone();
            runner_exec_liveness::reap_confirmed(&job, &json!(evidence), exit_code)?;
            job_store.cancel(
                job.job_id(),
                runner_exec_liveness::heartbeat_only_stall_reason(
                    stall_timeout.expect("stall selected"),
                ),
            )?;
        }
        let mut result = json!({
            "runner_id": plan.runner_id,
            "cwd": plan.cwd,
            "command": plan.command,
            "exit_code": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "source_snapshot": source_snapshot,
            "path_materialization_plan": path_materialization_plan,
            "metrics": metrics,
            "capture": capture,
        });
        if let Some(evidence) = telemetry {
            result[homeboy_lab_contract::LAB_HOST_TELEMETRY_KEY] = evidence;
        }
        if job.is_cancelled() {
            let _ = job.progress(json!({
                "phase": "cancelled",
                "exit_code": exit_code,
                "metrics": metrics,
            }));
            result["status"] = json!(JobStatus::Cancelled);
            return Ok(result);
        }
        if !stdout.is_empty() {
            job.stdout(stdout.clone())?;
        }
        if !stderr.is_empty() {
            job.stderr(stderr.clone())?;
        }
        job.progress(json!({
            "phase": "finished",
            "exit_code": exit_code,
            "metrics": metrics,
        }))?;
        let patch = baseline
            .map(|baseline| {
                capture_patch_report(
                    job.job_id(),
                    &plan.runner_id,
                    &plan.cwd,
                    &plan.command,
                    source_snapshot.as_ref(),
                    &baseline,
                    exit_code,
                )
            })
            .transpose()?;
        result["patch"] = json!(patch);
        result["extension_env_providers"] = json!(extension_env_provenance);
        if !diagnostic_hints.is_empty() {
            result["diagnostic_hints"] = json!(diagnostic_hints);
        }
        if exit_code != 0 {
            job.result(result.clone())?;
            let message = metrics
                .as_ref()
                .and_then(homeboy_runner_contract::find_resource_guard_stop)
                .map(|stop| stop.violation.operator_message())
                .unwrap_or_else(|| "Remote command failed".to_string());
            return Err(Error::remote_command_failed_with_details(
                message,
                RemoteCommandFailedDetails {
                    command: plan.command.join(" "),
                    exit_code,
                    stdout,
                    stderr,
                    target: TargetDetails {
                        project_id: None,
                        server_id: Some(plan.runner_id.clone()),
                        host: None,
                    },
                },
            ));
        }

        Ok(result)
    }
}
