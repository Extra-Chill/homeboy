use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use serde_json::{json, Value};

use crate::agent_task_lifecycle_event::agent_task_run_plan_lifecycle_event_from_workload_result;
use homeboy_core::api_jobs::{Job, JobEvent, JobEventKind, JobStatus, RunnerJobLifecycleMetadata};
use homeboy_core::daemon::{DirectDaemonExecSubmitRequest, WorkspaceOwnerRegisterRequest};
use homeboy_core::engine::command::CommandCaptureMetadata;
use homeboy_core::error::{Error, ErrorCode, Result};
use homeboy_core::lab_contract::{run_location_index_path, JobArtifactMetadata, LabRunnerWorkload};
use homeboy_core::redaction::redact_argv;
use homeboy_core::source_snapshot::SourceSnapshot;
use homeboy_runner_contract::{
    RunnerApiOperationFailureCode, RunnerApiSubmitRequest, RunnerApiWatchResponse,
    RunnerApiWatchTerminalOutcome, WorkspaceIdentity, WorkspaceOwnerLease,
    RUNNER_API_SUBMIT_REQUEST_SCHEMA, RUNNER_API_V1, WORKSPACE_CLAIM_PROTOCOL_VERSION,
    WORKSPACE_OWNER_LEASE_CAPABILITY,
};

use super::super::capabilities::{validate_runner_capability_preflight, RunnerCapabilitySnapshot};
use super::super::daemon_http_get::daemon_get;
use super::super::evidence::{local_job_run_id, runner_exec_run_label};
use super::super::evidence::{mirror_daemon_evidence, terminalize_mirrored_daemon_job};
use super::super::resource_metrics::RunnerResourceMetrics;
use super::super::{Runner, RunnerCapabilityPreflight, RunnerJob, RunnerKind};

#[allow(unused_imports)]
use super::*;

#[allow(clippy::too_many_arguments)]
static CLIENT_INTERRUPT: std::sync::OnceLock<Arc<std::sync::atomic::AtomicBool>> =
    std::sync::OnceLock::new();

/// Make SIGINT/SIGTERM to this process cancel the attached runner jobs it is
/// waiting on. Signal handling is process-wide and latches, so only a process
/// whose entry point *is* an attached `runner exec` may opt in. Execs nested in
/// a daemon-owned step, such as Cook's Lab dependency hydration, never do: their
/// owner is the step, and the job's attached lease already cancels it if that
/// process dies.
pub fn cancel_attached_execs_on_interrupt() -> Result<()> {
    if CLIENT_INTERRUPT.get().is_some() {
        return Ok(());
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    homeboy_core::process::install_shutdown_handler(stop.clone(), "runner exec")?;
    homeboy_core::process::install_terminate_handler(stop.clone())?;
    let _ = CLIENT_INTERRUPT.set(stop);
    Ok(())
}

pub(super) fn exec_via_daemon(
    runner: &Runner,
    local_url: &str,
    accepted_session: Option<RunnerSession>,
    cwd: String,
    project_id: Option<String>,
    command: Vec<String>,
    env: HashMap<String, String>,
    secret_env_plan: homeboy_core::secret_env_plan::SecretEnvPlan,
    capture_patch: bool,
    source_snapshot_override: Option<SourceSnapshot>,
    path_materialization_plan: Option<PathMaterializationPlan>,
    require_paths: Vec<String>,
    extension_env_providers: Vec<String>,
    lab_runner_workload: Option<LabRunnerWorkload>,
    run_id: Option<String>,
    run_id_owns_generic_exec: bool,
    detach_after_handoff: bool,
    mirror_evidence: bool,
    print_handoff_output: bool,
    setup_step: Option<&str>,
    accepted_daemon_identity: Option<String>,
    allow_concurrent: bool,
    cpus: Option<u64>,
    cpu_limit: Option<u64>,
    job_kind: Option<&str>,
) -> Result<(RunnerExecOutput, i32)> {
    let stop = match CLIENT_INTERRUPT.get() {
        Some(stop) if !detach_after_handoff => stop.clone(),
        _ => Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let run_id_owns_generic_exec = run_id_owns_generic_exec || run_id.is_none();
    let run_id = Some(run_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()));
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| Error::internal_unexpected(format!("build daemon HTTP client: {err}")))?;
    let source_snapshot = source_snapshot_override.unwrap_or_else(|| {
        homeboy_core::source_snapshot::existing_remote(
            &runner.id,
            &cwd,
            runner.workspace_root.as_deref(),
        )
    });
    let lifecycle = RunnerJobLifecycleMetadata {
        source: Some("runner-daemon".to_string()),
        kind: Some(
            job_kind
                .or_else(|| {
                    lab_runner_workload
                        .as_ref()
                        .map(|workload| workload.kind.command_label.as_str())
                })
                .unwrap_or("runner.exec")
                .to_string(),
        ),
        durable_run_id: run_id.clone(),
        setup_step: setup_step.map(str::to_string),
        ..Default::default()
    };
    let workspace_owner_request = if run_id_owns_generic_exec {
        None
    } else {
        run_id
            .as_deref()
            .map(homeboy_agents::agent_task_lifecycle::workspace_owner_registration_if_present)
            .transpose()?
            .flatten()
    };
    if workspace_owner_request.is_some() {
        require_daemon_workspace_owner_lease_v2(&client, local_url)?;
    }
    let submission_key = run_id
        .clone()
        .unwrap_or_else(|| format!("direct-daemon:v1:{}:{}", runner.id, uuid::Uuid::new_v4()));
    let telemetry = lab_telemetry_request(runner, accepted_session.as_ref(), &env);
    if telemetry.is_some() {
        require_lab_telemetry(local_url, &runner.id)?;
    }
    let secret_env_names = secret_env_plan.secret_env_names();
    let envelope = runner_api_execution_envelope(RunnerApiExecutionInput {
        cpus,
        runner_id: runner.id.clone(),
        project_id,
        command: command.clone(),
        cwd: cwd.clone(),
        env: env.clone(),
        secret_env_names: secret_env_names.clone(),
        secret_env_plan: Some(secret_env_plan),
        capture_patch,
        source_snapshot: source_snapshot.clone(),
        path_materialization_plan: path_materialization_plan.clone(),
        require_paths: require_paths.clone(),
        extension_env_providers: extension_env_providers.clone(),
        workload: lab_runner_workload.clone(),
        lifecycle,
        metadata: {
            let mut metadata =
                runner_exec_request_metadata(run_id.as_deref(), "daemon", &runner.id);
            if let Some(telemetry) = &telemetry {
                metadata[homeboy_lab_contract::LAB_HOST_TELEMETRY_KEY] = json!(telemetry);
            }
            if let Some(limit) = cpu_limit {
                metadata["cpu_limit"] = json!(limit);
            }
            metadata["admission_no_wait"] = json!(super::queue_wait::no_wait());
            metadata["attached_exec"] = json!(run_id_owns_generic_exec && !detach_after_handoff);
            metadata["guard_duplicate_exec"] = json!(run_id_owns_generic_exec && !allow_concurrent);
            if !detach_after_handoff {
                // This call waits on the job below, so it owns the job's
                // queued-owner heartbeat from the moment it is accepted.
                metadata[homeboy_core::api_jobs::QUEUED_OWNER_HEARTBEAT_METADATA] = json!(true);
            }
            metadata
        },
    })?;
    let submission = RunnerApiSubmitRequest {
        schema: RUNNER_API_SUBMIT_REQUEST_SCHEMA.to_string(),
        api_version: RUNNER_API_V1,
        submission_key,
        envelope,
        workspace_claim_binding: None,
        workspace_owner_lease: None,
    };
    let payload = serde_json::to_value(DirectDaemonExecSubmitRequest {
        submission,
        runner: Some(serde_json::to_value(runner).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize direct runner descriptor".to_string()),
            )
        })?),
        raw_exec: false,
        workspace_owner_request: workspace_owner_request.map(|(workspace, owner_id)| {
            WorkspaceOwnerRegisterRequest {
                workspace,
                owner_id,
                ttl_ms: homeboy_core::workspace_claim::MAX_WORKSPACE_CLAIM_TTL_MS,
            }
        }),
    })
    .map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize direct runner submission".to_string()),
        )
    })?;
    let mut submitted_endpoint = local_url.to_string();
    let response = submit_daemon_exec_with_session_recovery(
        local_url,
        accepted_session.as_ref(),
        |endpoint| {
            submitted_endpoint = endpoint.to_string();
            daemon_post_json_text(
                &client,
                endpoint,
                "/exec",
                &payload,
                DaemonPostOptions {
                    connection_close: true,
                    timeout: Some(DAEMON_EXEC_SUBMIT_TIMEOUT),
                },
            )
        },
        |accepted| {
            let endpoint = recovered_daemon_submission_endpoint(&runner.id, accepted)?;
            if telemetry.is_some() {
                require_lab_telemetry(&endpoint, &runner.id)?;
            }
            Ok(endpoint)
        },
    )
    .map_err(|err| {
        if err.code == ErrorCode::RunnerCapabilityMissing {
            err
        } else {
            daemon_exec_loopback_transport_error(&runner.id, err)
        }
    })?;
    let status_code = response.status_code;
    let response_body = response.body;
    let envelope: DaemonEnvelope = serde_json::from_str(&response_body).map_err(|err| {
        // A stale/restarting daemon can answer the tunnel with a non-JSON or
        // empty body. Surface a clear, actionable error instead of a bare parse
        // failure so the caller knows to reconnect (#3631, #3624).
        daemon_exec_stale_response_error(&runner.id, status_code, &err.to_string())
    })?;
    if status_code >= 400 || !envelope.success {
        return Err(daemon_exec_request_failed_error(
            &runner.id,
            status_code,
            &envelope,
        ));
    }

    let data = envelope
        .data
        .ok_or_else(|| Error::internal_unexpected("daemon exec returned no data"))?;
    let body = canonical_daemon_body(&data, "daemon exec response")?;
    let job_value = body
        .get("job")
        .ok_or_else(|| Error::internal_unexpected("daemon exec returned no job"))?;
    let job: Job = serde_json::from_value(job_value.clone()).map_err(|err| {
        Error::internal_json(err.to_string(), Some("parse daemon exec job".to_string()))
    })?;
    let owner_transport = JobOwnerTransport::new(accepted_session.as_ref());
    let owner_heartbeat = (!detach_after_handoff && !job.status.is_terminal())
        .then(|| ExecOwnerHeartbeat::start(&client, &submitted_endpoint, job.id.to_string()));
    // A newly accepted job is briefly Queued before its worker acquires
    // capacity. Do not mistake that publication window for an admission wait.
    if body["admission"]["pending_admission_reason"].is_string() {
        observe_exec_admission(&client, &submitted_endpoint, &body, &job)?;
    }
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let lease_store = run_id
        .as_deref()
        .map(|_| ObservationStore::open_initialized_in_roots(&roots))
        .transpose()?;
    let foreground_source_lease = std::cell::RefCell::new(None);
    let daemon_endpoint = std::cell::RefCell::new(submitted_endpoint);
    // The runner owns the job's event log; the controller keeps only a
    // cursor into it (#13881 step 2).
    let watch_follow = std::cell::RefCell::new(DaemonWatchFollow::default());
    return complete_submitted_runner_job(
        SubmittedRunnerJobFlow {
            runner,
            mode: RunnerTransport::Daemon,
            transport: "daemon",
            runner_job_transport: "daemon",
            timeout_label: "runner daemon job",
            cwd: cwd.clone(),
            command: command.clone(),
            redaction_env: &env,
            secret_env_names: &secret_env_names,
            source_snapshot: source_snapshot.clone(),
            path_materialization_plan: path_materialization_plan.clone(),
            require_paths: require_paths.clone(),
            lab_runner_workload: lab_runner_workload.clone(),
            run_id: run_id.clone(),
            run_id_owns_generic_exec,
            detach_after_handoff,
            mirror_evidence,
            print_handoff_output,
            daemon_identity: accepted_daemon_identity.as_deref(),
        },
        job,
        |job| {
            if let Some(run_id) = run_id.as_deref() {
                let token = uuid::Uuid::new_v4().to_string();
                let store = lease_store
                    .as_ref()
                    .expect("lease store is opened whenever run_id is present");
                let runner_job_id = job.id.to_string();
                let claimed = if run_id_owns_generic_exec {
                    store.bind_and_claim_running_runner_exec_source(
                        run_id,
                        "foreground-runner-exec",
                        &token,
                        &runner_job_id,
                    )?
                } else {
                    store.claim_running_runner_exec_recovery_source(
                        run_id,
                        "foreground-runner-exec",
                        &token,
                        &runner_job_id,
                    )?
                };
                if !claimed {
                    return Err(runner_exec_source_claim_error(
                        store,
                        run_id,
                        &runner_job_id,
                    )?);
                }
                *foreground_source_lease.borrow_mut() = Some((run_id.to_string(), token));
            }
            Ok(())
        },
        |current| {
            if let Some((run_id, token)) = foreground_source_lease.borrow().as_ref() {
                lease_store
                    .as_ref()
                    .expect("lease store is opened whenever a lease is held")
                    .renew_running_runner_exec_source_lease(run_id, token)?;
            }
            let job_id = current.id.to_string();
            if stop.load(std::sync::atomic::Ordering::SeqCst) {
                let response = daemon_post_json_text(
                    &client,
                    &daemon_endpoint.borrow(),
                    &format!("/jobs/{job_id}/cancel"),
                    &json!({"reason": "attached exec client interrupted"}),
                    DaemonPostOptions {
                        connection_close: true,
                        timeout: Some(Duration::from_secs(3)),
                    },
                )?;
                if response.status_code >= 400 {
                    return Err(Error::internal_unexpected(
                        "runner exec cancellation was not acknowledged",
                    ));
                }
            }
            let reload = || {
                let endpoint = owner_transport.reload(&runner.id, &client, &job_id)?;
                if let (Some(heartbeat), Some(endpoint)) = (&owner_heartbeat, &endpoint) {
                    heartbeat.set_endpoint(endpoint);
                }
                Ok(endpoint)
            };
            let poll_failure = |err| {
                terminal_runner_poll_failure(
                    runner,
                    &cwd,
                    &command,
                    current,
                    "daemon",
                    path_materialization_plan.as_ref(),
                    &source_snapshot,
                    &require_paths,
                    None,
                    accepted_daemon_identity.as_deref(),
                    err,
                )
            };
            // One watch read per tick: hand the page's events to the loop,
            // advance the cursor, and take terminal state from the response. A
            // dropped connection repeats the read from the same cursor.
            let mut follow = watch_follow.borrow_mut();
            let (response, endpoint) = fetch_daemon_watch_resilient_with_endpoint_reload(
                &client,
                &daemon_endpoint.borrow(),
                &job_id,
                follow.cursor,
                reload,
            )
            .map_err(poll_failure)?;
            *daemon_endpoint.borrow_mut() = endpoint;
            let events = follow.absorb(current.id, &response).map_err(poll_failure)?;
            events.iter().for_each(super::stream::emit);
            if !response.terminal {
                // Watch reports terminality, not the queued -> running edge.
                // Read admission while queued so feedback/deadlines and the
                // execution budget follow the daemon's actual start time.
                if current.status == JobStatus::Queued {
                    return fetch_daemon_job(&client, &daemon_endpoint.borrow(), &job_id)
                        .map(|job| (job, events));
                }
                return Ok((current.clone(), events));
            }
            // Refresh the job once at terminality so artifacts and finish
            // metadata reach the evidence path.
            let (mut job, endpoint) = fetch_daemon_job_resilient_with_endpoint_reload(
                &client,
                &daemon_endpoint.borrow(),
                &job_id,
                reload,
            )
            .map_err(poll_failure)?;
            *daemon_endpoint.borrow_mut() = endpoint;
            if let Some(status) = watch_terminal_status(&response) {
                job.status = status;
            }
            Ok((job, events))
        },
        |job| {
            let endpoint = daemon_endpoint.borrow().clone();
            let (events, refreshed_endpoint) =
                DaemonWatchFollow::terminal_log(&client, &endpoint, &job.id.to_string(), || {
                    owner_transport.reload(&runner.id, &client, &job.id.to_string())
                })
                .map_err(|error| {
                    lab_terminal_result_transport_error(runner, &cwd, &command, job, error)
                })?;
            *daemon_endpoint.borrow_mut() = refreshed_endpoint;
            Ok(events)
        },
        |job, events, result| {
            let request = crate::evidence::MirrorEvidenceRequest::new(
                runner,
                &cwd,
                &command,
                job,
                events,
                result,
                run_id.as_deref(),
                lab_runner_workload
                    .as_ref()
                    .and_then(|workload| workload.notification_route.as_ref()),
            );
            let request = if run_id_owns_generic_exec {
                request.with_generic_runner_exec_run()
            } else if run_id.is_some() {
                request.with_agent_task_run()
            } else {
                request
            };
            mirror_daemon_evidence(request, &roots).and_then(|evidence| {
                evidence
                    .map(|evidence| {
                        Ok(MirroredJobEvidence {
                            run_id: evidence.run.id,
                            patch: evidence.patch,
                            artifacts: crate::evidence::controller_artifact_metadata(
                                &evidence.runs,
                            )?,
                        })
                    })
                    .transpose()
            })
        },
        || {
            if let Some((run_id, token)) = foreground_source_lease.borrow_mut().take() {
                lease_store
                    .as_ref()
                    .expect("lease store is opened whenever a lease is held")
                    .release_running_runner_exec_source_lease(&run_id, &token)?;
            }
            Ok(())
        },
    )
    .map(RunnerExecCompletion::into_output);
}

