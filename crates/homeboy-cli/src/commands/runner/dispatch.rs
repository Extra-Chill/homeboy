use homeboy::core::observation::{ObservationStore, RunStatus};
use homeboy::core::server::RunnerSettings;
use homeboy::runner::runners::{self as runner, RunnerExecOutput};
use serde_json::Value;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use super::super::output_runtime::{CommandPresentation, CommandRun};
use super::super::CmdResult;
use super::broker::run_broker;
use super::cli::{RunnerArgs, RunnerCommand, RunnerServiceCommand};
use super::exec::{execute, RunnerExecInput};
use super::jobs::RunnerJobCommandOutput;
use super::registry::{add, connect, enable, list, remove, set, show, RunnerAddInput};
use super::types::{RecipeRunProvidersOutput, RunnerCommandOutput, RunnerEnvOutput, RunnerOutput};
use super::{
    doctor, env as env_mod, jobs, lifecycle, policy, refresh_plan, registry, status as status_mod,
    workspace,
};

fn record_runner_intervention(
    id: &str,
    command: &str,
    reason: Option<&str>,
) -> homeboy::core::Result<()> {
    homeboy::core::observation::store::record_intervention(
        &ObservationStore::open_initialized()?,
        &format!("runner:{id}"),
        command,
        reason,
    )
}