pub(super) fn record_and_report_promotion_progress_frames(
    run_id: Option<&str>,
    runner_job_id: &str,
    events: &[JobEvent],
    last_sequence: &mut u64,
) {
    let frames = promotion_progress_frames(events, last_sequence);
    if let Some(run_id) = run_id {
        let _ = homeboy_agents::agent_task_lifecycle::record_promotion_progress_frames(
            run_id,
            runner_job_id,
            frames.iter().map(|(sequence, _)| {
                let event = events
                    .iter()
                    .find(|event| event.sequence == *sequence)
                    .expect("selected promotion event exists");
                (*sequence, event.data.clone().expect("promotion frame data"))
            }),
        );
    }
    for (_, message) in frames {
        eprintln!("{message}");
    }
}

fn promotion_progress_frames(events: &[JobEvent], last_sequence: &mut u64) -> Vec<(u64, String)> {
    let mut frames = Vec::new();
    for event in events {
        if event.sequence <= *last_sequence {
            continue;
        }
        *last_sequence = event.sequence;
        let Some(message) = event
            .data
            .as_ref()
            .and_then(|data| data.pointer("/metadata/promotion/schema"))
            .filter(|schema| {
                schema.as_str() == Some(crate::progress::PROMOTION_PROGRESS_FRAME_SCHEMA)
            })
            .and_then(|_| {
                event
                    .data
                    .as_ref()?
                    .pointer("/metadata/promotion/message")?
                    .as_str()
            })
        else {
            continue;
        };
        frames.push((event.sequence, message.to_string()));
    }
    frames
}

#[cfg(test)]
mod promotion_progress_tests {
    use super::*;

    fn frame(sequence: u64, message: &str) -> JobEvent {
        JobEvent {
            sequence,
            job_id: uuid::Uuid::nil(),
            kind: homeboy_core::api_jobs::JobEventKind::Progress,
            timestamp_ms: sequence,
            message: None,
            data: Some(json!({
                "schema": "homeboy/runner-progress/v1",
                "phase": "promotion",
                "metadata": {
                    "promotion": {
                        "schema": crate::progress::PROMOTION_PROGRESS_FRAME_SCHEMA,
                        "message": message,
                    }
                }
            })),
        }
    }

    #[test]
    fn promotion_progress_replays_in_sequence_once_for_late_observers() {
        let events = vec![
            frame(4, "promotion progress: applying patch"),
            frame(5, "promotion progress: gate running"),
        ];
        let mut cursor = 0;

        assert_eq!(
            promotion_progress_frames(&events, &mut cursor),
            vec![
                (4, "promotion progress: applying patch".to_string()),
                (5, "promotion progress: gate running".to_string()),
            ]
        );
        assert_eq!(cursor, 5);
        assert!(promotion_progress_frames(&events, &mut cursor).is_empty());
    }
}

pub(super) fn runner_exec_source_claim_error(
    store: &ObservationStore,
    run_id: &str,
    runner_job_id: &str,
) -> Result<Error> {
    let Some(run) = store.get_run(run_id)? else {
        return Ok(Error::validation_invalid_argument(
            "runner_exec",
            "runner exec source observation identity is missing",
            Some(run_id.to_string()),
            Some(vec![
                "Persist the running agent-task observation record before accepting its daemon job."
                    .to_string(),
            ]),
        ));
    };
    if run.status != RunStatus::Running.as_str() {
        return Ok(Error::validation_invalid_argument(
            "runner_exec",
            "runner exec source observation identity is not running",
            Some(run_id.to_string()),
            None,
        ));
    }
    if runner_exec_source_job_id(&run.metadata_json) != Some(runner_job_id) {
        return Ok(Error::validation_invalid_argument(
            "runner_exec",
            "runner exec source observation identity is not bound to the accepted daemon job",
            Some(run_id.to_string()),
            None,
        ));
    }
    if run.metadata_json["runner_exec_source_lease"]["expires_at_ms"]
        .as_i64()
        .is_some_and(|expires_at| expires_at >= chrono::Utc::now().timestamp_millis())
    {
        return Ok(Error::validation_invalid_argument(
            "runner_exec",
            "runner exec source is already owned by an active lifecycle",
            Some(run_id.to_string()),
            None,
        ));
    }
    Ok(Error::validation_invalid_argument(
        "runner_exec",
        "runner exec source observation identity could not be claimed",
        Some(run_id.to_string()),
        None,
    ))
}

/// The daemon job bound to a runner-exec source: the run's own binding, the
/// accepted Lab handoff of an agent-task run, or an agent-task runner exec's
/// typed runner binding.
fn runner_exec_source_job_id(metadata: &serde_json::Value) -> Option<&str> {
    metadata["runner_job_id"]
        .as_str()
        .or_else(|| metadata["agent_task_run"]["lab_handoff"]["runner_job_id"].as_str())
        .or_else(|| metadata["agent_task_run"]["runner_binding"]["job_id"].as_str())
}

/// Workspace-bound direct work must establish that the daemon understands the
/// v2 lease contract before any mutating endpoint is called.
fn require_daemon_workspace_owner_lease_v2(client: &Client, local_url: &str) -> Result<()> {
    let data = daemon_get(client, local_url, "/capabilities").map_err(|error| {
        Error::validation_invalid_argument(
            "daemon_capabilities",
            format!(
                "direct daemon is unavailable for workspace owner lease v2 preflight: {}",
                error.message
            ),
            Some(local_url.to_string()),
            None,
        )
    })?;
    let body = canonical_daemon_body(&data, "daemon capabilities response")?;
    let supported = body
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|capabilities| {
            capabilities.iter().any(|capability| {
                capability.get("capability").and_then(Value::as_str)
                    == Some(WORKSPACE_OWNER_LEASE_CAPABILITY)
                    && capability.get("version").and_then(Value::as_u64)
                        == Some(WORKSPACE_CLAIM_PROTOCOL_VERSION as u64)
            })
        });
    supported.then_some(()).ok_or_else(|| {
        Error::validation_invalid_argument(
            "daemon_capabilities",
            "direct daemon does not advertise workspace owner lease v2",
            Some(local_url.to_string()),
            None,
        )
    })
}

fn lab_telemetry_request(
    runner: &Runner,
    session: Option<&RunnerSession>,
    env: &HashMap<String, String>,
) -> Option<homeboy_lab_contract::LabHostTelemetryRequest> {
    let lab: Value =
        serde_json::from_str(env.get(homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV)?).ok()?;
    if lab["dispatch_schema"] != crate::offload_metadata::LAB_OFFLOAD_METADATA_SCHEMA
        || lab["status"] != "offloaded"
        || lab["runner_id"] != runner.id.as_str()
    {
        return None;
    }
    Some(homeboy_lab_contract::LabHostTelemetryRequest {
        controller: homeboy_product_identity::build_identity().display,
        command_build: lab
            .pointer("/execution_bundle/binary/build_identity")
            .and_then(Value::as_str)
            .or_else(|| lab["runner_command_build"].as_str())
            .map(str::to_owned),
        transport: session.map(|session| session.mode.clone()),
        has_workspace_artifacts: lab["execution_bundle"].is_object(),
        controller_setup_ms: lab["controller_setup_ms"].as_u64(),
    })
}

pub(crate) fn require_lab_telemetry(endpoint: &str, runner_id: &str) -> Result<()> {
    let version = crate::connection::daemon_version_body(endpoint).map_err(|error| {
        crate::connection::transient_connect_refusal(Error::new(
            ErrorCode::RunnerLabUnavailable,
            format!("could not verify Lab host telemetry on runner `{runner_id}` at {endpoint}: {error}"),
            json!({"runner_id": runner_id, "endpoint": endpoint}),
        ))
    })?;
    use homeboy_lab_contract::LAB_HOST_TELEMETRY_VERSION_KEY;
    if version[LAB_HOST_TELEMETRY_VERSION_KEY] == 1 {
        return Ok(());
    }
    let daemon_build = version
        .pointer("/build_identity/display")
        .or_else(|| version.get("build_identity"))
        .and_then(Value::as_str);
    let daemon_pid = version.pointer("/lease/pid").and_then(Value::as_u64);
    let reason = if version[LAB_HOST_TELEMETRY_VERSION_KEY] == 0 {
        "Lab host telemetry requires a Linux runner with readable /proc".to_string()
    } else {
        format!(
            "the active daemon at {endpoint} ({}) does not advertise Lab host telemetry v1",
            daemon_build.unwrap_or("unknown build")
        )
    };
    Err(Error::new(
        ErrorCode::RunnerCapabilityMissing,
        format!("Lab offload refused runner `{runner_id}`: {reason}."),
        json!({
            "runner_id": runner_id,
            "capability": homeboy_lab_contract::LAB_HOST_TELEMETRY_CAPABILITY,
            "reason": reason,
            "endpoint": endpoint,
            "daemon_build_identity": daemon_build,
            "daemon_pid": daemon_pid,
        }),
    ).with_hint("Use a Linux runner with readable /proc and reconnect it with a Homeboy build that supports Lab host telemetry v1."))
}

#[cfg(test)]
mod lab_telemetry_tests {
    use super::*;

    #[test]
    fn lab_telemetry_request_preserves_command_identity_across_tunnel_modes() {
        let runner = crate::test_support::ssh_runner();
        let env = crate::lab_env::build_lab_offload_env(&json!({
            "schema": crate::offload_metadata::LAB_OFFLOAD_METADATA_SCHEMA,
            "status": "offloaded",
            "runner_id": runner.id,
            "execution_bundle": {"binary": {"build_identity": "homeboy 1.1+command"}},
            "controller_setup_ms": 42,
        }));
        let mut session = crate::test_support::direct_ssh_session("lease");
        for mode in [
            crate::RunnerTunnelMode::DirectSsh,
            crate::RunnerTunnelMode::Loopback,
        ] {
            session.mode = mode.clone();
            let request = lab_telemetry_request(&runner, Some(&session), &env).unwrap();
            assert_eq!(request.transport, Some(mode));
            assert_eq!(
                request.command_build.as_deref(),
                Some("homeboy 1.1+command")
            );
            assert_eq!(request.controller_setup_ms, Some(42));
        }
    }

    #[test]
    fn lab_telemetry_requires_an_advertising_daemon() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let received = socket.read(&mut request).unwrap();
            assert!(request[..received].starts_with(b"GET /version "));
            let body = r#"{"version":"older-daemon"}"#;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let error = require_lab_telemetry(&endpoint, "lab").unwrap_err();
        server.join().unwrap();
        assert_eq!(error.code, ErrorCode::RunnerCapabilityMissing);
        assert_eq!(error.details["capability"], "lab-host-telemetry");
        assert_eq!(error.details["endpoint"], endpoint);
        assert!(error.message.contains("does not advertise"));
        assert!(error.message.contains(&endpoint), "{}", error.message);
    }

    fn serve_version_once(body: &'static str) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let received = socket.read(&mut request).unwrap();
            assert!(request[..received].starts_with(b"GET /version "));
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        (endpoint, server)
    }

    /// The real daemon wraps `/version` in `{"success","data"}` (#19474).
    #[test]
    fn lab_telemetry_accepts_an_enveloped_advertising_daemon() {
        let (endpoint, server) = serve_version_once(
            r#"{"success":true,"data":{"version":"0.506.2","lab_host_telemetry_version":1}}"#,
        );
        let result = require_lab_telemetry(&endpoint, "lab");
        server.join().unwrap();
        result.expect("enveloped telemetry v1 is accepted");
    }

    #[test]
    fn lab_telemetry_refusal_names_the_enveloped_daemon_build() {
        let (endpoint, server) = serve_version_once(
            r#"{"success":true,"data":{"version":"0.502.1","build_identity":{"display":"homeboy 0.502.1+eb503f4"},"lease":{"pid":4242}}}"#,
        );
        let error = require_lab_telemetry(&endpoint, "lab").unwrap_err();
        server.join().unwrap();
        assert_eq!(error.code, ErrorCode::RunnerCapabilityMissing);
        assert!(
            error.message.contains("homeboy 0.502.1+eb503f4"),
            "{}",
            error.message
        );
        assert_eq!(
            error.details["daemon_build_identity"],
            "homeboy 0.502.1+eb503f4"
        );
        assert_eq!(error.details["daemon_pid"], 4242);
    }
}

type WorkspaceOwnerRegistration = (WorkspaceIdentity, String);

const ADMISSION_RECOVERY_WINDOW: Duration = Duration::from_secs(10);
const ADMISSION_RECOVERY_RETRY_INTERVAL: Duration = Duration::from_millis(250);

// Admission is the last pre-provider boundary. Keep recovery ownership here so
// sibling children cannot replace a just-reconnected direct tunnel underneath
// one another after they have independently completed staging.
static ADMISSION_RECOVERY_LOCKS: OnceLock<Mutex<BTreeMap<String, Arc<Mutex<()>>>>> =
    OnceLock::new();
static ADMISSION_RECOVERY_FAILURES: OnceLock<Mutex<BTreeMap<String, (Instant, Error)>>> =
    OnceLock::new();

fn admission_recovery_lock(runner_id: &str) -> Arc<Mutex<()>> {
    ADMISSION_RECOVERY_LOCKS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .expect("admission recovery lock registry")
        .entry(runner_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn admission_recovery_key(runner_id: &str, lease_id: &str) -> String {
    format!("{runner_id}\n{lease_id}")
}

#[derive(Debug, Default)]
struct AdmissionRenewalHealth {
    lease_expires_at_ms: Option<u64>,
    failure: Option<String>,
}

/// Token-free proof material a durable dispatcher may retain or serialize.
/// The admission token remains exclusively inside the RAII reservation.
#[derive(Clone, serde::Serialize)]
pub(crate) struct DaemonAdmissionReservationAuthority {
    daemon_lease_id: String,
    reservation_job_id: String,
    lease_expires_at_ms: u64,
    #[serde(skip)]
    renewal_health: Arc<Mutex<AdmissionRenewalHealth>>,
}

impl std::fmt::Debug for DaemonAdmissionReservationAuthority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DaemonAdmissionReservationAuthority")
            .field("daemon_lease_id", &self.daemon_lease_id)
            .field("reservation_job_id", &self.reservation_job_id)
            .field("lease_expires_at_ms", &self.lease_expires_at_ms)
            .finish()
    }
}

impl DaemonAdmissionReservationAuthority {
    pub(crate) fn daemon_lease_id(&self) -> &str {
        &self.daemon_lease_id
    }

    pub(crate) fn reservation_job_id(&self) -> &str {
        &self.reservation_job_id
    }

    /// When the daemon reclaims this reservation without a controller. Recorded
    /// on the durable run so an operator can see the automatic-reclaim deadline
    /// instead of guessing whether a lost caller stranded capacity (#9163).
    pub(crate) fn lease_expires_at_ms(&self) -> u64 {
        self.lease_expires_at_ms
    }