pub fn run(args: RunnerArgs) -> CmdResult<RunnerCommandOutput> {
    match args.command {
        RunnerCommand::SourcePackage { path } => {
            let verdict =
                homeboy::runner::runner_staging_operation::scan_source_package(&path).verdict;
            let exit_code = i32::from(!verdict.valid);
            Ok((
                RunnerCommandOutput::SourcePackage {
                    source_package: Box::new(verdict),
                },
                exit_code,
            ))
        }
        RunnerCommand::Add {
            json,
            skip_existing,
            id,
            kind,
            server,
            workspace_root,
            homeboy_path,
            daemon,
            concurrency_limit,
            runner_exec_wait_timeout_secs,
            cancel_on_wait_timeout,
            artifact_policy,
        } => map_registry(add(RunnerAddInput {
            json,
            skip_existing,
            id,
            kind,
            server,
            workspace_root,
            settings: RunnerSettings {
                homeboy_path,
                daemon,
                concurrency_limit,
                runner_exec_wait_timeout_secs,
                cancel_on_wait_timeout,
                artifact_policy,
                ..RunnerSettings::default()
            },
        })),
        RunnerCommand::Enable {
            server_id,
            workspace_root,
            homeboy_path,
            daemon,
            concurrency_limit,
            runner_exec_wait_timeout_secs,
            cancel_on_wait_timeout,
            artifact_policy,
        } => map_registry(enable(
            &server_id,
            workspace_root,
            RunnerSettings {
                homeboy_path,
                daemon,
                concurrency_limit,
                runner_exec_wait_timeout_secs,
                cancel_on_wait_timeout,
                artifact_policy,
                ..RunnerSettings::default()
            },
        )),
        RunnerCommand::List { full } => list(full)
            .map(|(output, exit_code)| (RunnerCommandOutput::List(Box::new(output)), exit_code)),
        RunnerCommand::Show { id } => {
            show(&id).map(|(output, code)| (RunnerCommandOutput::Show(Box::new(output)), code))
        }
        RunnerCommand::Set { args } => map_registry(set(args)),
        RunnerCommand::Trust {
            runner_id,
            projects,
            commands,
            allow_raw_exec,
            allow_homeboy_convergence,
            workspace_roots,
            artifact_policy,
            peers,
            fingerprints,
        } => map_registry(policy::update(
            &runner_id,
            policy::RunnerPolicyPatch {
                accepted_peer_ids: peers,
                accepted_peer_fingerprints: fingerprints,
                allowed_projects: projects,
                allowed_commands: commands,
                allow_raw_exec,
                allow_homeboy_convergence,
                workspace_roots,
                artifact_policy,
            },
            "runner.trust",
        )),
        RunnerCommand::Pair {
            runner_id,
            peers,
            fingerprints,
            projects,
            workspace_roots,
            allow_raw_exec,
            allow_homeboy_convergence,
        } => map_registry(policy::update(
            &runner_id,
            policy::RunnerPolicyPatch::pair(
                peers,
                fingerprints,
                projects,
                allow_raw_exec,
                allow_homeboy_convergence,
                workspace_roots,
            ),
            "runner.pair",
        )),
        RunnerCommand::Remove { id } => map_registry(remove(&id)),
        RunnerCommand::Doctor {
            runner_id,
            path,
            required_extensions,
            required_tools,
            required_egress,
            scope,
            repair,
            full,
            reason,
        } => {
            let id = super::selection::resolve(runner_id)?;
            let result = doctor::run_with_options(
                &id,
                doctor::RunnerDoctorOptions {
                    path,
                    extensions: required_extensions,
                    required_tools,
                    required_egress,
                    agent_backend: None,
                    agent_selector: None,
                    scope: scope.into(),
                    repair,
                },
            );
            if let Ok((report, _)) = &result {
                if report.repairs.iter().any(|step| {
                    step.status == doctor::RunnerDoctorStatus::Ok && !step.commands.is_empty()
                }) {
                    record_runner_intervention(&id, "runner doctor", reason.as_deref())?;
                }
            }
            map_doctor(result, full)
        }
        RunnerCommand::Preflight { request } => Ok((
            RunnerCommandOutput::Preflight(Box::new(runner::placement_readiness(
                &serde_json::from_str(&request).map_err(|error| {
                    homeboy::core::Error::validation_invalid_argument(
                        "request",
                        format!("invalid PlacementReadinessRequest JSON: {error}"),
                        None,
                        None,
                    )
                })?,
            )?)),
            0,
        )),
        RunnerCommand::Connect {
            id,
            adopt_live_lease,
            expected_live_pid,
            reason,
        } => {
            let id = super::selection::resolve(id)?;
            let before = runner::persisted_statuses()?
                .into_iter()
                .find(|session| session.runner_id == id);
            let result = connect(
                &id,
                registry::RunnerConnectInput {
                    adopt_live_lease,
                    expected_live_pid,
                },
            )?;
            if result.1 == 0 && !before.as_ref().is_some_and(|session| session.connected) {
                record_runner_intervention(&id, "runner connect", reason.as_deref())?;
            }
            map_registry(Ok(result))
        }
        RunnerCommand::Restart { id, reason } => {
            let id = super::selection::resolve(id)?;
            let disconnected = registry::disconnect(&id, false)?;
            let mutated = matches!(&disconnected.0.extra.connection, Some(super::types::RunnerConnectionOutput::Disconnect(report)) if report.disconnected);
            if mutated {
                record_runner_intervention(&id, "runner restart", reason.as_deref())?;
            }
            if disconnected.1 != 0 {
                return map_registry(Ok(disconnected));
            }
            let result = connect(
                &id,
                registry::RunnerConnectInput {
                    adopt_live_lease: None,
                    expected_live_pid: None,
                },
            )?;
            if !mutated && result.1 == 0 {
                record_runner_intervention(&id, "runner restart", reason.as_deref())?;
            }
            map_registry(Ok(result))
        }
        RunnerCommand::Inventory { id } => map_registry(Ok((
            RunnerOutput {
                command: "runner.inventory".to_string(),
                id: Some(id.clone()),
                extra: super::types::RunnerExtra {
                    inventory: Some(runner::disk_inventory(&id)?),
                    ..Default::default()
                },
                ..Default::default()
            },
            0,
        ))),
        RunnerCommand::Status { id, full } => map_registry(status_mod::status(id.as_deref(), full)),
        RunnerCommand::PeerSessions { id, cursor, apply } => map_registry(Ok((
            RunnerOutput {
                command: "runner.peer_sessions".to_string(),
                id: Some(id.clone()),
                extra: super::types::RunnerExtra {
                    peer_session_maintenance: Some(runner::peer_session_maintenance(
                        &id,
                        cursor.as_deref(),
                        apply,
                    )?),
                    ..Default::default()
                },
                ..Default::default()
            },
            0,
        ))),
        RunnerCommand::Reconcile { id, attest_absent } => {
            map_registry(status_mod::reconcile(&id, attest_absent))
        }
        RunnerCommand::Disconnect {
            id,
            local_recovery,
            reason,
        } => {
            let id = super::selection::resolve(id)?;
            let result = registry::disconnect(&id, local_recovery)?;
            if matches!(&result.0.extra.connection, Some(super::types::RunnerConnectionOutput::Disconnect(report)) if report.disconnected)
            {
                record_runner_intervention(&id, "runner disconnect", reason.as_deref())?;
            }
            map_registry(Ok(result))
        }
        RunnerCommand::RefreshHomeboy {
            runner_id,
            select,
            git_ref,
            allow_downgrade,
            dry_run,
            full: _,
        } => {
            let options = runner::HomeboyBinaryRefreshOptions {
                runner_id,
                mode: match select {
                    Some(binary_path) => runner::HomeboyBinaryRefreshMode::Select { binary_path },
                    None => runner::HomeboyBinaryRefreshMode::Materialize,
                },
                git_ref,
                allow_downgrade,
                dry_run,
            };
            let runner_id = options.runner_id.clone();
            let progress = RefreshProgress::admit(&runner_id, &options)?;
            let result = runner::refresh_homeboy_binary(options);
            let admission = progress.finish();
            map_refresh_homeboy_with_admission(result, admission)
        }
        RunnerCommand::DevSync {
            runner_id,
            homeboy_source,
            homeboy_binary,
            extensions,
            reconnect,
            dry_run,
        } => map_dev_sync(runner::runner_dev_sync(runner::RunnerDevSyncOptions {
            runner_id,
            homeboy_source,
            homeboy_binary,
            extensions,
            reconnect,
            dry_run,
        })),
        RunnerCommand::CachePrune {
            runner_id,
            mutation,
            min_age_hours,
        } => map_cache_prune(runner::prune_homeboy_binary_cache(
            &runner_id,
            runner::RunnerBinaryCachePruneOptions {
                apply: mutation.is_apply(),
                // One named age floor shared with `homeboy cleanup --include
                // runner-binary-caches` (#10316).
                min_age_hours: min_age_hours
                    .unwrap_or(homeboy::core::cleanup::RUNNER_MIN_AGE_HOURS),
            },
        )),
        RunnerCommand::Reserve {
            id,
            quiet_below,
            window,
            wait_timeout,
            reason,
            release,
        } => {
            let value = homeboy::runner::reserve(
                &id,
                &serde_json::json!({"quiet_below": quiet_below, "window": window, "wait_timeout": wait_timeout, "reason": reason, "release": release}),
            )?;
            let entity = runner::load(&id)?;
            map_registry(Ok((
                RunnerOutput {
                    command: "runner.reserve".into(),
                    id: Some(entity.id.clone()),
                    entity: Some(entity),
                    extra: super::types::RunnerExtra {
                        inventory: Some(value),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                0,
            )))
        }
        RunnerCommand::Exec(args) => map_execution(execute(args.into())),
        RunnerCommand::RecipeProviders => Ok((
            RunnerCommandOutput::RecipeRunProviders(Box::new(RecipeRunProvidersOutput {
                variant: "recipe_run_providers",
                command: "list",
                providers: super::recipe_run::recipe_run_provider_inventory()?,
            })),
            0,
        )),
        RunnerCommand::RecipeRun {
            runner_id,
            provider,
            sync_workspace,
            recipe,
            artifacts,
            run_id,
        } => map_execution(super::recipe_run::recipe_run(
            &runner_id,
            &provider,
            sync_workspace,
            recipe,
            artifacts,
            run_id,
        )),
        RunnerCommand::Plan { id } => {
            let plan = homeboy::runner::remote_lifecycle_plan(&id)?;
            Ok((
                RunnerCommandOutput::LifecyclePlan(Box::new(serde_json::json!({
                    "command": "runner.plan",
                    "runner_id": id,
                    "plan": plan,
                }))),
                0,
            ))
        }
        RunnerCommand::Env { id, keys } => map_env(env_mod::env(&id, &keys)),
        RunnerCommand::Lifecycle {
            runner_id,
            workspace,
            job_id,
            run_id,
            status,
            exit_code,
        } => lifecycle::lifecycle(runner_id, workspace, job_id, run_id, status, exit_code).map(
            |(output, exit_code)| (RunnerCommandOutput::Lifecycle(Box::new(output)), exit_code),
        ),
        RunnerCommand::Job { command } => map_job(jobs::job(command)),
        RunnerCommand::Workspace { command } => {
            workspace::run(command).map(|(output, exit_code)| {
                (RunnerCommandOutput::Workspace(Box::new(output)), exit_code)
            })
        }
        RunnerCommand::RefreshPlan(args) => refresh_plan::refresh_plan(args)
            .map(|output| (RunnerCommandOutput::RefreshPlan(Box::new(output)), 0)),
        RunnerCommand::Broker { command } => {
            run_broker(command).map(|output| (RunnerCommandOutput::Broker(Box::new(output)), 0))
        }
        RunnerCommand::Service { command } => {
            let (command, report) = match command {
                RunnerServiceCommand::Install { runner_id } => (
                    "runner.service.install",
                    homeboy::runner::install_runner_service(&runner_id)?,
                ),
                RunnerServiceCommand::Status { runner_id } => (
                    "runner.service.status",
                    homeboy::runner::runner_service_status(&runner_id)?,
                ),
                RunnerServiceCommand::Repoint {
                    binary,
                    startup_token,
                    env,
                } => (
                    "runner.service.repoint",
                    homeboy::runner::repoint_local_runner_service(&binary, &startup_token, &env)?,
                ),
            };
            Ok((
                RunnerCommandOutput::Service(Box::new(super::types::RunnerServiceOutput {
                    variant: "runner_service",
                    command,
                    report,
                })),
                0,
            ))
        }
    }
}

pub(crate) fn run_command_output(args: RunnerArgs) -> CommandRun {
    if !crate::commands::utils::response::human_output() {
        crate::commands::utils::tty::status("homeboy is working...");
    }

    match args.command {
        RunnerCommand::Exec(args) => {
            let json = args.json;
            run_exec_command(args.into(), json)
        }
        RunnerCommand::Status { id, full } if crate::commands::utils::response::human_output() => {
            match status_mod::status(id.as_deref(), full || id.is_none()) {
                Ok((output, code)) => {
                    let text = status_mod::render_human_status(&output);
                    let (json, _) = crate::commands::utils::response::map_cmd_result_to_json(
                        map_registry(Ok((output, code))),
                    );
                    CommandRun::from_raw_stdout("runner", Ok(text), code, Some(json))
                }
                Err(error) => {
                    let (json, code) = crate::commands::utils::response::map_cmd_result_to_json::<
                        RunnerCommandOutput,
                    >(Err(error));
                    CommandRun::from_stdout_result(json, code)
                }
            }
        }
        RunnerCommand::List { full: false } => {
            let (stdout_result, exit_code) =
                crate::commands::utils::response::map_cmd_result_to_json(run(RunnerArgs {
                    command: RunnerCommand::List { full: false },
                }));
            registry::compact_list_command_run(stdout_result, exit_code)
        }
        command => {
            let (stdout_result, exit_code) =
                crate::commands::utils::response::map_cmd_result_to_json(run(RunnerArgs {
                    command,
                }));
            CommandRun::from_stdout_result(stdout_result, exit_code)
        }
    }
}

pub(super) fn run_exec_command(input: RunnerExecInput, json: bool) -> CommandRun {
    let human = crate::commands::utils::response::human_output() && !json && !input.raw;
    let raw = input.raw;
    let started = Instant::now();
    let streamed = std::rc::Rc::new(std::cell::RefCell::new((String::new(), String::new())));
    let seen = streamed.clone();
    let result = if human {
        let mut input = input;
        input.raw = true; // Human output owns the sole trailing handoff line.
        runner::with_exec_stream(
            move |stderr, text| {
                use std::io::Write;
                let mut seen = seen.borrow_mut();
                if stderr {
                    seen.1.push_str(text);
                } else {
                    seen.0.push_str(text);
                }
                if stderr {
                    let mut writer = std::io::stderr().lock();
                    let _ = writer.write_all(text.as_bytes());
                    let _ = writer.flush();
                } else {
                    let mut writer = std::io::stdout().lock();
                    let _ = writer.write_all(text.as_bytes());
                    let _ = writer.flush();
                }
            },
            || execute(input),
        )
    } else {
        execute(input)
    };
    match result {
        Ok((output, exit_code)) if human => {
            let job = output.job_id.as_deref().unwrap_or("unavailable");
            let state = if output.is_in_flight() {
                "in flight".to_string()
            } else {
                format!("exit {exit_code}")
            };
            let metadata = format!(
                "[{} job {job} {state}, {:.1}s; logs: homeboy runner job logs {} {job}]\n",
                output.runner_id,
                started.elapsed().as_secs_f64(),
                output.runner_id
            );
            let seen = streamed.borrow();
            let remaining_stdout =
                output
                    .stdout
                    .strip_prefix(&seen.0)
                    .unwrap_or(if seen.0.is_empty() {
                        &output.stdout
                    } else {
                        ""
                    });
            let remaining_stderr =
                output
                    .stderr
                    .strip_prefix(&seen.1)
                    .unwrap_or(if seen.1.is_empty() {
                        &output.stderr
                    } else {
                        ""
                    });
            let separator = if !output.stderr.is_empty() && !output.stderr.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let presentation = CommandPresentation {
                stdout: Some(remaining_stdout.to_string()),
                stderr: Some(format!("{remaining_stderr}{separator}{metadata}")),
            };
            let (artifact, _) = crate::commands::utils::response::map_cmd_result_to_json(Ok((
                RunnerCommandOutput::Execution(Box::new(runner_exec_command_output(output))),
                exit_code,
            )));
            CommandRun::from_raw_stdout(
                "runner",
                Ok(presentation.stdout.unwrap_or_default()),
                exit_code,
                Some(artifact),
            )
            .with_raw_completion_stderr(presentation.stderr.unwrap_or_default())
        }
        Ok((output, exit_code)) if json => {
            let (stdout_result, _) =
                crate::commands::utils::response::map_cmd_result_to_json(Ok((
                    RunnerCommandOutput::Execution(Box::new(runner_exec_command_output(output))),
                    exit_code,
                )));
            CommandRun::from_stdout_result(stdout_result, exit_code)
        }
        Ok((output, exit_code)) if raw => raw_exec_command_run(output, exit_code),
        Ok((output, exit_code)) => compact_exec_command_run(output, exit_code),
        Err(err) => {
            let (output_file_result, exit_code) =
                crate::commands::utils::response::map_cmd_result_to_json::<RunnerCommandOutput>(
                    Err(err.clone()),
                );
            CommandRun::from_raw_stdout("runner", Err(err), exit_code, Some(output_file_result))
        }
    }
}

pub(super) fn compact_exec_command_run(output: RunnerExecOutput, exit_code: i32) -> CommandRun {
    let compact_stdout = render_compact_exec_output(&output);
    let (output_file_result, _) = crate::commands::utils::response::map_cmd_result_to_json(Ok((
        RunnerCommandOutput::Execution(Box::new(runner_exec_command_output(output))),
        exit_code,
    )));

    CommandRun::from_raw_stdout(
        "runner",
        Ok(compact_stdout),
        exit_code,
        Some(output_file_result),
    )
}

pub(super) fn render_compact_exec_output(output: &RunnerExecOutput) -> String {
    let mut rendered = String::new();
    rendered.push_str(&format!("Runner: {}\n", output.runner_id));
    rendered.push_str(&format!("Remote cwd: {}\n", output.remote_cwd));
    rendered.push_str(&format!("Exit status: {}\n", output.exit_code));
    if output.is_in_flight() {
        rendered
            .push_str("Status: remote job still in flight; remote exit status is unavailable\n");
        if let Some(action) = output.execution_record.as_ref().and_then(|record| {
            record
                .next_actions
                .iter()
                .find(|action| action.label == "runner_job_follow")
        }) {
            rendered.push_str(&format!("Follow: {}\n", action.command.join(" ")));
        }
    }
    if let Some(job_id) = output.job_id.as_deref() {
        rendered.push_str(&format!("Job: {job_id}\n"));
    }
    if let Some(run_id) = output.mirror_run_id.as_deref() {
        rendered.push_str(&format!("Run: {run_id}\n"));
    }
    for artifact in &output.artifacts {
        let label = artifact.name.as_deref().unwrap_or(&artifact.id);
        let uri = artifact
            .url
            .as_deref()
            .or(artifact.path.as_deref())
            .unwrap_or("unresolved");
        rendered.push_str(&format!("Artifact: {label} ({uri})\n"));
    }
    for artifact in &output.promoted_outputs {
        rendered.push_str(&format!(
            "Artifact: {} ({})\n",
            artifact.artifact_id, artifact.artifact_path
        ));
    }
    rendered.push('\n');
    if !output.stdout.is_empty() {
        rendered.push_str("Stdout:\n");
        rendered.push_str(&render_stream(&output.stdout));
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
    }
    if !output.stderr.is_empty() {
        rendered.push_str("Stderr:\n");
        rendered.push_str(&output.stderr);
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
    }
    rendered
}

fn render_stream(stream: &str) -> String {
    if let Some(compact) = homeboy::core::lab_routing::compact_command_result_output(stream) {
        return compact;
    }
    serde_json::from_str::<Value>(stream)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| stream.to_string())
}

pub(super) fn raw_exec_command_run(output: RunnerExecOutput, exit_code: i32) -> CommandRun {
    let presentation_stdout = output.stdout.clone();
    let presentation_stderr = output.stderr.clone();
    let (stdout_result, _) = crate::commands::utils::response::map_cmd_result_to_json(Ok((
        RunnerCommandOutput::Execution(Box::new(runner_exec_command_output(output))),
        exit_code,
    )));

    CommandRun::from_stdout_result(stdout_result, exit_code).with_presentation(
        CommandPresentation {
            stdout: Some(presentation_stdout),
            stderr: Some(presentation_stderr),
        },
    )
}

pub(super) fn map_registry(result: CmdResult<RunnerOutput>) -> CmdResult<RunnerCommandOutput> {
    result.map(|(mut output, exit_code)| {
        registry::redact_runner_output_env(&mut output);
        output.extra.variant = runner_variant_from_command(&output.command);
        (RunnerCommandOutput::Registry(Box::new(output)), exit_code)
    })
}

fn runner_variant_from_command(command: &str) -> &'static str {
    match command {
        "runner.add" => "add",
        "runner.enable" => "enable",
        "runner.list" => "list",
        "runner.set" => "set",
        "runner.trust" => "trust",
        "runner.pair" => "pair",
        "runner.remove" => "remove",
        "runner.connect" => "connect",
        "runner.status" => "status",
        "runner.disconnect" => "disconnect",
        _ => "registry",
    }
}