    /// Proves that the daemon, rather than local Drop cleanup, still owns the
    /// lease expiry/cancellation contract before the dispatcher submits `/exec`.
    pub(crate) fn prove_server_owned_expiry_or_cancellation_authority(&self) -> Result<()> {
        if self.lease_expires_at_ms == 0 {
            return Err(Error::internal_unexpected(
                "strict daemon admission has no server-owned lease authority",
            ));
        }
        let health = self
            .renewal_health
            .lock()
            .expect("admission renewal health lock");
        if let Some(failure) = &health.failure {
            return Err(Error::internal_unexpected(format!(
                "strict daemon admission renewal failed before dispatch: {failure}"
            )));
        }
        if health
            .lease_expires_at_ms
            .unwrap_or(self.lease_expires_at_ms)
            == 0
        {
            return Err(Error::internal_unexpected(
                "strict daemon admission has no renewable server lease expiry",
            ));
        }
        Ok(())
    }
}

/// Keeps an admitted Lab offload visible in daemon active-job accounting until
/// its staged execution reaches a terminal or detached handoff outcome.
pub(crate) struct DaemonAdmissionReservation {
    local_url: String,
    job_id: String,
    token: String,
    workspace_owner_lease: Arc<Mutex<Option<WorkspaceOwnerLease>>>,
    renewer_stop: Option<Sender<()>>,
    renewer: Option<std::thread::JoinHandle<()>>,
    authority: DaemonAdmissionReservationAuthority,
}

impl DaemonAdmissionReservation {
    pub(crate) fn job_id(&self) -> &str {
        self.authority.reservation_job_id()
    }

    pub(crate) fn authority(&self) -> DaemonAdmissionReservationAuthority {
        self.authority.clone()
    }
}

impl Drop for DaemonAdmissionReservation {
    fn drop(&mut self) {
        if let Some(stop) = self.renewer_stop.take() {
            let _ = stop.send(());
        }
        if let Some(renewer) = self.renewer.take() {
            let _ = renewer.join();
        }
        let Ok(client) = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
        else {
            return;
        };
        let mut payload = json!({ "admission_token": self.token });
        if let Some(lease) = self
            .workspace_owner_lease
            .lock()
            .expect("admission owner lease lock")
            .as_ref()
        {
            payload["workspace_owner_lease"] = json!(lease);
        }
        let _ = daemon_post_json_text(
            &client,
            &self.local_url,
            &format!("/admissions/{}/release", self.job_id),
            &payload,
            DaemonPostOptions::default(),
        );
    }
}

pub(crate) fn reserve_daemon_admission(
    runner_id: &str,
    local_url: &str,
    command: &str,
    expected_daemon_lease_id: &str,
    idempotency_key: Option<&str>,
    workspace_owner_registration: Option<WorkspaceOwnerRegistration>,
) -> Result<DaemonAdmissionReservation> {
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| {
            Error::internal_unexpected(format!("build daemon admission client: {err}"))
        })?;
    if workspace_owner_registration.is_some() {
        require_daemon_workspace_owner_lease_v2(&client, local_url)?;
    }
    let mut payload = json!({
        "runner_id": runner_id,
        "command": command,
        "expected_daemon_lease_id": expected_daemon_lease_id,
        "idempotency_key": idempotency_key,
        "admission_lease_protocol": 1,
        "pressure_thresholds": crate::load(runner_id)?.settings.pressure_thresholds,
    });
    if let Some((workspace, owner_id)) = workspace_owner_registration.as_ref() {
        payload["workspace_owner_request"] = json!({
            "workspace": workspace,
            "owner_id": owner_id,
            "ttl_ms": homeboy_core::workspace_claim::MAX_WORKSPACE_CLAIM_TTL_MS,
        });
    }
    let response = daemon_post_json_text(
        &client,
        local_url,
        "/admissions",
        &payload,
        DaemonPostOptions::default(),
    )
    .map_err(|mut error| {
        // Only `/exec` can start work. An unanswered reservation is safe to
        // re-admit, even if the daemon recorded it before losing the reply.
        // Unconsumed reservations expire on their own.
        error.code = ErrorCode::RunnerLabTransportFailure;
        error.details["substrate_wait"] = json!("runner_connect");
        error
    })?;
    let envelope: DaemonEnvelope = serde_json::from_str(&response.body).map_err(|err| {
        Error::internal_json(
            err.to_string(),
            Some("parse daemon admission response".to_string()),
        )
    })?;
    if response.status_code >= 400 || !envelope.success {
        let wire_error = envelope.error.unwrap_or(Value::Null);
        let error = crate::remote_error::from_wire(
            wire_error.clone(),
            "daemon admission refused",
            Some(response.status_code),
            "/admissions",
        );
        if error.details["execution_step_disposition"] == "runner_ineligible" {
            return Err(error);
        }
        return Err(Error::validation_invalid_argument(
            "runner",
            format!("runner `{runner_id}` refused Lab admission reservation: {wire_error}"),
            Some(runner_id.to_string()),
            None,
        ));
    }
    let data = envelope
        .data
        .ok_or_else(|| Error::internal_unexpected("daemon admission response missing data"))?;
    let body = canonical_daemon_body(&data, "daemon admission response")?;
    let daemon_lease_id = body
        .get("daemon_lease_id")
        .and_then(Value::as_str)
        .filter(|lease| !lease.is_empty())
        .ok_or_else(|| Error::internal_unexpected("daemon admission response missing lease ID"))?;
    if daemon_lease_id != expected_daemon_lease_id {
        return Err(Error::validation_invalid_argument(
            "expected_daemon_lease_id",
            format!(
                "runner `{runner_id}` admitted against daemon lease `{daemon_lease_id}`, expected `{expected_daemon_lease_id}`"
            ),
            Some(expected_daemon_lease_id.to_string()),
            None,
        ));
    }
    let job: Job = serde_json::from_value(body["job"].clone()).map_err(|err| {
        Error::internal_json(
            err.to_string(),
            Some("parse daemon admission job".to_string()),
        )
    })?;
    let workspace_owner_lease = body
        .get("workspace_owner_lease")
        .filter(|value| !value.is_null())
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|err| {
            Error::validation_invalid_argument(
                "workspace_owner_lease",
                format!("malformed direct daemon owner lease: {err}"),
                None,
                None,
            )
        })?;
    if workspace_owner_registration.is_some() && workspace_owner_lease.is_none() {
        return Err(Error::validation_invalid_argument(
            "workspace_owner_lease",
            "direct daemon admission did not return its durable owner lease",
            Some(runner_id.to_string()),
            None,
        ));
    }
    let token = body
        .get("admission_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string);
    let lease_protocol_confirmed =
        body.get("admission_lease_protocol").and_then(Value::as_u64) == Some(1);
    let lease_expires_at_ms = body.pointer("/lease/expires_at_ms").and_then(Value::as_u64);
    let renewable = body.pointer("/lease/renewable").and_then(Value::as_bool) == Some(true);
    let complete = strict_admission_response_is_complete(
        lease_protocol_confirmed,
        token.as_deref(),
        renewable,
        lease_expires_at_ms,
    );
    let Some(token) = token.clone().filter(|_| complete) else {
        return Err(strict_admission_rejection(
            &client,
            runner_id,
            local_url,
            &job.id.to_string(),
            token.as_deref(),
            lease_protocol_confirmed,
        ));
    };
    let renewal_health = Arc::new(Mutex::new(AdmissionRenewalHealth {
        lease_expires_at_ms,
        failure: None,
    }));
    let (renewer_stop, renewer) = spawn_admission_renewer(
        local_url.to_string(),
        job.id.to_string(),
        token.clone(),
        Arc::new(Mutex::new(workspace_owner_lease.clone())),
        renewal_health.clone(),
    );
    Ok(DaemonAdmissionReservation {
        local_url: local_url.to_string(),
        job_id: job.id.to_string(),
        token,
        workspace_owner_lease: Arc::new(Mutex::new(workspace_owner_lease)),
        renewer_stop: Some(renewer_stop),
        renewer: Some(renewer),
        authority: DaemonAdmissionReservationAuthority {
            daemon_lease_id: daemon_lease_id.to_string(),
            reservation_job_id: job.id.to_string(),
            lease_expires_at_ms: lease_expires_at_ms.unwrap_or_default(),
            renewal_health,
        },
    })
}

/// Retry only the known post-reconnect admission window under one runner-local
/// owner. This is deliberately below all provider work: a child either obtains
/// an authoritative reservation or returns before `/exec` can consume budget.
pub(crate) fn reserve_daemon_admission_with_recovery(
    runner_id: &str,
    local_url: &str,
    command: &str,
    expected_daemon_lease_id: &str,
    idempotency_key: Option<&str>,
    workspace_owner_registration: Option<WorkspaceOwnerRegistration>,
) -> Result<DaemonAdmissionReservation> {
    reserve_daemon_admission_with_recovery_with(
        runner_id,
        expected_daemon_lease_id,
        Instant::now() + ADMISSION_RECOVERY_WINDOW,
        || {
            reserve_daemon_admission(
                runner_id,
                local_url,
                command,
                expected_daemon_lease_id,
                idempotency_key,
                workspace_owner_registration.clone(),
            )
        },
        || std::thread::sleep(ADMISSION_RECOVERY_RETRY_INTERVAL),
    )
}

fn reserve_daemon_admission_with_recovery_with<T, Reserve, Wait>(
    runner_id: &str,
    expected_daemon_lease_id: &str,
    deadline: Instant,
    mut reserve: Reserve,
    mut wait: Wait,
) -> Result<T>
where
    Reserve: FnMut() -> Result<T>,
    Wait: FnMut(),
{
    let lock = admission_recovery_lock(runner_id);
    let _owner = lock.lock().expect("runner admission recovery owner");
    let key = admission_recovery_key(runner_id, expected_daemon_lease_id);
    let failures = ADMISSION_RECOVERY_FAILURES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let cached_failure = {
        let mut failures = failures
            .lock()
            .expect("admission recovery failure registry");
        failures.retain(|_, (recorded_at, _)| recorded_at.elapsed() < ADMISSION_RECOVERY_WINDOW);
        failures.get(&key).cloned()
    };
    if let Some((_, error)) = cached_failure {
        return Err(error);
    }
    loop {
        match reserve() {
            Ok(reservation) => {
                failures
                    .lock()
                    .expect("admission recovery failure registry")
                    .remove(&key);
                return Ok(reservation);
            }
            // Let the outer admission wait resolve the current URL. Retrying
            // a replaced forward here uses the same stale URL, then overwrites
            // the wait disposition with a local recovery timeout (#18483).
            // Capacity waits likewise belong to durable scheduling.
            Err(error)
                if homeboy_core::admission_verdict::AdmissionVerdict::for_error(&error)
                    .is_wait() =>
            {
                return Err(error);
            }
            // A different admitted lease proves another daemon owns this endpoint.
            Err(error) if admission_recovery_failure_is_authoritative(&error) => return Err(error),
            Err(error) if !admission_recovery_failure_is_transient(&error) => return Err(error),
            Err(error) if Instant::now() >= deadline => {
                let error =
                    admission_recovery_timeout_error(runner_id, expected_daemon_lease_id, error);
                failures
                    .lock()
                    .expect("admission recovery failure registry")
                    .insert(key, (Instant::now(), error.clone()));
                return Err(error);
            }
            Err(_) => wait(),
        }
    }
}

fn admission_recovery_failure_is_authoritative(error: &Error) -> bool {
    error.details.get("field").and_then(Value::as_str) == Some("expected_daemon_lease_id")
}

fn admission_recovery_failure_is_transient(error: &Error) -> bool {
    error.retryable == Some(true) || error.message.contains("daemon lease is not fresh")
}

fn admission_recovery_timeout_error(
    runner_id: &str,
    expected_daemon_lease_id: &str,
    source: Error,
) -> Error {
    // The provider never started and the staged workspace remains reusable.
    // Keep the original child lifecycle eligible for bounded retry. A daemon
    // that never came back is runner mechanics, not caller input (#18454).
    Error::new(
        ErrorCode::RunnerLabTransportFailure,
        format!(
            "runner `{runner_id}` did not become ready to admit Lab children against lease `{expected_daemon_lease_id}` within {}s: {}",
            ADMISSION_RECOVERY_WINDOW.as_secs(),
            source.message,
        ),
        json!({
            "field": "reconnect",
            "id": runner_id,
            "phase": "lab_handoff",
            "tried": [format!(
                "Re-run `homeboy runner refresh-homeboy {runner_id}` once, then retry the batch."
            )],
        }),
    )
    .with_retryable(true)
}

fn strict_admission_response_is_complete(
    lease_protocol_confirmed: bool,
    token: Option<&str>,
    renewable: bool,
    lease_expires_at_ms: Option<u64>,
) -> bool {
    lease_protocol_confirmed
        && token.is_some_and(|token| !token.trim().is_empty())
        && renewable
        && lease_expires_at_ms.is_some_and(|expires_at_ms| expires_at_ms > 0)
}

fn strict_admission_rejection(
    client: &Client,
    runner_id: &str,
    local_url: &str,
    job_id: &str,
    token: Option<&str>,
    lease_protocol_confirmed: bool,
) -> Error {
    let release = daemon_post_json_text(
        client,
        local_url,
        &format!("/admissions/{job_id}/release"),
        &token
            .map(|token| json!({ "admission_token": token }))
            .unwrap_or_else(|| json!({})),
        DaemonPostOptions::default(),
    );
    let released = release
        .ok()
        .and_then(|response| serde_json::from_str::<DaemonEnvelope>(&response.body).ok())
        .and_then(|envelope| envelope.data)
        .and_then(|data| {
            canonical_daemon_body(&data, "daemon admission release response")
                .ok()
                .cloned()
        })
        .and_then(|body| serde_json::from_value::<Job>(body["job"].clone()).ok())
        .is_some_and(|job| job.status.is_terminal());
    let cleanup = if released {
        "the incomplete reservation was released and reconciled"
    } else {
        "the reservation could not be proven released; reconcile the daemon admission before retrying"
    };
    let protocol = if lease_protocol_confirmed {
        "the daemon lease response omitted required token or expiry authority"
    } else {
        "the daemon did not confirm admission lease protocol v1"
    };
    Error::validation_invalid_argument(
        "daemon_admission",
        format!("runner `{runner_id}` rejected durable dispatch: {protocol}; {cleanup}"),
        Some(job_id.to_string()),
        None,
    )
}

/// Cadence for renewing a healthy admission: half of the daemon's 30 s
/// reservation lease (`ADMISSION_RESERVATION_LEASE_MS`).
const ADMISSION_RENEWAL_INTERVAL: Duration = Duration::from_secs(15);
/// Retry cadence after a renewal could not reach the daemon.
const ADMISSION_RENEWAL_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// How long transport failures are tolerated after the last confirmed renewal.
/// It stays below the daemon's 30 s lease, so a renewal confirmed inside this
/// window still lands before the server-side reservation can lapse.
const ADMISSION_RENEWAL_TRANSPORT_GRACE: Duration = Duration::from_secs(25);

/// Outcome of one admission renewal round trip.
#[derive(Debug)]
enum AdmissionRenewalAttempt {
    Renewed {
        expires_at_ms: u64,
        owner: Option<WorkspaceOwnerLease>,
    },
    /// The daemon answered and refused, or answered without renewal authority.
    Rejected(String),
    /// The daemon could not be reached or its response could not be read: a
    /// transport gap, not a verdict on the lease (#15265).
    Unreachable(String),
}