fn map_doctor(
    result: CmdResult<doctor::RunnerDoctorOutput>,
    full: bool,
) -> CmdResult<RunnerCommandOutput> {
    result.map(|(output, exit_code)| {
        (
            RunnerCommandOutput::Doctor(Box::new(doctor::output_projection(output, full))),
            exit_code,
        )
    })
}

fn map_execution(result: CmdResult<RunnerExecOutput>) -> CmdResult<RunnerCommandOutput> {
    result.map(|(output, exit_code)| {
        (
            RunnerCommandOutput::Execution(Box::new(runner_exec_command_output(output))),
            exit_code,
        )
    })
}

fn runner_exec_command_output(
    output: RunnerExecOutput,
) -> super::types::RunnerExecutionCommandOutput {
    let actionable = output
        .mirror_run_id
        .as_ref()
        .map(|run_id| {
            crate::commands::utils::response::actionable_metadata_for_run_ref(
                run_id.clone(),
                "runner_exec",
                "homeboy-runner-exec",
            )
        })
        .or_else(|| {
            output.job_id.as_ref().map(|job_id| {
                let mut metadata =
                    crate::commands::utils::response::CommandActionableMetadata::default();
                metadata
                    .refs
                    .jobs
                    .push(crate::commands::utils::response::CommandJobRef {
                        id: job_id.clone(),
                        kind: "runner_job".to_string(),
                        source: "homeboy-runner-exec".to_string(),
                        status_command: format!(
                            "homeboy runner job logs {} {job_id}",
                            output.runner_id
                        ),
                        watch_command: Some(format!(
                            "homeboy runner job logs {} {job_id} --follow",
                            output.runner_id
                        )),
                    });
                metadata.next_actions.push(
                    crate::commands::utils::response::CommandNextAction::new(
                        "show job logs",
                        format!("homeboy runner job logs {} {job_id}", output.runner_id),
                    )
                    .with_kind(crate::commands::utils::response::CommandNextActionKind::Show),
                );
                metadata
            })
        });
    super::types::RunnerExecutionCommandOutput { output, actionable }
}

struct RefreshRunAdmission {
    store: ObservationStore,
    run_id: String,
}

struct RefreshProgress {
    admission: RefreshRunAdmission,
    stop: Option<Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

fn refresh_progress_payload(
    requested_mode: &str,
    heartbeat: bool,
    started: Instant,
) -> serde_json::Value {
    let live = runner::refresh_live_progress();
    serde_json::json!({
        "phase": "refresh",
        "sub_phase": live.as_ref().map(|progress| progress.sub_phase.as_str()).unwrap_or("prepare"),
        "elapsed_seconds": started.elapsed().as_secs(),
        "requested_mode": requested_mode,
        "state": "running",
        "heartbeat": heartbeat,
    })
}

impl RefreshProgress {
    fn admit(
        runner_id: &str,
        options: &runner::HomeboyBinaryRefreshOptions,
    ) -> homeboy::core::Result<Self> {
        let store = ObservationStore::open_initialized()?;
        let requested_mode = match &options.mode {
            runner::HomeboyBinaryRefreshMode::Materialize => "materialize",
            runner::HomeboyBinaryRefreshMode::Select { .. } => "select",
        };
        let started = Instant::now();
        let admission_progress = refresh_progress_payload(requested_mode, false, started);
        let run = store.start_run(
            homeboy::core::observation::NewRunRecordBuilder::new("runner_refresh_homeboy")
                .component_id(runner_id)
                .command("homeboy runner refresh-homeboy")
                .current_homeboy_version()
                .metadata(serde_json::json!({
                    "dry_run": options.dry_run,
                    "progress": admission_progress,
                }))
                .build(),
        )?;
        let run_id = run.id;
        eprintln!(
            "HOMEBOY_REFRESH_PROGRESS {{\"run_id\":\"{}\",\"phase\":\"refresh\",\"requested_mode\":\"{}\",\"state\":\"running\"}}",
            run_id, requested_mode
        );

        let (stop, worker_stop) = mpsc::channel();
        let heartbeat_run_id = run_id.clone();
        let heartbeat_mode = requested_mode.to_string();
        let heartbeat_dry_run = options.dry_run;
        let worker = thread::spawn(move || loop {
            match worker_stop.recv_timeout(Duration::from_secs(1)) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            let Ok(store) = ObservationStore::open_initialized() else {
                continue;
            };
            let mut progress = refresh_progress_payload(&heartbeat_mode, true, started);
            progress["run_id"] = serde_json::Value::String(heartbeat_run_id.clone());
            eprintln!("HOMEBOY_REFRESH_PROGRESS {progress}");
            let _ = store.patch_running_run_metadata(
                &heartbeat_run_id,
                serde_json::json!({
                    "dry_run": heartbeat_dry_run,
                    "progress": progress,
                }),
            );
        });

        Ok(Self {
            admission: RefreshRunAdmission { store, run_id },
            stop: Some(stop),
            worker: Some(worker),
        })
    }