fn classify_admission_renewal_response(
    response: Result<DaemonHttpTextResponse>,
) -> AdmissionRenewalAttempt {
    let response = match response {
        Ok(response) => response,
        Err(error) => return AdmissionRenewalAttempt::Unreachable(error.message),
    };
    let Ok(envelope) = serde_json::from_str::<DaemonEnvelope>(&response.body) else {
        // A truncated or non-JSON body is what a dropping tunnel produces.
        return AdmissionRenewalAttempt::Unreachable(format!(
            "unreadable daemon admission renewal response (HTTP {})",
            response.status_code
        ));
    };
    if !envelope.success {
        let detail = envelope
            .error
            .as_ref()
            .and_then(|error| error.get("message").and_then(Value::as_str))
            .unwrap_or("daemon refused admission lease renewal");
        return AdmissionRenewalAttempt::Rejected(detail.to_string());
    }
    let body = envelope.data.and_then(|data| {
        canonical_daemon_body(&data, "daemon admission renewal response")
            .ok()
            .cloned()
    });
    let expires_at_ms = body
        .as_ref()
        .and_then(|body| body.pointer("/lease/expires_at_ms").and_then(Value::as_u64))
        .filter(|expires_at_ms| *expires_at_ms > 0);
    let Some(expires_at_ms) = expires_at_ms else {
        return AdmissionRenewalAttempt::Rejected(
            "daemon did not confirm admission lease renewal".to_string(),
        );
    };
    let owner = body
        .as_ref()
        .and_then(|body| serde_json::from_value(body["workspace_owner_lease"].clone()).ok());
    AdmissionRenewalAttempt::Renewed {
        expires_at_ms,
        owner,
    }
}

/// Renew at half the daemon's bounded lease interval while staging keeps the
/// handoff alive. Explicit release remains authoritative when the context ends.
///
/// A renewal that cannot reach the daemon is retried until the transport grace
/// window closes; only an explicit refusal, or a gap long enough for the server
/// lease to lapse, records a failure. One dropped request over a flaky tunnel
/// must not fail an admission the daemon still holds (#15265).
fn spawn_admission_renewer(
    local_url: String,
    job_id: String,
    token: String,
    workspace_owner_lease: Arc<Mutex<Option<WorkspaceOwnerLease>>>,
    health: Arc<Mutex<AdmissionRenewalHealth>>,
) -> (Sender<()>, std::thread::JoinHandle<()>) {
    let (stop, shutdown) = mpsc::channel();
    let renewer = std::thread::spawn(move || {
        let mut last_confirmed = Instant::now();
        let mut wait = ADMISSION_RENEWAL_INTERVAL;
        let fail = |failure: String| {
            health
                .lock()
                .expect("admission renewal health lock")
                .failure = Some(failure);
        };
        while shutdown.recv_timeout(wait).is_err() {
            let Ok(client) = Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
            else {
                fail("build daemon renewal client".to_string());
                return;
            };
            let mut payload = json!({ "admission_token": token });
            if let Some(lease) = workspace_owner_lease
                .lock()
                .expect("admission owner lease lock")
                .as_ref()
            {
                payload["workspace_owner_lease"] = json!(lease);
            }
            let response = daemon_post_json_text(
                &client,
                &local_url,
                &format!("/admissions/{job_id}/renew"),
                &payload,
                DaemonPostOptions::default(),
            );
            match classify_admission_renewal_response(response) {
                AdmissionRenewalAttempt::Renewed {
                    expires_at_ms,
                    owner,
                } => {
                    let mut current_owner = workspace_owner_lease
                        .lock()
                        .expect("admission owner lease lock");
                    match owner {
                        Some(owner) => *current_owner = Some(owner),
                        None if current_owner.is_some() => {
                            drop(current_owner);
                            fail("daemon did not return renewed workspace owner lease".to_string());
                            return;
                        }
                        None => {}
                    }
                    drop(current_owner);
                    health
                        .lock()
                        .expect("admission renewal health lock")
                        .lease_expires_at_ms = Some(expires_at_ms);
                    last_confirmed = Instant::now();
                    wait = ADMISSION_RENEWAL_INTERVAL;
                }
                AdmissionRenewalAttempt::Rejected(failure) => {
                    fail(failure);
                    return;
                }
                AdmissionRenewalAttempt::Unreachable(detail) => {
                    let gap = last_confirmed.elapsed();
                    if gap >= ADMISSION_RENEWAL_TRANSPORT_GRACE {
                        fail(format!(
                            "daemon admission lease renewal unreachable for {}s, past the {}s grace window: {detail}",
                            gap.as_secs(),
                            ADMISSION_RENEWAL_TRANSPORT_GRACE.as_secs(),
                        ));
                        return;
                    }
                    wait = ADMISSION_RENEWAL_RETRY_INTERVAL;
                }
            }
        }
    });
    (stop, renewer)
}

#[cfg(test)]
#[expect(
    clippy::items_after_test_module,
    reason = "Production daemon helpers remain below focused admission tests after the staged source split."
)]
mod admission_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn daemon_capability_preflight_overlays_job_env_on_runner_env() {
        let runner_env = HashMap::from([
            (
                "HOMEBOY_COMMAND".to_string(),
                "/runner/bin/homeboy".to_string(),
            ),
            ("PATH".to_string(), "/runner/bin:/usr/bin".to_string()),
        ]);
        let request_env = HashMap::from([
            ("PATH".to_string(), "/job/bin:/usr/bin".to_string()),
            ("COOK_ATTEMPT".to_string(), "2".to_string()),
        ]);

        let effective = effective_capability_preflight_env(&runner_env, &request_env);

        assert_eq!(
            effective.get("HOMEBOY_COMMAND").map(String::as_str),
            Some("/runner/bin/homeboy")
        );
        assert_eq!(
            effective.get("PATH").map(String::as_str),
            Some("/job/bin:/usr/bin")
        );
        assert_eq!(effective.get("COOK_ATTEMPT").map(String::as_str), Some("2"));
    }

    #[test]
    fn strict_admission_requires_protocol_token_and_server_expiry() {
        assert!(strict_admission_response_is_complete(
            true,
            Some("opaque-token"),
            true,
            Some(42),
        ));
        assert!(!strict_admission_response_is_complete(
            true,
            None,
            true,
            Some(42)
        ));
        assert!(!strict_admission_response_is_complete(
            false,
            Some("opaque-token"),
            true,
            Some(42),
        ));
        assert!(!strict_admission_response_is_complete(
            true,
            Some("opaque-token"),
            false,
            Some(42),
        ));
    }

    #[test]
    fn renewal_transport_gaps_are_retried_and_refusals_are_failures() {
        let text = |status_code: u16, body: &str| {
            Ok(DaemonHttpTextResponse {
                status_code,
                body: body.to_string(),
            })
        };
        // A dropped request or a truncated body over a flaky tunnel is a
        // transport gap the renewer retries, never a lease verdict (#15265).
        assert!(matches!(
            classify_admission_renewal_response(Err(Error::internal_unexpected(
                "error sending request for url"
            ))),
            AdmissionRenewalAttempt::Unreachable(_)
        ));
        assert!(matches!(
            classify_admission_renewal_response(text(200, "{\"success\":tr")),
            AdmissionRenewalAttempt::Unreachable(_)
        ));
        // An answer that refuses or omits renewal authority is final.
        match classify_admission_renewal_response(text(
            409,
            r#"{"success":false,"error":{"message":"admission reservation expired"}}"#,
        )) {
            AdmissionRenewalAttempt::Rejected(reason) => {
                assert_eq!(reason, "admission reservation expired")
            }
            other => panic!("expected rejection, got {other:?}"),
        }
        assert!(matches!(
            classify_admission_renewal_response(text(200, r#"{"success":true,"data":{}}"#)),
            AdmissionRenewalAttempt::Rejected(_)
        ));
        let renewed = text(
            200,
            r#"{"success":true,"data":{"body":{"lease":{"expires_at_ms":4242}}}}"#,
        );
        assert!(matches!(
            classify_admission_renewal_response(renewed),
            AdmissionRenewalAttempt::Renewed {
                expires_at_ms: 4242,
                owner: None
            }
        ));
    }

    #[test]
    fn renewal_failure_during_exec_is_visible_after_acceptance() {
        let renewal_health = Arc::new(Mutex::new(AdmissionRenewalHealth {
            lease_expires_at_ms: Some(42),
            failure: None,
        }));
        let authority = DaemonAdmissionReservationAuthority {
            daemon_lease_id: "lease-a".to_string(),
            reservation_job_id: "job-a".to_string(),
            lease_expires_at_ms: 42,
            renewal_health: Arc::clone(&renewal_health),
        };
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let renewer_barrier = Arc::clone(&barrier);
        let renewer = std::thread::spawn(move || {
            renewer_barrier.wait();
            renewal_health.lock().expect("renewal health lock").failure =
                Some("daemon rejected renewal during exec".to_string());
            renewer_barrier.wait();
        });

        authority
            .prove_server_owned_expiry_or_cancellation_authority()
            .expect("authority before exec");
        barrier.wait();
        barrier.wait();
        renewer.join().expect("renewer");
        let error = authority
            .prove_server_owned_expiry_or_cancellation_authority()
            .expect_err("post-acceptance authority must observe renewal failure");
        assert!(error.message.contains("renewal failed"));
    }

    #[test]
    fn sibling_admissions_share_one_post_reconnect_recovery_and_lease() {
        let runner_id = format!("parallel-admission-{}", uuid::Uuid::new_v4());
        let attempts = Arc::new(AtomicUsize::new(0));
        let recovery_owners = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut children = Vec::new();

        for _ in 0..4 {
            let runner_id = runner_id.clone();
            let attempts = Arc::clone(&attempts);
            let recovery_owners = Arc::clone(&recovery_owners);
            let barrier = Arc::clone(&barrier);
            children.push(std::thread::spawn(move || {
                barrier.wait();
                reserve_daemon_admission_with_recovery_with(
                    &runner_id,
                    "lease-reconnected",
                    Instant::now() + Duration::from_secs(1),
                    || {
                        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                        if attempt < 2 {
                            if attempt == 0 {
                                recovery_owners.fetch_add(1, Ordering::SeqCst);
                            }
                            return Err(Error::validation_invalid_argument(
                                "runner",
                                "daemon lease is not fresh",
                                None,
                                None,
                            ));
                        }
                        Ok("lease-reconnected".to_string())
                    },
                    || {},
                )
                .map(|lease| assert_eq!(lease, "lease-reconnected"))
            }));
        }

        for child in children {
            child
                .join()
                .expect("child thread")
                .expect("sibling admission");
        }
        assert_eq!(
            recovery_owners.load(Ordering::SeqCst),
            1,
            "one recovery owner"
        );
    }

    #[test]
    fn exhausted_sibling_recovery_returns_one_cached_batch_action() {
        let runner_id = format!("exhausted-admission-{}", uuid::Uuid::new_v4());
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut children = Vec::new();
        for _ in 0..4 {
            let runner_id = runner_id.clone();
            let attempts = Arc::clone(&attempts);
            children.push(std::thread::spawn(move || {
                reserve_daemon_admission_with_recovery_with::<(), _, _>(
                    &runner_id,
                    "lease-reconnected",
                    Instant::now(),
                    || {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        Err(Error::validation_invalid_argument(
                            "runner",
                            "daemon lease is not fresh",
                            None,
                            None,
                        ))
                    },
                    || {},
                )
                .expect_err("bounded recovery must fail")
            }));
        }
        let errors = children
            .into_iter()
            .map(|child| child.join().expect("child thread"))
            .collect::<Vec<_>>();
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "only one recovery owner probes"
        );
        assert!(errors.iter().all(|error| error.details["tried"]
            .as_array()
            .is_some_and(|actions| actions.len() == 1)));
        assert!(errors.iter().all(|error| error.retryable == Some(true)));
        assert_eq!(errors[0].details["tried"], errors[3].details["tried"]);
    }

    #[test]
    fn non_transient_admission_failure_is_not_retried() {
        let runner_id = format!("invalid-admission-{}", uuid::Uuid::new_v4());
        let attempts = AtomicUsize::new(0);
        let error = reserve_daemon_admission_with_recovery_with::<(), _, _>(
            &runner_id,
            "lease-reconnected",
            Instant::now() + Duration::from_secs(1),
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(Error::validation_invalid_argument(
                    "admission_response",
                    "daemon admission response missing data",
                    None,
                    None,
                ))
            },
            || panic!("non-transient admission failure must not wait"),
        )
        .expect_err("invalid admission response must fail immediately");

        assert_eq!(error.details["field"], "admission_response");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    /// #18483: the runner's local forward was replaced, so `/admissions` on
    /// the old loopback port refuses the connection. No work started; the
    /// scheduler must wait and re-admit instead of failing the attempt.
    #[test]
    fn admission_transport_failure_retries_at_the_current_endpoint() {
        let _home = homeboy_core::test_support::HomeGuard::new();
        let runners = homeboy_core::paths::homeboy()
            .expect("homeboy dir")
            .join("runners");
        std::fs::create_dir_all(&runners).expect("create runners dir");
        std::fs::write(
            runners.join("lab-local.json"),
            r#"{"id": "lab-local", "kind": "local"}"#,
        )
        .expect("write runner config");
        let replaced_forward = crate::test_support::RefusedEndpoint::reserve();
        let daemon = tiny_http::Server::http("127.0.0.1:0").expect("replacement daemon");
        let current_url = format!("http://{}", daemon.server_addr());
        let job_id = uuid::Uuid::new_v4();
        let server = std::thread::spawn(move || {
            let request = daemon
                .recv_timeout(Duration::from_secs(15))
                .expect("receive admission")
                .expect("retried admission");
            assert_eq!(request.method(), &tiny_http::Method::Post);
            assert_eq!(request.url(), "/admissions");
            let body = json!({"success": true, "data": {"body": {
                "daemon_lease_id": "lease-b",
                "job": {"id": job_id, "operation": "runner.exec", "status": "running",
                        "created_at_ms": 1, "updated_at_ms": 1, "event_count": 0},
                "admission_token": "token",
                "admission_lease_protocol": 1,
                "lease": {"renewable": true, "expires_at_ms": 9999999999999u64},
            }}});
            request
                .respond(tiny_http::Response::from_string(body.to_string()))
                .expect("admit reservation");
        });
        let mut attempts = 0;
        let reservation = homeboy_core::substrate_wait::wait_through(
            "Lab handoff",
            Duration::from_secs(15),
            || false,
            |error, _, _| {
                assert_eq!(error.code, ErrorCode::RunnerLabTransportFailure);
                assert_eq!(error.retryable, Some(true));
                assert_eq!(
                    error.details["daemon_transport_error"]["path"],
                    "/admissions"
                );
                Ok(())
            },
            || {
                attempts += 1;
                let (url, lease) = if attempts == 1 {
                    (replaced_forward.url(), "lease-a")
                } else {
                    (current_url.clone(), "lease-b")
                };
                reserve_daemon_admission_with_recovery(
                    "lab-local",
                    &url,
                    "lab.staging-dispatch",
                    lease,
                    Some("run-a"),
                    None,
                )
            },
        )
        .expect("admitted at the replacement endpoint without operator recovery");
        assert_eq!(reservation.job_id(), job_id.to_string());
        assert_eq!(attempts, 2);
        server.join().expect("replacement daemon");
    }
}

/// Daemon `/exec` admission prepares the execution synchronously, so a
/// contended Lab can take longer than an ordinary daemon query to answer.
const DAEMON_EXEC_SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Submissions sent per endpoint before an unanswered `/exec` is reported as a
/// transport failure.
const DAEMON_EXEC_SUBMIT_ATTEMPTS: usize = 4;

/// Submit one keyed `/exec` until the daemon answers.
///
/// The daemon admits a submission by its caller-owned `submission_key` and
/// returns the already-active job for a repeated key, so an unanswered request
/// is resent as-is: it either finds the job the first request created or
/// creates it once. A connection lost before the daemon could answer, or a
/// daemon that never answers (for example because another controller restarted
/// the shared host daemon, #18063), recovers the runner's session once and
/// resends there.
pub(super) fn submit_daemon_exec_with_session_recovery<Submit, Recover>(
    endpoint: &str,
    accepted_session: Option<&RunnerSession>,
    mut submit: Submit,
    mut recover: Recover,
) -> Result<DaemonHttpTextResponse>
where
    Submit: FnMut(&str) -> Result<DaemonHttpTextResponse>,
    Recover: FnMut(&RunnerSession) -> Result<String>,
{
    let mut submit_until_answered = |endpoint: &str| {
        let mut attempt = 1;
        loop {
            match submit(endpoint) {
                Err(error)
                    if daemon_submission_went_unanswered(&error)
                        && attempt < DAEMON_EXEC_SUBMIT_ATTEMPTS =>
                {
                    attempt += 1;
                }
                result => return result,
            }
        }
    };
    match submit_until_answered(endpoint) {
        Err(error)
            if daemon_submission_connection_was_lost(&error)
                || daemon_submission_went_unanswered(&error) =>
        {
            let accepted_session = accepted_session.ok_or(error)?;
            let recovered_endpoint = recover(accepted_session)?;
            submit_until_answered(&recovered_endpoint).map_err(|retry_error| {
                if daemon_submission_connection_was_lost(&retry_error) {
                    recovered_admission_transport_error(
                        &accepted_session.runner_id,
                        "lost the replacement admission tunnel before daemon acceptance",
                    )
                } else {
                    retry_error
                }
            })
        }
        result => result,
    }
}