    fn finish(mut self) -> RefreshRunAdmission {
        self.stop.take().map(|stop| drop(stop));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.admission
    }
}

fn map_refresh_homeboy_with_admission(
    result: CmdResult<runner::HomeboyBinaryRefreshOutput>,
    admission: RefreshRunAdmission,
) -> CmdResult<RunnerCommandOutput> {
    match result {
        Err(mut error) => {
            let artifacts = persist_refresh_error_artifacts(&error, admission)?;
            error.details["artifacts"] =
                serde_json::to_value(artifacts).map_err(|serialization| {
                    homeboy::core::Error::internal_json(
                        serialization.to_string(),
                        Some("serialize runner refresh error artifacts".to_string()),
                    )
                })?;
            Err(error)
        }
        Ok((mut output, exit_code)) => {
            let artifacts = persist_refresh_artifacts(&output, exit_code, admission)?;
            output.artifacts = Some(artifacts);
            let actionable = output.failure.as_ref().map(|failure| {
                let mut metadata = failure
                    .mirror_run_id
                    .as_ref()
                    .map(|run_id| {
                        crate::commands::utils::response::actionable_metadata_for_run_ref(
                            run_id.clone(),
                            "runner_exec",
                            "homeboy-runner-refresh",
                        )
                    })
                    .unwrap_or_default();
                if let Some(job_id) = &failure.job_id {
                    metadata
                        .refs
                        .jobs
                        .push(crate::commands::utils::response::CommandJobRef {
                            id: job_id.clone(),
                            kind: "runner_job".to_string(),
                            source: "homeboy-runner-refresh".to_string(),
                            status_command: format!(
                                "homeboy runner job logs {} {job_id}",
                                output.runner_id
                            ),
                            watch_command: Some(format!(
                                "homeboy runner job logs {} {job_id} --follow",
                                output.runner_id
                            )),
                        });
                }
                metadata
                    .next_actions
                    .extend(failure.recovery_actions.iter().map(|action| {
                        crate::commands::utils::response::CommandNextAction::new(
                            action.label.clone(),
                            action.command.join(" "),
                        )
                    }));
                metadata
            });
            Ok((
                RunnerCommandOutput::RefreshHomeboy(Box::new(
                    super::types::RunnerRefreshHomeboyCommandOutput { output, actionable },
                )),
                exit_code,
            ))
        }
    }
}

fn persist_refresh_artifacts(
    output: &runner::HomeboyBinaryRefreshOutput,
    exit_code: i32,
    admission: RefreshRunAdmission,
) -> homeboy::core::Result<runner::HomeboyBinaryRefreshArtifacts> {
    use std::io::Write;

    let RefreshRunAdmission { store, run_id } = admission;
    let store_artifact = |kind: &str, content: &str| -> homeboy::core::Result<String> {
        let mut file = tempfile::NamedTempFile::new().map_err(|error| {
            homeboy::core::Error::internal_io(error.to_string(), Some(format!("create {kind}")))
        })?;
        file.write_all(homeboy::core::redaction::redact_string(content).as_bytes())
            .map_err(|error| {
                homeboy::core::Error::internal_io(error.to_string(), Some(format!("write {kind}")))
            })?;
        file.as_file().sync_all().map_err(|error| {
            homeboy::core::Error::internal_io(error.to_string(), Some(format!("sync {kind}")))
        })?;
        let artifact_id = format!("{kind}-{run_id}");
        store.record_artifact_with_id(
            &run_id,
            kind,
            file.path(),
            &artifact_id,
            serde_json::json!({ "schema": "homeboy/runner-refresh-artifact/v1", "redacted": true }),
        )?;
        Ok(format!("homeboy://run/{run_id}/artifact/{artifact_id}"))
    };
    let materialization_script = Some(store_artifact(
        "materialization-script",
        &output.plan.script,
    )?);
    let transcript = output.build_transcript.clone().or_else(|| {
        output.failure.as_ref().map(|failure| {
            // Older in-process producers may not supply the transient transcript.
            // Their structured failure streams remain complete durable evidence.
            format!("stdout:\n{}\n\nstderr:\n{}", failure.stdout, failure.stderr)
        })
    });
    let build_log = transcript
        .as_deref()
        .map(|transcript| store_artifact("build-log", transcript))
        .transpose()?;
    let status = if exit_code == 0 {
        RunStatus::Pass
    } else {
        RunStatus::Error
    };
    let _ = store.finish_run(
        &run_id,
        status,
        Some(serde_json::json!({
            "exit_code": exit_code,
            "progress": { "state": "finished", "heartbeat": false }
        })),
    );
    Ok(runner::HomeboyBinaryRefreshArtifacts {
        run_id,
        materialization_script,
        build_log,
        error_log: None,
    })
}

fn persist_refresh_error_artifacts(
    error: &homeboy::core::Error,
    admission: RefreshRunAdmission,
) -> homeboy::core::Result<runner::HomeboyBinaryRefreshArtifacts> {
    use std::io::Write;

    let RefreshRunAdmission { store, run_id } = admission;
    let mut file = tempfile::NamedTempFile::new().map_err(|source| {
        homeboy::core::Error::internal_io(
            source.to_string(),
            Some("create refresh error log".to_string()),
        )
    })?;
    let content = serde_json::to_string_pretty(&serde_json::json!({
        "code": error.code.as_str(),
        "message": error.message,
        "details": error.details,
        "hints": error.hints,
        "retryable": error.retryable,
    }))
    .map_err(|source| {
        homeboy::core::Error::internal_json(
            source.to_string(),
            Some("serialize refresh error".to_string()),
        )
    })?;
    file.write_all(homeboy::core::redaction::redact_string(&content).as_bytes())
        .map_err(|source| {
            homeboy::core::Error::internal_io(
                source.to_string(),
                Some("write refresh error log".to_string()),
            )
        })?;
    file.as_file().sync_all().map_err(|source| {
        homeboy::core::Error::internal_io(
            source.to_string(),
            Some("sync refresh error log".to_string()),
        )
    })?;
    let artifact_id = format!("error-log-{run_id}");
    store.record_artifact_with_id(
        &run_id,
        "error-log",
        file.path(),
        &artifact_id,
        serde_json::json!({ "schema": "homeboy/runner-refresh-artifact/v1", "redacted": true }),
    )?;
    let _ = store.finish_run(
        &run_id,
        RunStatus::Error,
        Some(serde_json::json!({
            "outcome": "error",
            "progress": { "state": "finished", "heartbeat": false }
        })),
    );
    let error_log = format!("homeboy://run/{run_id}/artifact/{artifact_id}");
    Ok(runner::HomeboyBinaryRefreshArtifacts {
        run_id,
        materialization_script: None,
        build_log: None,
        error_log: Some(error_log),
    })
}

fn map_dev_sync(
    result: homeboy::core::Result<(runner::RunnerDevSyncOutput, i32)>,
) -> CmdResult<RunnerCommandOutput> {
    result.map(|(output, exit_code)| (RunnerCommandOutput::DevSync(Box::new(output)), exit_code))
}

fn map_cache_prune(
    result: homeboy::core::Result<(runner::RunnerBinaryCachePruneOutput, i32)>,
) -> CmdResult<RunnerCommandOutput> {
    result.map(|(output, exit_code)| (RunnerCommandOutput::CachePrune(Box::new(output)), exit_code))
}

fn map_env(result: CmdResult<RunnerEnvOutput>) -> CmdResult<RunnerCommandOutput> {
    result.map(|(output, exit_code)| (RunnerCommandOutput::Env(Box::new(output)), exit_code))
}

fn map_job(result: CmdResult<RunnerJobCommandOutput>) -> CmdResult<RunnerCommandOutput> {
    result.map(|(output, exit_code)| match output {
        RunnerJobCommandOutput::List(output) => (RunnerCommandOutput::JobList(output), exit_code),
        RunnerJobCommandOutput::Show(output) => (RunnerCommandOutput::JobShow(output), exit_code),
        RunnerJobCommandOutput::Daemon(output) => (RunnerCommandOutput::Job(output), exit_code),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_admission(runner_id: &str) -> RefreshRunAdmission {
        let store = ObservationStore::open_initialized().expect("observation store");
        let run = store
            .start_run(
                homeboy::core::observation::NewRunRecordBuilder::new("runner_refresh_homeboy")
                    .component_id(runner_id)
                    .command("homeboy runner refresh-homeboy")
                    .current_homeboy_version()
                    .build(),
            )
            .expect("refresh run");
        RefreshRunAdmission {
            store,
            run_id: run.id,
        }
    }

    #[test]
    fn recipe_run_provider_inventory_has_typed_command_output() {
        homeboy::test_support::with_isolated_home(|_| {
            let (output, exit_code) = run(RunnerArgs {
                command: RunnerCommand::RecipeProviders,
            })
            .expect("inventory output");
            assert_eq!(exit_code, 0);
            assert_eq!(
                serde_json::to_value(output).expect("serialize output"),
                serde_json::json!({
                    "variant": "recipe_run_providers",
                    "command": "list",
                    "providers": []
                })
            );
        });
    }

    #[test]
    fn refresh_heartbeat_reports_sub_phase_and_elapsed() {
        homeboy::test_support::with_isolated_home(|_| {
            let progress = RefreshProgress::admit(
                "lab",
                &runner::HomeboyBinaryRefreshOptions {
                    runner_id: "lab".to_string(),
                    mode: runner::HomeboyBinaryRefreshMode::Materialize,
                    git_ref: None,
                    allow_downgrade: false,
                    dry_run: true,
                },
            )
            .expect("admit refresh progress");
            let admission_metadata = progress
                .admission
                .store
                .get_run(&progress.admission.run_id)
                .expect("read admitted run")
                .expect("admitted run")
                .metadata_json;
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let run = loop {
                let run = progress
                    .admission
                    .store
                    .get_run(&progress.admission.run_id)
                    .expect("read refresh run")
                    .expect("refresh run");
                let heartbeat = &run.metadata_json["progress"];
                if heartbeat["heartbeat"] == true
                    && heartbeat["elapsed_seconds"]
                        .as_u64()
                        .is_some_and(|elapsed| elapsed >= 1)
                {
                    break run;
                }
                assert!(std::time::Instant::now() < deadline,
                    "waiting for persisted refresh heartbeat with elapsed_seconds >= 1; observed {heartbeat}");
                thread::sleep(Duration::from_millis(10));
            };
            let heartbeat = &run.metadata_json["progress"];
            assert_eq!(heartbeat["phase"], "refresh");
            assert_eq!(heartbeat["heartbeat"], serde_json::Value::Bool(true));
            assert!(
                matches!(heartbeat["sub_phase"].as_str(), Some("prepare")),
                "{heartbeat}"
            );
            assert!(
                heartbeat["elapsed_seconds"].as_u64().unwrap() >= 1,
                "{heartbeat}"
            );
            assert_eq!(
                run.metadata_json["homeboy_run_owner"],
                admission_metadata["homeboy_run_owner"]
            );
            assert_eq!(
                run.metadata_json["homeboy_run_owner"]["pid"],
                std::process::id()
            );
            drop(progress);
        });
    }

    #[test]
    fn refresh_progress_finishes_without_waiting_for_heartbeat_interval() {
        homeboy::test_support::with_isolated_home(|_| {
            let progress = RefreshProgress::admit(
                "lab",
                &runner::HomeboyBinaryRefreshOptions {
                    runner_id: "lab".to_string(),
                    mode: runner::HomeboyBinaryRefreshMode::Select {
                        binary_path: "/runner/homeboy".to_string(),
                    },
                    git_ref: None,
                    allow_downgrade: false,
                    dry_run: true,
                },
            )
            .expect("admit refresh progress");
            let started = std::time::Instant::now();
            let _ = progress.finish();
            assert!(started.elapsed() < Duration::from_millis(500));
        });
    }

    #[test]
    fn refresh_failure_maps_parent_run_job_evidence_and_recovery_actions() {
        homeboy::test_support::with_isolated_home(|_| {
            let output = runner::HomeboyBinaryRefreshOutput {
                variant: "refresh_homeboy",
                command: "runner.refresh_homeboy",
                runner_id: "lab".to_string(),
                dry_run: false,
                plan: runner::HomeboyBinaryRefreshPlan {
                    runner_id: "lab".to_string(),
                    mode: "materialize".to_string(),
                    git_ref: None,
                    binary_path: "/runner/homeboy".to_string(),
                    script: String::new(),
                    followup_commands: Vec::new(),
                },
                identity: None,
                updated_fields: Vec::new(),
                phase_summary: Vec::new(),
                daemon_refreshed: false,
                readopted_jobs: 0,
                selected_binary_path: "/runner/homeboy".to_string(),
                reconnect_required: false,
                followup_commands: Vec::new(),
                readiness: Some(runner::HomeboyRefreshReadiness {
                    state: runner::HomeboyRefreshReadinessState::Failed,
                    accepting_jobs: false,
                    daemon_fresh: false,
                    owners: Vec::new(),
                    continuation: Some("homeboy runner refresh-homeboy lab".to_string()),
                    admission_paused: None,
                }),
                failure: Some(runner::HomeboyBinaryRefreshFailure {
                    exit_code: 2,
                    failed_command: vec!["git".to_string()],
                    git_ref: None,
                    source_sha: None,
                    build_path: "/runner/homeboy".to_string(),
                    stdout: String::new(),
                    stderr: "fatal ancestry failure token=super-secret".to_string(),
                    capture: None,
                    execution_record: None,
                    job_id: Some("job-1".to_string()),
                    mirror_run_id: Some("run-1".to_string()),
                    recovery_actions: vec![
                        homeboy::core::runner_execution_envelope::RunnerExecutionNextAction {
                            label: "retry".to_string(),
                            command: vec!["homeboy".to_string(), "retry".to_string()],
                        },
                    ],
                    verification: None,
                    verification_kind: None,
                }),
                bootstrap_provenance: None,
                rollback: None,
                path_binaries: Vec::new(),
                restart_deferred: None,
                build_transcript: None,
                artifacts: None,
            };
            let (mapped, exit_code) =
                map_refresh_homeboy_with_admission(Ok((output, 2)), test_admission("lab"))
                    .expect("mapped output");
            assert_eq!(exit_code, 2);
            let value = serde_json::to_value(mapped).expect("JSON envelope");
            assert_eq!(value["_homeboy_actionable"]["run"]["id"], "run-1");
            assert_eq!(value["readiness"]["state"], "failed");
            assert!(!value["readiness"]["accepting_jobs"]
                .as_bool()
                .expect("readiness acceptance flag"));
            assert_eq!(
                value["_homeboy_actionable"]["refs"]["jobs"][0]["id"],
                "job-1"
            );
            assert!(value["_homeboy_actionable"]["next_actions"]
                .as_array()
                .expect("next actions")
                .iter()
                .any(|action| action["command"] == "homeboy retry"));
            let run_id = value["artifacts"]["run_id"]
                .as_str()
                .expect("durable run id");
            let store = homeboy::core::observation::ObservationStore::open_initialized()
                .expect("observation store");
            let artifacts = store
                .list_artifacts_for_runs(&[run_id.to_string()])
                .expect("durable artifacts");
            let artifacts = &artifacts[run_id];
            assert_eq!(artifacts.len(), 2);
            let build_log = artifacts
                .iter()
                .find(|artifact| artifact.kind == "build-log")
                .expect("build log");
            let content = std::fs::read_to_string(&build_log.path).expect("build log content");
            assert!(content.contains("[REDACTED]"));
            assert!(!content.contains("super-secret"));
        });
    }

    #[test]
    fn refresh_success_persists_the_complete_build_transcript() {
        homeboy::test_support::with_isolated_home(|_| {
            let output = runner::HomeboyBinaryRefreshOutput {
                variant: "refresh_homeboy",
                command: "runner.refresh_homeboy",
                runner_id: "lab".to_string(),
                dry_run: false,
                plan: runner::HomeboyBinaryRefreshPlan {
                    runner_id: "lab".to_string(),
                    mode: "materialize".to_string(),
                    git_ref: None,
                    binary_path: "/runner/homeboy".to_string(),
                    script: "build script".to_string(),
                    followup_commands: Vec::new(),
                },
                identity: None,
                updated_fields: Vec::new(),
                phase_summary: Vec::new(),
                daemon_refreshed: false,
                readopted_jobs: 0,
                selected_binary_path: "/runner/homeboy".to_string(),
                reconnect_required: false,
                followup_commands: Vec::new(),
                readiness: None,
                failure: None,
                bootstrap_provenance: None,
                rollback: None,
                path_binaries: Vec::new(),
                restart_deferred: None,
                build_transcript: Some("stdout:\nbuild complete\n\nstderr:\n".to_string()),
                artifacts: None,
            };
            let (mapped, exit_code) =
                map_refresh_homeboy_with_admission(Ok((output, 0)), test_admission("lab"))
                    .expect("mapped output");
            assert_eq!(exit_code, 0);
            let value = serde_json::to_value(mapped).expect("JSON envelope");
            let run_id = value["artifacts"]["run_id"]
                .as_str()
                .expect("durable run id");
            let store = homeboy::core::observation::ObservationStore::open_initialized()
                .expect("observation store");
            let artifacts = store
                .list_artifacts_for_runs(&[run_id.to_string()])
                .expect("durable artifacts");
            let build_log = artifacts[run_id]
                .iter()
                .find(|artifact| artifact.kind == "build-log")
                .expect("build log");
            assert_eq!(
                std::fs::read_to_string(&build_log.path).expect("build log content"),
                "stdout:\nbuild complete\n\nstderr:\n"
            );
        });
    }

    #[test]
    fn refresh_error_persists_a_durable_error_artifact() {
        homeboy::test_support::with_isolated_home(|_| {
            let error = homeboy::core::Error::validation_invalid_argument(
                "workspace_root",
                "invalid refresh plan",
                None,
                None,
            );
            let error = map_refresh_homeboy_with_admission(Err(error), test_admission("lab"))
                .expect_err("refresh error");
            let run_id = error.details["artifacts"]["run_id"]
                .as_str()
                .expect("durable run id");
            let store = homeboy::core::observation::ObservationStore::open_initialized()
                .expect("observation store");
            let artifacts = store
                .list_artifacts_for_runs(&[run_id.to_string()])
                .expect("durable artifacts");
            assert!(artifacts[run_id]
                .iter()
                .any(|artifact| artifact.kind == "error-log"));
        });
    }
}