/// The request reached the daemon, or may have, but no response came back.
fn daemon_submission_went_unanswered(error: &Error) -> bool {
    matches!(
        error
            .details
            .pointer("/daemon_transport_error/kind")
            .and_then(Value::as_str),
        Some("timeout" | "request")
    )
}

fn daemon_submission_connection_was_lost(error: &Error) -> bool {
    error
        .details
        .pointer("/daemon_transport_error/kind")
        .and_then(Value::as_str)
        == Some("connect")
}

fn recovered_daemon_submission_endpoint(
    runner_id: &str,
    accepted_session: &RunnerSession,
) -> Result<String> {
    if accepted_session.mode != crate::RunnerTunnelMode::DirectSsh {
        return Err(recovered_admission_transport_error(
            runner_id,
            "lost its direct admission tunnel before daemon acceptance",
        ));
    }
    let recovered = crate::connection::status_for_admission(runner_id)?;
    let session = recovered
        .session
        .filter(|_| recovered.connected)
        .ok_or_else(|| {
            recovered_admission_transport_error(
                runner_id,
                "did not recover a healthy daemon admission session",
            )
        })?;
    if session.mode != crate::RunnerTunnelMode::DirectSsh {
        return Err(recovered_admission_transport_error(
            runner_id,
            "recovered a non-direct session for direct Lab admission",
        ));
    }
    session.local_url.ok_or_else(|| {
        recovered_admission_transport_error(runner_id, "recovered without a direct daemon endpoint")
    })
}

fn recovered_admission_transport_error(runner_id: &str, reason: &str) -> Error {
    Error::new(
        ErrorCode::RunnerLabTransportFailure,
        format!("runner `{runner_id}` {reason}"),
        json!({ "runner_id": runner_id, "phase": "lab_handoff" }),
    )
    .with_retryable(true)
}

pub(super) fn preflight_runner_capability_plan(
    runner: &Runner,
    preflight: Option<&RunnerCapabilityPreflight>,
    request_env: &HashMap<String, String>,
) -> Result<()> {
    let Some(preflight) = preflight else {
        return Ok(());
    };
    if preflight.is_empty() || runner.kind != RunnerKind::Ssh {
        return Ok(());
    }

    // Probe the command and state authority that this job will receive, not
    // merely the runner's persisted configuration.
    let mut effective_runner = runner.clone();
    effective_runner.env = effective_capability_preflight_env(&runner.env, request_env);
    let capabilities = RunnerCapabilitySnapshot::from_runner_probe(&effective_runner, preflight)?;
    validate_runner_capability_preflight(&runner.id, preflight, &capabilities, request_env)
}

fn effective_capability_preflight_env(
    runner_env: &HashMap<String, String>,
    request_env: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut env = runner_env.clone();
    env.extend(request_env.clone());
    env
}

pub(super) fn fetch_daemon_job(client: &Client, local_url: &str, job_id: &str) -> Result<Job> {
    read_daemon_job_with_admission(client, local_url, job_id).map(|(job, _)| job)
}

fn read_daemon_job_with_admission(
    client: &Client,
    local_url: &str,
    job_id: &str,
) -> Result<(Job, Value)> {
    let data = daemon_get(client, local_url, &format!("/jobs/{job_id}"))?;
    let body = canonical_daemon_body(&data, "daemon job response")?;
    let job: Job = serde_json::from_value(body["job"].clone()).map_err(|err| {
        Error::internal_json(err.to_string(), Some("parse daemon job".to_string()))
    })?;
    validate_daemon_job_identity(job_id, &job)?;
    observe_exec_admission(client, local_url, &body, &job)?;
    Ok((job, body["admission"].clone()))
}

fn observe_exec_admission(client: &Client, endpoint: &str, body: &Value, job: &Job) -> Result<()> {
    if let Err(mut error) = super::queue_wait::observe(
        job.status == JobStatus::Queued,
        &body["admission"],
        &job.id.to_string(),
    ) {
        // Never leave a command queued to execute unexpectedly after its caller
        // has explicitly refused to wait. Preserve cancellation failures too.
        let cancellation = daemon_post_json_text(
            client,
            endpoint,
            &format!("/jobs/{}/cancel", job.id),
            &json!({"reason": "runner exec queue deadline expired"}),
            DaemonPostOptions {
                connection_close: true,
                timeout: Some(Duration::from_secs(10)),
            },
        );
        error.details["cancellation"] = match cancellation {
            Ok(response) => json!({"http_status": response.status_code, "response": response.body}),
            Err(failure) => json!({"error": failure.to_string()}),
        };
        return Err(error);
    }
    Ok(())
}

pub(super) fn validate_daemon_job_identity(requested_job_id: &str, job: &Job) -> Result<()> {
    let returned_job_id = job.id.to_string();
    if returned_job_id == requested_job_id {
        return Ok(());
    }

    Err(Error::new(
        ErrorCode::InternalUnexpected,
        format!(
            "runner daemon returned job `{returned_job_id}` while polling requested job `{requested_job_id}`"
        ),
        json!({
            "requested_job_id": requested_job_id,
            "returned_job_id": returned_job_id,
        }),
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Detached handoff retains durable job, source, materialization, and mirror identities independently."
)]
pub(super) fn detached_handoff_output(
    runner: &Runner,
    mode: RunnerTransport,
    cwd: String,
    command: Vec<String>,
    source_snapshot: SourceSnapshot,
    job: Job,
    path_materialization_plan: Option<PathMaterializationPlan>,
    require_paths: Vec<String>,
    accepted_run_id: Option<String>,
    mirror_run_id: Option<String>,
) -> (RunnerExecOutput, i32) {
    let job_id = job.id.to_string();
    let record_path_materialization_plan = path_materialization_plan
        .clone()
        .or_else(|| fallback_path_materialization_plan(Some(&source_snapshot), &require_paths));
    let envelope = homeboy_core::lab_contract::LabRunnerHandoffEnvelope::detached_lab_offload(
        &runner.id,
        &job_id,
        cwd.clone(),
        record_path_materialization_plan.clone(),
        accepted_run_id,
        mirror_run_id.clone(),
        job_timestamp_ms_to_rfc3339(job.updated_at_ms),
    );
    let stdout = serde_json::to_string_pretty(&envelope).unwrap_or_else(|_| "{}".to_string());
    let transport = "daemon";
    let runner_job = RunnerJob::from_job(&runner.id, transport, &command, Some(cwd.clone()), &job);
    let run_location_index_path = run_location_index_path(&cwd);
    let mut runner_result =
        runner_result(Some(&job), 0, &stdout, "", mirror_run_id.as_deref(), None);
    runner_result.artifact_refs.push(crate::RunnerArtifactRef {
        artifact_id: "run_location_index".to_string(),
        name: Some("run location index".to_string()),
        path: Some(run_location_index_path.clone()),
        url: None,
        mime: Some("application/json".to_string()),
        size_bytes: None,
        sha256: None,
        transport: Some(transport.to_string()),
    });
    let handoff = lab_runner_handoff(
        runner,
        transport,
        Some(runner_job.clone()),
        Some(runner_result.clone()),
    );
    let execution_record =
        RunnerExecutionRecord::in_flight(job_id.clone(), runner.id.clone(), transport.to_string())
            .with_job_id(job_id.clone())
            .with_mirror_run_id(mirror_run_id.clone())
            .with_path_materialization_plan(record_path_materialization_plan)
            .with_orchestration_provenance(orchestration_target_provenance(
                runner,
                None,
                Some(&source_snapshot),
                &[],
            ))
            .with_artifact_refs([JobArtifactMetadata {
                id: "run_location_index".to_string(),
                name: Some("run location index".to_string()),
                path: Some(run_location_index_path),
                url: None,
                ..Default::default()
            }])
            .with_next_actions(runner_execution_next_actions(&runner.id, &job_id));

    (
        RunnerExecOutput {
            variant: "exec",
            command: "runner.exec",
            runner_id: runner.id.clone(),
            dry_run: false,
            mode,
            argv: redact_argv(&command),
            remote_cwd: cwd,
            exit_code: 0,
            stdout,
            stderr: String::new(),
            source_snapshot: Some(source_snapshot.clone()),
            job: Some(job.clone()),
            runner_job: Some(runner_job),
            job_id: Some(job.id.to_string()),
            job_events: None,
            mirror_run_id: mirror_run_id.clone(),
            patch: None,
            mutation_artifacts: None,
            artifacts: Vec::new(),
            promoted_outputs: Vec::new(),
            structured_summaries: Vec::new(),
            metrics: None,
            capture: None,
            execution_record: Some(execution_record),
            runner_result: Some(runner_result),
            handoff: Some(handoff),
            diagnostics: runner_exec_diagnostics(runner, Some(&source_snapshot), &require_paths),
        },
        0,
    )
}

fn job_timestamp_ms_to_rfc3339(timestamp_ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(timestamp_ms as i64)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339()
}

/// Outage window during which a lost daemon transport (connection refused
/// while the daemon restarts, a dropped tunnel, a session being replaced) is
/// retried instead of ending the observation of a known job. The daemon
/// persists the job and it keeps running, so the controller waits out
/// control-plane flaps instead of failing the Cook (#4770, #17385). Lab
/// tunnel flaps routinely outlast a minute; 15 minutes bounds a real outage.
pub(super) const DAEMON_POLL_TRANSIENT_GRACE: Duration = Duration::from_secs(15 * 60);
// The attached-exec owner renews over this same transport, so its lease must
// outlast every outage the poller tolerates (#20221).
const _: () = assert!(
    DAEMON_POLL_TRANSIENT_GRACE.as_millis()
        < homeboy_core::api_jobs::ATTACHED_EXEC_DEADLINE_MS as u128
);
pub(super) const DAEMON_POLL_RETRY_BACKOFF: Duration = Duration::from_millis(500);
/// Ceiling for reattach backoff, so a long outage is probed every few seconds
/// instead of twice a second for its whole duration.
const DAEMON_POLL_MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);

const DAEMON_TERMINAL_WAIT_MIN: Duration = Duration::from_millis(200);
/// Polling ceiling for queued and long-running jobs, also used for the gate
/// admission heartbeat's next-check deadline.
pub(crate) const DAEMON_TERMINAL_WAIT_MAX_BACKOFF: Duration = Duration::from_secs(5);

/// Renew well within both the attached-exec deadline and the longer
/// queued-only owner deadline (#18601).
const QUEUED_OWNER_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// Keep foreground ownership independent of watch/status reads. Even one
/// slow daemon read can take the entire attached-owner deadline, and the
/// resilient watch can spend much longer reconnecting without a poll tick.
struct ExecOwnerHeartbeat {
    endpoint: Arc<Mutex<String>>,
    stop: Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ExecOwnerHeartbeat {
    fn start(client: &Client, endpoint: &str, job_id: String) -> Self {
        let endpoint = Arc::new(Mutex::new(endpoint.to_string()));
        let (stop, stopped) = mpsc::channel();
        let worker = {
            let endpoint = endpoint.clone();
            let client = client.clone();
            std::thread::spawn(move || {
                while stopped.try_recv() == Err(mpsc::TryRecvError::Empty) {
                    let url = endpoint.lock().unwrap().clone();
                    if send_owner_heartbeat(&client, &url, &job_id)
                        || stopped.recv_timeout(QUEUED_OWNER_HEARTBEAT_INTERVAL)
                            != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
            })
        };
        Self {
            endpoint,
            stop,
            worker: Some(worker),
        }
    }

    fn set_endpoint(&self, endpoint: &str) {
        *self.endpoint.lock().unwrap() = endpoint.to_string();
    }
}

impl Drop for ExecOwnerHeartbeat {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Returns true if the daemon reports the job settled or doesn't implement
/// the route. Transport errors and temporary refusals must not stop renewal.
fn send_owner_heartbeat(client: &Client, endpoint: &str, job_id: &str) -> bool {
    let Ok(response) = daemon_post_json_text(
        client,
        endpoint,
        &format!("/jobs/{job_id}/observe"),
        &json!({}),
        DaemonPostOptions {
            connection_close: true,
            timeout: Some(Duration::from_secs(2)),
        },
    ) else {
        return false;
    };
    if matches!(response.status_code, 405 | 501) {
        return true;
    }
    if response.status_code >= 400 {
        return false;
    }
    serde_json::from_str::<Value>(&response.body)
        .ok()
        .and_then(|body| body.pointer("/data/body/job/status").cloned())
        .and_then(|status| serde_json::from_value::<JobStatus>(status).ok())
        .is_some_and(JobStatus::is_terminal)
}

/// Best-effort queue heartbeat for observers that do not own the foreground
/// exec lease. Their queued-only deadline is much longer than a poll tick.
#[derive(Default)]
struct QueuedOwnerHeartbeat {
    last: std::cell::Cell<Option<Instant>>,
    done: std::cell::Cell<bool>,
}

impl QueuedOwnerHeartbeat {
    fn beat(&self, client: &Client, endpoint: &str, job_id: &str) {
        if self.done.get()
            || self
                .last
                .get()
                .is_some_and(|last| last.elapsed() < QUEUED_OWNER_HEARTBEAT_INTERVAL)
        {
            return;
        }
        self.last.set(Some(Instant::now()));
        self.done
            .set(send_owner_heartbeat(client, endpoint, job_id));
    }
}

/// Sleep up to `interval`, returning `true` if cancellation was observed.
fn sleep_daemon_wait_unless_cancelled(interval: Duration, cancelled: &dyn Fn() -> bool) -> bool {
    crate::cancellable_sleep::sleep_unless_cancelled(interval, || cancelled())
}

fn daemon_terminal_wait_cancelled_error(job_id: &str) -> Error {
    Error::internal_unexpected(format!(
        "cancelled while waiting for runner job `{job_id}` to reach a terminal status"
    ))
}

/// Classified retryable: running out of budget does not prove the job failed,
/// and it is very likely still executing remotely.
fn daemon_terminal_wait_deadline_error(job_id: &str, waited: Duration, budget: Duration) -> Error {
    let mut error = Error::new(
        ErrorCode::InternalUnexpected,
        format!(
            "runner job `{job_id}` did not reach a terminal status within {:.1}s (budget {:.1}s)",
            waited.as_secs_f64(),
            budget.as_secs_f64()
        ),
        json!({
            "daemon_terminal_wait_timeout": {
                "runner_job_id": job_id,
                "waited_ms": waited.as_millis() as u64,
                "budget_ms": budget.as_millis() as u64,
            },
        }),
    );
    error.retryable = Some(true);
    error.with_hint(format!(
        "The remote job is probably still running. Inspect it with `homeboy runner job logs <runner-id> {job_id}`."
    ))
}

/// Authoritative terminal state for a known daemon job. This observer never
/// submits work, making it safe for foreground waiting and controller resume.
pub(crate) struct DaemonTerminalObservation {
    pub(crate) job: Job,
    pub(crate) events: Vec<JobEvent>,
}

/// Wait for a daemon job to reach a terminal status.
///
/// `budget` bounds the total wait so a job that never settles cannot pin the
/// caller forever; `cancelled` is polled between sleep slices so a caller with
/// a cancellation token stays responsive while waiting. Both are supplied by
/// the caller because only it knows the lifecycle budget the wait belongs to.
pub(crate) fn observe_daemon_job_until_terminal(
    runner_id: &str,
    runner_job_id: &str,
    budget: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<DaemonTerminalObservation> {
    observe_daemon_job_until_terminal_with(
        runner_id,
        runner_job_id,
        None,
        budget,
        cancelled,
        |_, _, _, _| Ok(()),
    )
}

/// Read one daemon job, once, through the runner's current transport. The
/// daemon's record carries `started_at_ms` from the moment it admitted the job
/// out of its capacity queue (#18709).
pub(crate) fn read_daemon_job(runner_id: &str, runner_job_id: &str) -> Result<Job> {
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| {
            Error::internal_unexpected(format!("build daemon read client: {error}"))
        })?;
    let endpoint = refreshed_daemon_endpoint(runner_id)?.ok_or_else(|| {
        Error::internal_unexpected(format!(
            "runner `{runner_id}` exposes no daemon transport to read job `{runner_job_id}`"
        ))
    })?;
    fetch_daemon_job(&client, &endpoint, runner_job_id)
}

/// [`observe_daemon_job_until_terminal`] that hands every observed job to
/// `on_status` before the wait continues, so a caller can tell a job still
/// queued for runner capacity from one the daemon admitted (#18042). A queued
/// job also carries the daemon's pending admission report, so the caller can
/// name what holds it (#20561). An `on_status` error ends the wait with that
/// error. Only gate executions opt into following a replacement via their
/// unique `gate_run_id`.
pub(crate) fn observe_daemon_job_until_terminal_with(
    runner_id: &str,
    runner_job_id: &str,
    gate_run_id: Option<&str>,
    budget: Duration,
    cancelled: &dyn Fn() -> bool,
    mut on_status: impl FnMut(
        &Job,
        Option<&str>,
        &Value,
        &[homeboy_core::api_jobs::JobEvent],
    ) -> Result<()>,
) -> Result<DaemonTerminalObservation> {
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| {
            Error::internal_unexpected(format!("build daemon observer client: {error}"))
        })?;
    let mut queued_owner_heartbeat = QueuedOwnerHeartbeat::default();
    let followed_job_id = std::cell::RefCell::new(runner_job_id.to_string());
    let reconciled = std::cell::RefCell::new(None);
    let reload = || {
        let job_id = followed_job_id.borrow();
        let Some(snapshot) =
            homeboy_agents::agent_task_lifecycle::read_in_flight_gate_job(runner_id, &job_id)?
        else {
            return Err(crate::connection::no_current_daemon_session_error(
                runner_id,
            ));
        };
        // Retain terminal evidence from the same job read that confirmed
        // recovery; do not require a second successful read of its events.
        let endpoint = refreshed_daemon_endpoint(runner_id)?;
        // A cancelled queued job may have been replaced by the daemon;
        // keep the normal observer's replacement check for that case.
        if matches!(
            snapshot.job.status,
            JobStatus::Succeeded | JobStatus::Failed
        ) {
            reconciled.replace(Some(snapshot));
        }
        Ok(endpoint)
    };
    let endpoint = initial_observation_endpoint(
        runner_id,
        runner_job_id,
        cancelled,
        || {
            let status = crate::connection::persisted_status(runner_id)?;
            Ok(status
                .session
                .filter(|_| status.connected)
                .and_then(|session| session.local_url))
        },
        reload,
    )?;
    let (job, endpoint) = follow_daemon_job_to_terminal(
        endpoint,
        runner_job_id,
        budget,
        cancelled,
        |endpoint| {
            if let Some(snapshot) = reconciled.borrow().as_ref() {
                on_status(&snapshot.job, None, &Value::Null, &snapshot.events)?;
                return Ok(snapshot.job.clone());
            }
            let (job, admission) = read_followed_gate_job(
                runner_id,
                &followed_job_id.borrow(),
                gate_run_id,
                |id| read_daemon_job_with_admission(&client, endpoint, id),
                || {
                    let data = daemon_get(
                        &client,
                        endpoint,
                        crate::connection::RUNNER_JOB_INVENTORY_PATH,
                    )?;
                    Ok(canonical_daemon_body(&data, "daemon job inventory")?.clone())
                },
            )?;
            let observed_id = job.id.to_string();
            if observed_id != *followed_job_id.borrow() {
                followed_job_id.replace(observed_id.clone());
                queued_owner_heartbeat = QueuedOwnerHeartbeat::default();
            }
            let waiting_for = if job.status == JobStatus::Queued {
                queued_owner_heartbeat.beat(&client, endpoint, &observed_id);
                Some(
                    admission["pending_admission_reason"]
                        .as_str()
                        .unwrap_or("runner_capacity"),
                )
            } else {
                None
            };
            let run_id = job
                .runner_job_projection
                .as_ref()
                .and_then(|projection| projection.lifecycle.as_ref())
                .and_then(|lifecycle| lifecycle.durable_run_id.as_deref());
            let events = if job.status != JobStatus::Queued
                && (!job.status.is_terminal() || gate_run_id.is_some())
            {
                fetch_daemon_events(&client, endpoint, &observed_id).ok()
            } else {
                None
            };
            on_status(
                &job,
                waiting_for,
                &admission,
                events.as_deref().unwrap_or_default(),
            )?;
            if let (Some(run_id), Some(events)) =
                (run_id.filter(|_| !job.status.is_terminal()), events)
            {
                homeboy_agents::agent_task_lifecycle::relay_runner_progress(
                    run_id,
                    &homeboy_core::api_jobs::RunnerJobLogSnapshot {
                        job: job.clone(),
                        events,
                    },
                )?;
            }
            Ok(job)
        },
        reload,
        DAEMON_TERMINAL_WAIT_CLOCK,
    )?;
    let job_id = followed_job_id.borrow().clone();
    let (terminal, _) = daemon_read_resilient_with_endpoint_reload(
        &endpoint,
        |endpoint| match reconciled.borrow_mut().take() {
            Some(snapshot) => Ok(DaemonTerminalObservation {
                job: snapshot.job,
                events: snapshot.events,
            }),
            None => Ok(DaemonTerminalObservation {
                job: job.clone(),
                events: fetch_daemon_events(&client, endpoint, &job_id)?,
            }),
        },
        &job_id,
        "reading events for",
        reload,
    )?;
    Ok(terminal)
}

pub(super) fn read_followed_gate_job(
    runner_id: &str,
    job_id: &str,
    gate_run_id: Option<&str>,
    mut read: impl FnMut(&str) -> Result<(Job, Value)>,
    inventory: impl FnOnce() -> Result<Value>,
) -> Result<(Job, Value)> {
    let observed = read(job_id);
    // A finished verdict, even a red one, owns the gate.
    let displaced = match &observed {
        Ok((job, _)) => job.status == JobStatus::Cancelled,
        Err(error) => {
            error.details["http_status"] == 404
                || (error.details["field"] == "job_id"
                    && error.details["problem"] == "job not found")
        }
    };
    if let Some(run_id) = gate_run_id.filter(|_| displaced) {
        let inventory = inventory()?;
        if let Some(replacement) = gate_replacement_id(&inventory, job_id, run_id)? {
            let successor = read(replacement)?;
            if successor.0.id.to_string() == replacement
                && successor
                    .0
                    .runner_job_projection
                    .as_ref()
                    .is_some_and(|projection| {
                        projection.runner_id == runner_id
                            && projection
                                .lifecycle
                                .as_ref()
                                .and_then(|lifecycle| lifecycle.durable_run_id.as_deref())
                                == Some(run_id)
                    })
            {
                return Ok(successor);
            }
            return Err(Error::internal_unexpected(format!(
                "runner job `{replacement}` does not match Lab gate submission `{run_id}`; reconcile it before retrying"
            )));
        }
    }
    observed
}

/// The gate transport assigns a fresh durable run ID for each submission. Do
/// not follow a job with only a shared Cook owner, command, or queue position.
fn gate_replacement_id<'a>(
    inventory: &'a Value,
    previous: &str,
    run_id: &str,
) -> Result<Option<&'a str>> {
    let mut matches = inventory["active_runner_jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|job| {
            let id = job["job_id"].as_str()?;
            (id != previous && job["durable_run_id"].as_str() == Some(run_id)).then_some(id)
        });
    let replacement = matches.next();
    if matches.next().is_some() {
        return Err(Error::internal_unexpected(format!(
            "multiple active runner jobs claim Lab gate submission `{run_id}`; reconcile them before retrying"
        )));
    }
    Ok(replacement)
}

// Replaces the single exponential backoff with timing for the last observed
// status. Transport retries do not advance this cadence.
pub(super) enum TerminalPoll {
    Queued(Duration),
    Running(Instant),
}

pub(super) fn next_terminal_wait(
    previous: TerminalPoll,
    queued: bool,
    now: Instant,
) -> (TerminalPoll, Duration) {
    use TerminalPoll::{Queued, Running};

    let clamp =
        |wait: Duration| wait.clamp(DAEMON_TERMINAL_WAIT_MIN, DAEMON_TERMINAL_WAIT_MAX_BACKOFF);
    if queued {
        let wait = clamp(match previous {
            Queued(wait) => wait.saturating_mul(2),
            Running(_) => Duration::ZERO,
        });
        (Queued(wait), wait)
    } else {
        // Count from the first running read, not from admission or a runner phase.
        let since = match previous {
            Running(since) => since,
            Queued(_) => now,
        };
        (Running(since), clamp((now - since).mul_f64(0.03)))
    }
}

type TerminalSleep<'a> = &'a dyn Fn(Duration, &dyn Fn() -> bool) -> bool;

pub(super) struct TerminalWaitClock<'a> {
    pub(super) now: &'a dyn Fn() -> Instant,
    pub(super) sleep: TerminalSleep<'a>,
}

pub(super) const DAEMON_TERMINAL_WAIT_CLOCK: TerminalWaitClock<'static> = TerminalWaitClock {
    now: &Instant::now,
    sleep: &sleep_daemon_wait_unless_cancelled,
};

/// Poll a known job until it reaches a terminal status within `budget`.
///
/// A lost daemon transport does not end the wait. The daemon persists the
/// job, so the observer reattaches through `reload_endpoint` and keeps polling
/// the same job id until the caller's budget runs out (#17376). The caller's
/// budget bounds the wait, not a fixed reconnect window, because a gate job
/// can run far longer than any reconnect gap. The budget pauses only while the
/// daemon reports the job queued, never while the daemon is unreachable.
/// Authoritative answers, such as
/// an unknown job or a refused reattach, still end it at once.
pub(super) fn follow_daemon_job_to_terminal<Read, Reload>(
    mut endpoint: String,
    runner_job_id: &str,
    budget: Duration,
    cancelled: &dyn Fn() -> bool,
    mut read: Read,
    reload_endpoint: Reload,
    clock: TerminalWaitClock<'_>,
) -> Result<(Job, String)>
where
    Read: FnMut(&str) -> Result<Job>,
    Reload: Fn() -> Result<Option<String>>,
{
    let started = (clock.now)();
    let mut deadline = started + budget;
    let mut last_observed = started;
    let mut queued = false;
    let mut poll = TerminalPoll::Queued(Duration::ZERO);
    loop {
        if cancelled() {
            return Err(daemon_terminal_wait_cancelled_error(runner_job_id));
        }
        let observed = (clock.now)();
        if queued {
            deadline += observed.duration_since(last_observed);
        }
        last_observed = observed;
        match read(&endpoint) {
            Ok(job) if job.status.is_terminal() => return Ok((job, endpoint)),
            Ok(job) => {
                // Admission has no execution deadline: the budget pauses while
                // the job is queued, so a queued Cook keeps its durable place
                // until capacity clears or its owner cancels it.
                queued = job.status == JobStatus::Queued;
            }
            Err(error) if daemon_poll_transport_was_lost(&error) => {
                // An unreachable daemon is not a queued job. The budget runs
                // again, so a runner whose daemon is gone ends the wait
                // instead of holding a queued job's place forever (#18197).
                queued = false;
                if (clock.now)() >= deadline {
                    let mut surfaced = error;
                    surfaced.retryable = Some(true);
                    return Err(surfaced.with_hint(format!(
                        "Lost contact with the runner daemon while polling job `{runner_job_id}` until the {:.0}s budget ran out; the remote job may still be in flight. Reconnect with `homeboy runner connect <runner-id>` and inspect `homeboy runner job logs <runner-id> {runner_job_id}`.",
                        budget.as_secs_f64()
                    )));
                }
                match reload_endpoint() {
                    Ok(Some(refreshed)) => endpoint = refreshed,
                    Ok(None) => {}
                    Err(reload_error) if reattach_failure_is_transient(&reload_error) => {}
                    Err(reload_error) => return Err(reload_error),
                }
                let remaining = deadline.saturating_duration_since((clock.now)());
                if (clock.sleep)(DAEMON_POLL_RETRY_BACKOFF.min(remaining), cancelled) {
                    return Err(daemon_terminal_wait_cancelled_error(runner_job_id));
                }
                // Read once more even if reload used up the budget: it may
                // have recovered the terminal result, not just the endpoint.
                continue;
            }
            Err(error) => return Err(error),
        }
        let now = (clock.now)();
        if now >= deadline {
            return Err(daemon_terminal_wait_deadline_error(
                runner_job_id,
                now - started,
                budget,
            ));
        }
        let (next_poll, interval) = next_terminal_wait(poll, queued, now);
        poll = next_poll;
        // Never sleep past the deadline, and never sleep longer than the
        // cancellation slice in one go, so polling cannot delay a cancellation.
        if (clock.sleep)(interval.min(deadline - now), cancelled) {
            return Err(daemon_terminal_wait_cancelled_error(runner_job_id));
        }
    }
}

/// Whether a failed observation only lost sight of the job, so the job may
/// still be running on the runner. Running out of the wait budget is not a
/// lost observation: the job overran.
pub(crate) fn daemon_observation_was_lost(error: &Error) -> bool {
    reattach_failure_is_transient(error)
        && error.details.get("daemon_terminal_wait_timeout").is_none()
}

/// Resolve the daemon endpoint an observation starts from.
///
/// Staging observes many short daemon jobs in sequence, so a tunnel that drops
/// between two of them must not end the Cook: the remote job keeps running.
/// Start from the connected session when there is one; otherwise reattach the
/// job's owning daemon through the same reconnect path polling uses, retrying
/// inside the transient grace window (#16614).
pub(super) fn initial_observation_endpoint<Connected, Reload>(
    runner_id: &str,
    runner_job_id: &str,
    cancelled: &dyn Fn() -> bool,
    connected_endpoint: Connected,
    reload_endpoint: Reload,
) -> Result<String>
where
    Connected: Fn() -> Result<Option<String>>,
    Reload: Fn() -> Result<Option<String>>,
{
    match connected_endpoint() {
        Ok(Some(endpoint)) => return Ok(endpoint),
        Ok(None) => {}
        Err(error) if reattach_failure_is_transient(&error) => {}
        Err(error) => return Err(error),
    }
    let deadline = Instant::now() + DAEMON_POLL_TRANSIENT_GRACE;
    let mut backoff = DAEMON_POLL_RETRY_BACKOFF;
    loop {
        match reload_endpoint() {
            Ok(Some(endpoint)) => return Ok(endpoint),
            Ok(None) => {
                return Err(Error::internal_unexpected(format!(
                    "runner `{runner_id}` has no direct daemon endpoint for observation"
                )))
            }
            Err(error) if reattach_failure_is_transient(&error) => {
                if Instant::now() >= deadline {
                    let mut surfaced = error;
                    surfaced.retryable = Some(true);
                    return Err(surfaced.with_hint(format!(
                        "Could not reattach to runner `{runner_id}` within {}s; the remote job may still be in flight. Reconnect with `homeboy runner connect {runner_id}`.",
                        DAEMON_POLL_TRANSIENT_GRACE.as_secs()
                    )));
                }
            }
            Err(error) => return Err(error),
        }
        if sleep_daemon_wait_unless_cancelled(backoff, cancelled) {
            return Err(daemon_terminal_wait_cancelled_error(runner_job_id));
        }
        backoff = backoff.saturating_mul(2).min(DAEMON_POLL_MAX_RETRY_BACKOFF);
    }
}

pub(super) fn fetch_daemon_job_resilient_with_endpoint_reload<Reload>(
    client: &Client,
    local_url: &str,
    job_id: &str,
    reload_endpoint: Reload,
) -> Result<(Job, String)>
where
    Reload: Fn() -> Result<Option<String>>,
{
    daemon_read_resilient_with_endpoint_reload(
        local_url,
        |endpoint| fetch_daemon_job(client, endpoint, job_id),
        job_id,
        "polling",
        reload_endpoint,
    )
}

/// Repeat a daemon read through transient connection failures within the
/// grace window, reloading the endpoint when the session reconnects. The
/// read is retried from the same inputs, so a caller resuming from a cursor
/// (#13881 step 1) never loses or duplicates what it already observed.
fn daemon_read_resilient_with_endpoint_reload<T, Read, Reload>(
    local_url: &str,
    mut read: Read,
    job_id: &str,
    activity: &str,
    reload_endpoint: Reload,
) -> Result<(T, String)>
where
    Read: FnMut(&str) -> Result<T>,
    Reload: Fn() -> Result<Option<String>>,
{
    let transient_deadline = Instant::now() + DAEMON_POLL_TRANSIENT_GRACE;
    let mut backoff = DAEMON_POLL_RETRY_BACKOFF;
    let mut endpoint = local_url.to_string();
    loop {
        match read(&endpoint) {
            Ok(value) => return Ok((value, endpoint)),
            Err(err) => {
                if !daemon_poll_transport_was_lost(&err) {
                    return Err(err);
                }
                // Checked before the endpoint-change fast path below, so an
                // endpoint change retries immediately and skips the backoff
                // but cannot extend the grace window: a `reload_endpoint` that
                // alternates between two endpoints still hits this deadline.
                if Instant::now() >= transient_deadline {
                    let mut surfaced = err;
                    surfaced.retryable = surfaced.retryable.or(Some(true));
                    return Err(surfaced.with_hint(format!(
                        "Lost contact with the runner daemon while {activity} job `{job_id}` for longer than {}s; the remote job may still be in flight. Reconnect with `homeboy runner connect <runner-id>` and inspect `homeboy runner job logs <runner-id> {job_id}`.",
                        DAEMON_POLL_TRANSIENT_GRACE.as_secs()
                    )));
                }
                // A reattach that cannot reach the daemon yet, or that waited
                // out a contended controller lock, leaves the transport loss
                // unresolved; keep retrying inside the grace window rather
                // than letting the first failed reconnect end it.
                match reload_endpoint() {
                    Ok(Some(refreshed_endpoint)) if refreshed_endpoint != endpoint => {
                        endpoint = refreshed_endpoint;
                        continue;
                    }
                    Ok(_) => {}
                    Err(reload_err) if reattach_failure_is_transient(&reload_err) => {}
                    Err(reload_err) => return Err(reload_err),
                }
                std::thread::sleep(backoff);
                backoff = backoff.saturating_mul(2).min(DAEMON_POLL_MAX_RETRY_BACKOFF);
            }
        }
    }
}
pub(super) fn daemon_poll_transport_was_lost(error: &Error) -> bool {
    error.code == ErrorCode::RunnerControllerDisconnected
        || matches!(
            error
                .details
                .pointer("/daemon_transport_error/kind")
                .and_then(Value::as_str),
            Some("connect" | "timeout" | "request" | "body_decode")
        )
}

/// Failed reattachment is not an authoritative job outcome. In particular,
/// a generation mismatch must never terminalize an already admitted job.
fn reattach_failure_is_transient(error: &Error) -> bool {
    daemon_poll_transport_was_lost(error)
        || error.retryable == Some(true)
        || crate::connection::TransportFailure::of(error)
            == Some(crate::connection::TransportFailure::IdentityMismatch)
}

/// A foreground follow owns only its replacement tunnel, not the persisted
/// session's tunnel. The follow stays on the daemon that accepted the job, so
/// a reconnect never silently switches it to a newly published generation.
/// The one hand-off is to a successor that re-adopted this exact job or
/// settled it: an in-place restart (`refresh-homeboy`, possibly by another
/// controller sharing the host daemon, #18063) stops the accepting lease, and
/// the restarted daemon on the same state directory either takes the job under
/// its own lease or records its terminal outcome (for example a job stopped
/// between reservation and spawn).
struct JobOwnerTransport {
    owner: std::cell::RefCell<Option<RunnerSession>>,
    temporary: std::cell::RefCell<Option<RunnerSession>>,
}

impl JobOwnerTransport {
    fn new(owner: Option<&RunnerSession>) -> Self {
        Self {
            owner: std::cell::RefCell::new(owner.cloned()),
            temporary: std::cell::RefCell::new(None),
        }
    }

    fn reload(&self, runner_id: &str, client: &Client, job_id: &str) -> Result<Option<String>> {
        if self.owner.borrow().is_none() {
            return refreshed_daemon_endpoint(runner_id);
        }
        self.reopen(|owner| crate::connection::reattach_job_owner(runner_id, owner))
            .or_else(|mut error| {
                // Whatever stopped the accepting lease, the job-lease check
                // below is what makes following the successor safe. Until a
                // successor reports the job, a failed reattach is lost
                // contact, not a job outcome: keep polling inside the grace
                // window while a restart is still bringing the daemon up.
                error.retryable = Some(true);
                self.follow_readopting_successor(
                    job_id,
                    || crate::lab_selection::current_daemon_session(runner_id),
                    |endpoint| {
                        let job = fetch_daemon_job(client, endpoint, job_id)?;
                        Ok((job.daemon_lease_id, job.status.is_terminal()))
                    },
                )
                .ok()
                .flatten()
                .map(Some)
                .ok_or(error)
            })
    }

    /// Hand the follow to the runner's current daemon only when that daemon
    /// reports this job under its own lease (it re-adopted the job) or reports
    /// the job terminal (its outcome is settled and only needs reading).
    fn follow_readopting_successor(
        &self,
        job_id: &str,
        current: impl FnOnce() -> Result<RunnerSession>,
        job_state: impl FnOnce(&str) -> Result<(Option<String>, bool)>,
    ) -> Result<Option<String>> {
        let successor = current()?;
        let owner_lease = self
            .owner
            .borrow()
            .as_ref()
            .and_then(|owner| owner.remote_daemon_lease_id.clone());
        let (Some(lease), Some(endpoint)) = (
            successor.remote_daemon_lease_id.clone(),
            successor.local_url.clone(),
        ) else {
            return Ok(None);
        };
        if Some(&lease) == owner_lease.as_ref() {
            return Ok(None);
        }
        let (job_lease, terminal) = job_state(&endpoint)?;
        if !terminal && job_lease.as_ref() != Some(&lease) {
            return Ok(None);
        }
        homeboy_core::log_status!(
            "runner",
            "job {job_id} was re-adopted or settled by restarted daemon lease {lease}; following it"
        );
        // The successor's tunnel is the persisted session's; only the
        // follow's own temporary tunnel is closed.
        if let Some(previous) = self.temporary.replace(None) {
            crate::connection::close_transport(&previous);
        }
        *self.owner.borrow_mut() = Some(successor);
        Ok(Some(endpoint))
    }

    fn reopen(
        &self,
        open: impl FnOnce(&RunnerSession) -> Result<RunnerSession>,
    ) -> Result<Option<String>> {
        let owner = self.owner.borrow().clone().expect("admitted job owner");
        let session = open(&owner)?;
        let endpoint = session.local_url.clone();
        if let Some(previous) = self.temporary.replace(Some(session)) {
            crate::connection::close_transport(&previous);
        }
        Ok(endpoint)
    }
}

#[cfg(test)]
mod job_owner_transport_tests {
    use super::*;

    #[test]
    fn follow_keeps_the_accepted_generation_across_tunnel_reloads() {
        let owner = crate::test_support::direct_ssh_session("lease-old");
        let follow = JobOwnerTransport::new(Some(&owner));
        for port in [4321, 4322] {
            let endpoint = follow
                .reopen(|captured| {
                    assert_eq!(
                        captured.remote_daemon_lease_id,
                        owner.remote_daemon_lease_id
                    );
                    assert_eq!(
                        captured.homeboy_build_identity,
                        owner.homeboy_build_identity
                    );
                    let mut tunnel = captured.clone();
                    tunnel.local_url = Some(format!("http://127.0.0.1:{port}"));
                    tunnel.tunnel_pid = None;
                    Ok(tunnel)
                })
                .unwrap();
            assert_eq!(endpoint, Some(format!("http://127.0.0.1:{port}")));
        }
        let failed = follow.reopen(|_| {
            Err(Error::internal_unexpected(
                "generation temporarily unavailable",
            ))
        });
        assert!(failed.is_err());
        assert_eq!(
            follow
                .temporary
                .borrow()
                .as_ref()
                .unwrap()
                .local_url
                .as_deref(),
            Some("http://127.0.0.1:4322")
        );
        assert_eq!(
            follow
                .owner
                .borrow()
                .as_ref()
                .unwrap()
                .remote_daemon_lease_id
                .as_deref(),
            Some("lease-old")
        );
    }

    #[test]
    fn follow_moves_only_to_a_successor_that_readopted_or_settled_the_job() {
        let owner = crate::test_support::direct_ssh_session("lease-old");
        let mut successor = crate::test_support::direct_ssh_session("lease-new");
        successor.local_url = Some("http://127.0.0.1:5555".to_string());
        // (lease and terminality the successor reports for the job, expected endpoint)
        for (job_lease, terminal, adopted) in [
            (None, false, None),
            (Some("lease-old"), false, None),
            (Some("lease-new"), false, Some("http://127.0.0.1:5555")),
            (Some("lease-old"), true, Some("http://127.0.0.1:5555")),
        ] {
            let follow = JobOwnerTransport::new(Some(&owner));
            let endpoint = follow
                .follow_readopting_successor(
                    "job",
                    || Ok(successor.clone()),
                    |_| Ok((job_lease.map(str::to_string), terminal)),
                )
                .unwrap();
            assert_eq!(endpoint.as_deref(), adopted);
            let followed = follow
                .owner
                .borrow()
                .clone()
                .unwrap()
                .remote_daemon_lease_id;
            let expected = if adopted.is_some() {
                "lease-new"
            } else {
                "lease-old"
            };
            assert_eq!(followed.as_deref(), Some(expected));
        }
    }
}

impl Drop for JobOwnerTransport {
    fn drop(&mut self) {
        if let Some(session) = self.temporary.get_mut().take() {
            crate::connection::close_transport(&session);
        }
    }
}

pub(super) fn refreshed_daemon_endpoint(runner_id: &str) -> Result<Option<String>> {
    let session = super::super::connection::ensure_transport(
        runner_id,
        super::super::connection::TransportLifetime::Persisted,
    )?;
    if session.mode != crate::RunnerTunnelMode::DirectSsh {
        return Ok(None);
    }
    let Some(local_url) = session.local_url else {
        return Ok(None);
    };
    Ok(Some(local_url))
}

pub(super) fn fetch_daemon_events(
    client: &Client,
    local_url: &str,
    job_id: &str,
) -> Result<Vec<JobEvent>> {
    let data = daemon_get(client, local_url, &format!("/jobs/{job_id}/events"))?;
    let body = canonical_daemon_body(&data, "daemon job events response")?;
    serde_json::from_value(body["events"].clone()).map_err(|err| {
        Error::internal_json(err.to_string(), Some("parse daemon job events".to_string()))
    })
}

/// One versioned watch read of a job's durable event log from a cursor
/// (#13881 step 1), served by the read-only `GET /jobs/:id/watch` route.
///
/// A typed in-band failure (unknown job, a runner without standing) becomes a
/// non-retryable error carrying its HTTP status, so the resilience layer
/// treats it as an authoritative answer rather than a transport drop.
fn fetch_daemon_watch(
    client: &Client,
    local_url: &str,
    job_id: &str,
    after_sequence: u64,
) -> Result<RunnerApiWatchResponse> {
    let path = format!("/jobs/{job_id}/watch?after_sequence={after_sequence}");
    let data = daemon_get(client, local_url, &path)?;
    let body = canonical_daemon_body(&data, "daemon job watch response")?;
    let response: RunnerApiWatchResponse = serde_json::from_value(body["response"].clone())
        .map_err(|err| {
            Error::internal_json(
                err.to_string(),
                Some("parse daemon job watch response".to_string()),
            )
        })?;
    if response.job_id != job_id {
        return Err(Error::internal_unexpected(format!(
            "runner daemon returned a watch page for job `{}` while following job `{job_id}`",
            response.job_id
        )));
    }
    if let Some(failure) = response.failure.as_ref() {
        let http_status = match failure.code {
            RunnerApiOperationFailureCode::JobNotFound => 404,
            _ => 400,
        };
        let mut error = Error::new(
            ErrorCode::InternalUnexpected,
            format!(
                "runner daemon refused to watch job `{job_id}`: {}",
                failure.message
            ),
            json!({
                "http_status": http_status,
                "path": path,
                "watch_failure": {
                    "code": failure.code,
                    "message": failure.message,
                },
            }),
        );
        error.retryable = Some(false);
        return Err(error);
    }
    Ok(response)
}

/// Watch a job's event log with the same transient-grace and endpoint-reload
/// resilience as the job poll. The read repeats from the same cursor after a
/// dropped connection, so a resume never loses, duplicates, or reorders
/// events (#13881 step 2).
pub(super) fn fetch_daemon_watch_resilient_with_endpoint_reload<Reload>(
    client: &Client,
    local_url: &str,
    job_id: &str,
    after_sequence: u64,
    reload_endpoint: Reload,
) -> Result<(RunnerApiWatchResponse, String)>
where
    Reload: Fn() -> Result<Option<String>>,
{
    daemon_read_resilient_with_endpoint_reload(
        local_url,
        |endpoint| fetch_daemon_watch(client, endpoint, job_id, after_sequence),
        job_id,
        "watching",
        reload_endpoint,
    )
}

/// Terminality a watch page projects onto the followed job.
fn watch_terminal_status(response: &RunnerApiWatchResponse) -> Option<JobStatus> {
    if !response.terminal {
        return None;
    }
    match response.terminal_outcome {
        Some(RunnerApiWatchTerminalOutcome::Succeeded) => Some(JobStatus::Succeeded),
        Some(RunnerApiWatchTerminalOutcome::Failed) => Some(JobStatus::Failed),
        Some(RunnerApiWatchTerminalOutcome::Cancelled) => Some(JobStatus::Cancelled),
        // A terminal page without a typed outcome leaves the refreshed job
        // projection's status in place rather than inventing one.
        None => None,
    }
}

/// Upper bound on drain reads while assembling a terminal event log.
const WATCH_FOLLOW_DRAIN_LIMIT: usize = 256;

/// The controller-side cursor for one followed daemon job: the last sequence
/// read and whether a page has shown the end of a terminal job's log (#13881
/// step 2). The runner owns the event log, so a follow hands each page to its
/// caller and keeps nothing: a wait of any length holds one page (#20421).
#[derive(Default)]
pub(super) struct DaemonWatchFollow {
    pub(super) cursor: u64,
    complete: bool,
}

impl DaemonWatchFollow {
    /// Absorb one watch page and return its new events, in order. Events at
    /// or below the cursor are skipped, so a page repeated after a dropped
    /// connection never duplicates or reorders events.
    pub(super) fn absorb(
        &mut self,
        job_id: uuid::Uuid,
        response: &RunnerApiWatchResponse,
    ) -> Result<Vec<JobEvent>> {
        let mut events = Vec::new();
        for watched in &response.events {
            if watched.sequence <= self.cursor {
                continue;
            }
            let kind: JobEventKind =
                serde_json::from_value(json!(watched.kind)).map_err(|err| {
                    Error::internal_json(
                        err.to_string(),
                        Some("parse watched daemon job event kind".to_string()),
                    )
                })?;
            events.push(JobEvent {
                job_id,
                kind,
                sequence: watched.sequence,
                timestamp_ms: watched.timestamp_ms,
                message: watched.message.clone(),
                data: watched.data.clone(),
            });
            self.cursor = watched.sequence;
        }
        self.cursor = self.cursor.max(response.next_sequence);
        self.complete |= response.terminal;
        Ok(events)
    }

    /// Read a terminal job's whole event log from the runner, once, paging
    /// until a page reports the end of the log. Paths that learn terminality
    /// outside a watch tick (the agent-task lifecycle short-circuit,
    /// wait-timeout cancellation) still require the runner's terminal end.
    pub(super) fn terminal_log<Reload>(
        client: &Client,
        local_url: &str,
        job_id: &str,
        reload_endpoint: Reload,
    ) -> Result<(Vec<JobEvent>, String)>
    where
        Reload: Fn() -> Result<Option<String>>,
    {
        let job_uuid = uuid::Uuid::parse_str(job_id).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("parse followed daemon job id".to_string()),
            )
        })?;
        let mut follow = Self::default();
        let mut events = Vec::new();
        let mut endpoint = local_url.to_string();
        for _ in 0..WATCH_FOLLOW_DRAIN_LIMIT {
            let (response, refreshed) = fetch_daemon_watch_resilient_with_endpoint_reload(
                client,
                &endpoint,
                job_id,
                follow.cursor,
                &reload_endpoint,
            )?;
            endpoint = refreshed;
            events.extend(follow.absorb(job_uuid, &response)?);
            if follow.complete {
                return Ok((events, endpoint));
            }
        }
        Err(Error::internal_unexpected(format!(
            "runner daemon never reported the end of the event log for job `{job_id}`"
        )))
    }
}

pub(super) fn daemon_job_context_error(
    runner_id: &str,
    job_id: &str,
    persisted_run_id: Option<&str>,
    err: Error,
) -> Error {
    let runner_exec_prefix = format!("homeboy runner exec {runner_id} --");
    let runner_runs_list =
        format!("{runner_exec_prefix} homeboy runs list --status running --limit 20");
    let runner_job_logs = format!("homeboy runner job logs {runner_id} {job_id} --follow");
    let runner_job_cancel = format!("homeboy runner job cancel {runner_id} {job_id}");
    let runner_run_show = format!("{runner_exec_prefix} homeboy runs show <run-id>");
    let runner_run_evidence = format!("{runner_exec_prefix} homeboy runs evidence <run-id>");
    let runner_run_artifacts = format!("{runner_exec_prefix} homeboy runs artifacts <run-id>");
    let persisted_run_show = persisted_run_id.map(|run_id| format!("homeboy runs show {run_id}"));
    let persisted_run_evidence =
        persisted_run_id.map(|run_id| format!("homeboy runs evidence {run_id}"));
    let persisted_run_artifacts =
        persisted_run_id.map(|run_id| format!("homeboy runs artifacts {run_id}"));
    let source_code = err.code.as_str();
    let source_message = err.message;
    let source_details = err.details;
    let source_hints = err.hints;
    let mut with_context = Error::new(
        ErrorCode::RunnerControllerDisconnected,
        format!(
            "Lost contact with runner `{runner_id}` daemon while polling known job `{job_id}`: {source_message}"
        ),
        json!({
            "status": "recoverable_followup_required",
            "runner_id": runner_id,
            "job_id": job_id,
            "persisted_run_id": persisted_run_id,
            "reason": "daemon_job_poll_failed",
            "recovery": {
                "mode": "durable_runner_job",
                "job_logs": runner_job_logs,
                "job_cancel": runner_job_cancel,
                "runner_runs_list": runner_runs_list,
                "runner_run_show": runner_run_show,
                "runner_run_evidence": runner_run_evidence,
                "runner_run_artifacts": runner_run_artifacts,
                "persisted_run_show": persisted_run_show,
                "persisted_run_evidence": persisted_run_evidence,
                "persisted_run_artifacts": persisted_run_artifacts,
            },
            "source": {
                "code": source_code,
                "message": source_message,
                "details": source_details,
            },
        }),
    );
    with_context.hints = source_hints;
    for hint in lab_offload_handoff_hints(
        runner_id,
        None,
        job_id,
        persisted_run_id,
        DaemonJobHandoffState::InFlight,
        true,
    ) {
        with_context = with_context.with_hint(hint);
    }
    with_context.retryable = Some(true);
    with_context
}

#[allow(clippy::too_many_arguments)]
pub(super) fn terminal_runner_poll_failure(
    runner: &Runner,
    cwd: &str,
    command: &[String],
    job: &Job,
    transport: &str,
    path_materialization_plan: Option<&PathMaterializationPlan>,
    source_snapshot: &SourceSnapshot,
    _require_paths: &[String],
    persisted_run_id: Option<&str>,
    accepted_daemon_identity: Option<&str>,
    source: Error,
) -> Error {
    let job_id = job.id.to_string();
    // A controller-side daemon transport drop is NOT a terminal job failure:
    // the durable runner job is still executing remotely, and reconnecting can
    // resume observing it. Only terminalize when the poll failure is something
    // other than a recoverable transport drop (an authoritative "job gone" /
    // decode error the daemon actually returned). Otherwise keep the run
    // recoverable so a reconnect can pick it back up instead of reporting a
    // still-running job as failed (#7928).
    let transient_transport_drop =
        super::super::daemon_health::runner_daemon_health_failure(&source).is_some()
            || reattach_failure_is_transient(&source);
    let mut error = daemon_job_context_error(&runner.id, &job_id, persisted_run_id, source);
    crate::observation_health::record_observation_failure(
        &runner.id,
        crate::observation_health::CONTROLLER_DISCONNECTED,
        &error.message,
    );
    if transient_transport_drop {
        // `daemon_job_context_error` already marks this recoverable
        // (retryable, status: "recoverable_followup_required") with durable-job
        // resumption guidance; preserve that instead of forcing a terminal
        // failure.
        return error;
    }
    error.retryable = Some(false);
    error.details["status"] = Value::String("terminal_failure".to_string());
    error.details["reason"] = Value::String("runner_job_unobservable".to_string());
    let current_daemon_identity = super::super::status(&runner.id).ok().and_then(|status| {
        status
            .session
            .and_then(|session| session.homeboy_build_identity)
    });
    if let Some(transition) =
        daemon_identity_transition(accepted_daemon_identity, current_daemon_identity.as_deref())
    {
        error.details["daemon_identity_transition"] = transition;
    }

    let diagnostic = json!({
        "error_code": error.code.as_str(),
        "message": error.message.clone(),
        "details": error.details.clone(),
    });
    let mirror_run_id = match terminalize_mirrored_daemon_job(
        runner,
        cwd,
        command,
        job,
        persisted_run_id,
        &diagnostic,
    ) {
        Ok(run) => Some(run.id),
        Err(persistence_error) => {
            error = error.with_hint(format!(
                "Could not persist terminal controller diagnostics for runner job `{job_id}`: {}",
                persistence_error.message
            ));
            None
        }
    };
    let record = RunnerExecutionRecord::terminal(job_id.clone(), runner.id.clone(), transport, 1)
        .with_job_id(job_id.clone())
        .with_mirror_run_id(mirror_run_id.clone())
        .with_path_materialization_plan(path_materialization_plan.cloned())
        .with_orchestration_provenance(orchestration_target_provenance(
            runner,
            None,
            Some(source_snapshot),
            &[],
        ))
        .with_next_actions(runner_execution_next_actions(&runner.id, &job_id));
    if let Some(run_id) = mirror_run_id.as_deref() {
        if let Err(persistence_error) = ObservationStore::open_initialized().and_then(|store| {
            let mut run = store.get_run(run_id)?.ok_or_else(|| {
                Error::internal_unexpected("terminal controller mirror disappeared")
            })?;
            run.metadata_json["runner_execution_record"] =
                serde_json::to_value(&record).expect("runner execution record serializes");
            store.update_run_metadata(run_id, run.metadata_json)
        }) {
            error = error.with_hint(persistence_error.message);
        }
    }
    if let Some(run_id) = mirror_run_id {
        error.details["persisted_run_id"] = Value::String(run_id.clone());
        error = error.with_hint(format!(
            "Persisted terminal controller diagnostics as run `{run_id}`; inspect it with `homeboy runs show {run_id}`."
        ));
    }
    error
}

pub(super) fn daemon_identity_transition(
    accepted_identity: Option<&str>,
    current_identity: Option<&str>,
) -> Option<Value> {
    let (Some(from), Some(to)) = (accepted_identity, current_identity) else {
        return None;
    };
    (from != to).then(|| {
        json!({
            "status": "changed",
            "accepted_daemon_build_identity": from,
            "observed_daemon_build_identity": to,
        })
    })
}

/// The terminal transport error shape, used by the daemon's own result
/// delivery and by the handoff tests.
///
/// This carried `#[cfg(test)]` between #13140 and this commit, which broke
/// the non-test build. `cargo check --workspace --tests` cannot see that
/// class of mistake: with only test targets requested, the library is
/// compiled once under `cfg(test)` and the ordinary configuration is never
/// checked at all.
pub(super) fn lab_terminal_result_transport_error(
    runner: &Runner,
    cwd: &str,
    command: &[String],
    job: &Job,
    err: Error,
) -> Error {
    let job_id = job.id.to_string();
    let run_id = local_job_run_id(&runner.id, &job_id, &runner_exec_run_label(command));
    let mut error = Error::new(
        ErrorCode::RunnerLabTransportFailure,
        format!(
            "Lab offload runner `{}` daemon job `{job_id}` finished with status `{}`, but Homeboy could not retrieve or parse the daemon result report: {}. This is a Lab transport/reporting failure, not a remote command failure.",
            runner.id,
            job.status.as_str(),
            err.message
        ),
        json!({
            "runner_id": runner.id,
            "job_id": job_id,
            "persisted_run_id": run_id,
            "remote_cwd": cwd,
            "command": redact_argv(command),
            "job_status": job.status.as_str(),
            "source": err.details,
        }),
    );
    error.retryable = Some(true);
    for hint in lab_offload_handoff_hints(
        &runner.id,
        Some(cwd),
        &job_id,
        Some(&run_id),
        DaemonJobHandoffState::Terminal(job.status),
        true,
    ) {
        error = error.with_hint(hint);
    }
    error
        .with_hint(format!(
            "Recover the Lab result from persisted evidence instead of forcing local execution: `homeboy runs show {run_id}`, `homeboy runs evidence {run_id}`, and `homeboy runs artifacts {run_id}`."
        ))
        .with_hint(format!(
            "Inspect the daemon job report with `homeboy runner job logs {} {job_id}`.",
            runner.id
        ))
}

pub(crate) fn result_event_data(events: &[JobEvent]) -> Option<Value> {
    events
        .iter()
        .rev()
        .find(|event| matches!(event.kind, homeboy_core::api_jobs::JobEventKind::Result))
        .and_then(|event| event.data.clone())
}

/// Cancellation can terminalize queued work before a worker has emitted its
/// normal result event. Supply the equivalent non-success result locally so the
/// shared terminal evidence path can project the authoritative job snapshot.
pub(super) fn append_cancelled_result_if_absent(job: &Job, events: &mut Vec<JobEvent>) {
    let Some(reason) = cancellation_reason_line(job) else {
        return;
    };
    if result_event_data(events).is_some() {
        return;
    }
    events.push(JobEvent {
        sequence: events
            .last()
            .map(|event| event.sequence.saturating_add(1))
            .unwrap_or(1),
        job_id: job.id,
        kind: JobEventKind::Result,
        timestamp_ms: job.updated_at_ms,
        message: Some("runner job cancelled before producing a result".to_string()),
        data: Some(json!({
            "exit_code": 1,
            "stderr": reason,
        })),
    });
}

/// The operator-facing line naming why the runner cancelled `job`, or `None`
/// when the job was not cancelled. A cancelled command must say who stopped
/// it, not just that it stopped (#20221).
pub(super) fn cancellation_reason_line(job: &Job) -> Option<String> {
    (job.status == JobStatus::Cancelled).then(|| {
        format!(
            "runner job {} was cancelled: {}\n",
            job.id,
            job.stale_reason.as_deref().unwrap_or("no reason recorded")
        )
    })
}

pub(super) fn append_agent_task_lifecycle_workload_event(
    events: &mut Vec<JobEvent>,
    lab_runner_workload: Option<&LabRunnerWorkload>,
    runner_id: &str,
    runner_job_id: &str,
) -> Result<()> {
    let Some(result) = result_event_data(events) else {
        return Ok(());
    };
    let Some(event) = agent_task_run_plan_lifecycle_event_from_workload_result(
        lab_runner_workload,
        runner_id,
        runner_job_id,
        &result,
    )?
    else {
        return Ok(());
    };
    events.push(JobEvent {
        sequence: events
            .last()
            .map(|event| event.sequence.saturating_add(1))
            .unwrap_or(1),
        job_id: events
            .last()
            .map(|event| event.job_id)
            .unwrap_or_else(uuid::Uuid::nil),
        kind: homeboy_core::api_jobs::JobEventKind::Progress,
        timestamp_ms: events.last().map(|event| event.timestamp_ms).unwrap_or(0),
        message: Some("agent-task lifecycle event".to_string()),
        data: Some(json!({
            "schema": "homeboy/runner-workload-agent-task-lifecycle-event/v1",
            "agent_task_lifecycle_event": event,
        })),
    });
    Ok(())
}

/// The cook/dispatch counterpart of [`append_agent_task_lifecycle_workload_event`].
///
/// Extracts the dispatch handoff on the side that owns the output, gated by the
/// workload's `agent_task.handoff_mirror_policy`, and republishes it as a typed
/// event carrying the workload's run id. The controller mirrors from this event
/// instead of rescanning stdout/stderr (#7530).
///
/// Infallible on purpose: a missing or unrecognized handoff is not a job
/// failure, it just means the controller's retained output fallback runs. This
/// is the opposite of the run-plan path, where a malformed aggregate is a hard
/// error because the controller has no other source for it.
pub(super) fn append_agent_task_dispatch_handoff_workload_event(
    events: &mut Vec<JobEvent>,
    lab_runner_workload: Option<&LabRunnerWorkload>,
    runner_id: &str,
    runner_job_id: &str,
) {
    let Some(result) = result_event_data(events) else {
        return;
    };
    let Some(event) =
        crate::agent_task_handoff_event::agent_task_dispatch_handoff_event_from_workload_result(
            lab_runner_workload,
            runner_id,
            runner_job_id,
            &result,
        )
    else {
        return;
    };
    events.push(JobEvent {
        sequence: events
            .last()
            .map(|event| event.sequence.saturating_add(1))
            .unwrap_or(1),
        job_id: events
            .last()
            .map(|event| event.job_id)
            .unwrap_or_else(uuid::Uuid::nil),
        kind: homeboy_core::api_jobs::JobEventKind::Progress,
        timestamp_ms: events.last().map(|event| event.timestamp_ms).unwrap_or(0),
        message: Some("agent-task dispatch handoff".to_string()),
        data: Some(
            crate::agent_task_handoff_event::agent_task_dispatch_handoff_workload_event_payload(
                &event,
            ),
        ),
    });
}

/// Stream + metric fields derived from a runner job's terminal result event.
pub(super) struct RunnerJobResultFields {
    pub(super) result: Value,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) metrics: Option<RunnerResourceMetrics>,
    pub(super) capture: Option<CommandCaptureMetadata>,
    pub(super) exit_code: i32,
}

/// Extract the terminal result payload from a runner job's events and derive
/// the redacted streams, metrics, and exit code (#5067).
pub(super) fn runner_job_result_fields(
    events: &[JobEvent],
    job_status: JobStatus,
    redaction_env: &HashMap<String, String>,
    redaction_secret_env_names: &[String],
) -> RunnerJobResultFields {
    let result = result_event_data(events).unwrap_or_else(|| json!({}));
    let (stdout, stderr) = redact_runner_exec_streams(
        string_field(&result, "stdout"),
        string_field(&result, "stderr"),
        redaction_env,
        redaction_secret_env_names,
    );
    let metrics = result
        .get("metrics")
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let capture = result
        .get("capture")
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    // The terminal snapshot is authoritative when cancellation races a worker
    // result. Keep that result intact for evidence and validation, but never
    // report a cancelled job as a successful command.
    let exit_code = if job_status == JobStatus::Cancelled {
        1
    } else {
        result
            .get("exit_code")
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok())
            .unwrap_or_else(|| {
                if job_status == JobStatus::Succeeded {
                    0
                } else {
                    1
                }
            })
    };
    RunnerJobResultFields {
        result,
        stdout,
        stderr,
        metrics,
        capture,
        exit_code,
    }
}
