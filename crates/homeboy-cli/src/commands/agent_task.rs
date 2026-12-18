//! `agent-task` command tree root.
//!
//! This module is a thin dispatcher. The CLI contract (arg/subcommand types)
//! lives in [`args`], and each command family is handled by a focused sibling
//! module: [`auth`], [`run`], [`status`], and [`review`].

use serde::Serialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};

use super::CmdResult;

pub mod args;
pub mod auth;
pub(crate) mod candidate;
pub(crate) mod candidate_location;
pub mod capacity;
pub mod contract;
pub mod cook_batch;
mod cook_batch_manifest;
pub(crate) mod cook_materialization;
pub(crate) mod cook_summary;
pub(crate) mod default_branch;
pub mod doctor;
#[cfg(test)]
pub(crate) mod fake_pi_test;
pub(crate) mod feedback;
pub(crate) mod gate_contract;
pub(crate) mod history;
pub mod landing;
pub(crate) mod list;
pub(crate) mod prerequisites;
pub mod prompts;
pub(crate) mod provider_evidence;
pub(crate) mod recover;
pub mod retained_artifacts;
pub mod review;
pub mod run;
mod run_continuation;
mod run_destination;
mod run_disclosure;
mod run_execution;
mod run_linked_components;
mod run_preview;
mod run_provider_evidence;
mod run_repository;
mod run_test_gate;
pub mod status;
pub mod tool;

pub use args::{
    AcceptArgs, AgentTaskArgs, AgentTaskAuthArgs, AgentTaskAuthCommand,
    AgentTaskBatchPreflightArgs, AgentTaskBatchPrepareArgs, AgentTaskCapacityArgs,
    AgentTaskCommand, AgentTaskCookArgs, AgentTaskDoctorArgs, AgentTaskFanoutArgs,
    AgentTaskFanoutCommand, AgentTaskFanoutCookBatchArgs, CancelArgs, ContractArgs, ContractFormat,
    CookFeedbackArgs, DiagnoseArgs, FinalizePrArgs, HistoryArgs, ListArgs, PlacementUpdateArgs,
    PromotionProviderArgs, ProvidersArgs, RecoverArgs, RetainedArtifactsArgs,
    RetainedArtifactsCommand, RetryArgs, ReviewArgs, RunPlanArgs, StatusArgs, ValidatePlanArgs,
    VerifyGateArgs,
};

/// Shallow-merge rotation route overrides over the materialized base config,
/// matching the scheduler's executor config merge before dispatch.
fn merge_route_provider_config(base: &Value, overrides: &Value) -> Value {
    let Some(overrides) = overrides.as_object() else {
        return base.clone();
    };
    let mut merged = base.as_object().cloned().unwrap_or_default();
    merged.extend(overrides.clone());
    Value::Object(merged)
}

pub(crate) type CookProgressCallback<'a> = dyn Fn(&str, Option<&str>, Option<&str>, Option<&str>, Option<&str>) -> homeboy::core::Result<()>
    + Send
    + Sync
    + 'a;
pub(crate) type CookProgress<'a> = Option<&'a CookProgressCallback<'a>>;

pub fn run(args: AgentTaskArgs) -> CmdResult<Value> {
    // Announce durable identity exactly once, on the first progress event that
    // carries a run id, and do it outside the TTY gate. Phase chatter stays
    // TTY-gated so non-interactive logs are not spammed, but the operator
    // handle itself must reach every caller — a non-TTY client that is
    // interrupted mid-cook otherwise has no way to answer "what did I just
    // start?" (#10419).
    let announced_identity = std::sync::atomic::AtomicBool::new(false);
    let no_progress = matches!(&args.command, AgentTaskCommand::Cook(cook) if cook.no_progress);
    let reporter = CookProgressReporter::new(no_progress);
    let progress = |phase: &str,
                    cook_id: Option<&str>,
                    run_id: Option<&str>,
                    activity: Option<&str>,
                    terminal_retry_command: Option<&str>| {
        if let Some(run_id) = run_id {
            if !announced_identity.swap(true, std::sync::atomic::Ordering::SeqCst) {
                run::announce_durable_cook_identity(cook_id, run_id);
                run::announce_resolved_execution_placement();
            }
        }
        reporter.report(phase, cook_id, run_id, activity, terminal_retry_command);
        Ok(())
    };
    run_with_cook_progress(args, Some(&progress))
}

/// Global placement selects child provider attempts; fanout coordination itself
/// remains controller-local.
pub(crate) fn run_with_placement(
    args: AgentTaskArgs,
    placement: crate::cli_surface::Placement,
) -> CmdResult<Value> {
    match args.command {
        AgentTaskCommand::Fanout(fanout_args) => {
            cook_batch::fanout_with_placement(fanout_args, placement)
        }
        // Authorization is the operator's parsed `--placement local`. This
        // control command never runs resource preflight, so a captured
        // resource-policy context cannot carry that decision.
        AgentTaskCommand::PlacementUpdate(update) => run::placement_update(update, placement),
        // `--placement` places a regate's gates (#19701).
        AgentTaskCommand::Recover(mut recover_args) => {
            recover_args.placement = placement;
            recover::recover(recover_args)
        }
        command => run(AgentTaskArgs { command }),
    }
}

fn cook_progress_message(phase: &str, cook_id: Option<&str>, run_id: Option<&str>) -> String {
    let identity = match (cook_id, run_id) {
        (_, Some(run_id)) => format!(" [{run_id}]"),
        (Some(cook_id), None) => format!(" [{cook_id}]"),
        (None, None) => String::new(),
    };
    match run_id {
        Some(run_id) => format!(
            "Cook {phase}: durable run `{run_id}`. Follow: `homeboy agent-task status {run_id} --watch`. Status: `homeboy agent-task status {run_id}`. Evidence: `homeboy runs evidence {run_id} --full`."
        ),
        None => format!("Cook {phase}{identity}."),
    }
}

fn cook_terminal_progress_message(
    run_id: &str,
    outcome: Option<&str>,
    retry_command: Option<&str>,
) -> String {
    let mut message = format!(
        "Cook terminal: durable run `{run_id}`. Phase: terminal. Outcome: {}. Next: `homeboy agent-task status {run_id}`.",
        outcome.unwrap_or("terminal")
    );
    if outcome == Some("failed") {
        message.push_str(&format!(
            " Diagnose: `homeboy agent-task diagnose {run_id} --full`."
        ));
        if let Some(retry_command) = retry_command {
            message.push_str(&format!(" Recover: `{retry_command}`."));
        }
    }
    message
}

const MAX_MACHINE_PROGRESS_LINES: usize = 12;

#[derive(Debug, Default)]
struct CookProgressState {
    pointer_emitted: bool,
    emitted_lines: usize,
    heartbeat_count: usize,
    last_phase: Option<String>,
    /// The terminal report is allowed one line beyond the progress budget.
    terminal_emitted: bool,
    /// Last provider-activity sentence emitted, so an unchanged sample stays
    /// silent while a genuinely new one gets a line.
    last_activity: Option<String>,
}

/// Bounds foreground Cook progress independently from durable lifecycle events.
/// Durable status and evidence remain lossless in the final command envelope.
#[derive(Clone, Debug)]
pub(crate) struct CookProgressReporter {
    no_progress: bool,
    state: Arc<Mutex<CookProgressState>>,
}

impl CookProgressReporter {
    pub(crate) fn new(no_progress: bool) -> Self {
        Self {
            no_progress,
            state: Arc::new(Mutex::new(CookProgressState::default())),
        }
    }

    pub(crate) fn report(
        &self,
        phase: &str,
        cook_id: Option<&str>,
        run_id: Option<&str>,
        activity: Option<&str>,
        terminal_retry_command: Option<&str>,
    ) {
        if self.no_progress {
            return;
        }
        if crate::commands::utils::tty::is_stdout_tty() {
            if phase == "terminal" {
                if let Some(run_id) = run_id {
                    crate::commands::utils::tty::status(&cook_terminal_progress_message(
                        run_id,
                        activity,
                        terminal_retry_command,
                    ));
                    return;
                }
            }
            crate::commands::utils::tty::status(&format!(
                "cook: {phase}{}{}",
                run_id
                    .map(|run_id| format!(" [{run_id}]"))
                    .or_else(|| cook_id.map(|cook_id| format!(" [{cook_id}]")))
                    .unwrap_or_default(),
                activity
                    .map(|activity| format!(" — {activity}"))
                    .unwrap_or_default()
            ));
            return;
        }

        let mut state = self.state.lock().expect("cook progress state");
        if let Some(message) = next_machine_progress_message(
            &mut state,
            phase,
            cook_id,
            run_id,
            activity,
            terminal_retry_command,
        ) {
            eprintln!("{message}");
        }
    }
}

fn next_machine_progress_message(
    state: &mut CookProgressState,
    phase: &str,
    cook_id: Option<&str>,
    run_id: Option<&str>,
    activity: Option<&str>,
    terminal_retry_command: Option<&str>,
) -> Option<String> {
    // Preserve one final bounded outcome line even when heartbeat sampling has
    // consumed the progress budget. The initial pointer remains the stable
    // recovery command if the caller is interrupted before this point.
    let terminal = phase == "terminal";
    if (terminal && state.terminal_emitted)
        || (state.emitted_lines >= MAX_MACHINE_PROGRESS_LINES && !terminal)
    {
        return None;
    }
    let identity = run_id
        .map(|run_id| format!(" [{run_id}]"))
        .or_else(|| cook_id.map(|cook_id| format!(" [{cook_id}]")))
        .unwrap_or_default();
    if phase == "heartbeat" {
        state.heartbeat_count += 1;
        // Sampled liveness is emitted on a fixed schedule; a *changed* provider
        // activity earns an extra line because it is new information, not
        // repetition. Both stay under `MAX_MACHINE_PROGRESS_LINES`, so this
        // cannot become the heartbeat flood that cap exists to prevent — but it
        // does mean an operator watching a stalled cook sees the moment it
        // started compiling instead of a wall of byte-identical lines (#11482).
        let activity_changed = activity.is_some() && state.last_activity.as_deref() != activity;
        if activity_changed {
            state.last_activity = activity.map(str::to_string);
        }
        if !matches!(state.heartbeat_count, 1 | 4 | 8) && !activity_changed {
            return None;
        }
        state.emitted_lines += 1;
        let detail = match activity {
            Some(activity) => format!(" {activity}."),
            None => String::new(),
        };
        return Some(format!(
            "Cook heartbeat{identity}: still running (liveness sample {}).{detail}",
            state.heartbeat_count
        ));
    }
    state.heartbeat_count = 0;
    let message = if terminal {
        run_id.map(|run_id| {
            cook_terminal_progress_message(run_id, activity, terminal_retry_command)
        })?
    } else if !state.pointer_emitted && run_id.is_some() {
        state.pointer_emitted = true;
        cook_progress_message(phase, cook_id, run_id)
    } else if state.last_phase.as_deref() != Some(phase) {
        format!("Cook {phase}{identity}.")
    } else {
        return None;
    };
    state.last_phase = Some(phase.to_string());
    state.terminal_emitted |= terminal;
    state.emitted_lines += 1;
    Some(message)
}

pub(crate) fn run_with_cook_progress(
    args: AgentTaskArgs,
    progress: CookProgress<'_>,
) -> CmdResult<Value> {
    run_with_cook_progress_and_provenance(args, progress, None)
}

/// The `agent-task execution-step` payload. A failed step publishes the cause
/// its nested report declared (a regate's failing gates, a continuation's
/// stop) under `failure`, so the step log, the recovery projection and
/// `diagnose` name it instead of "exited 1 without reporting a failure cause".
pub(crate) fn execution_step_result(intent_id: &str, report: &Value, exit_code: i32) -> Value {
    let mut result = serde_json::json!({"intent_id": intent_id, "exit_code": exit_code});
    if exit_code != 0 {
        if let Some(failure) =
            crate::commands::utils::response::nested_report_failure(exit_code, report)
        {
            result["failure"] = failure;
        }
    }
    result
}

pub(crate) fn run_with_cook_progress_and_provenance(
    args: AgentTaskArgs,
    progress: CookProgress<'_>,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> CmdResult<Value> {
    match args.command {
        AgentTaskCommand::Doctor(doctor_args) => doctor::doctor(doctor_args),
        // Entry points without the parsed global placement fail closed.
        AgentTaskCommand::PlacementUpdate(args) => {
            run::placement_update(args, crate::cli_surface::Placement::Auto)
        }
        AgentTaskCommand::Cook(mut cook_args) => {
            cook_args.dispatch.core.client_context =
                homeboy::agents::agent_task_dispatch_plan::capture_client_context_spec(
                    cook_args.dispatch.core.client_context.as_deref(),
                )?;
            // Consume a redirected prompt before routing can hand Cook to another
            // process. The captured value, rather than stdin, is then the input
            // every preview and execution path compiles.
            run::snapshot_cook_prompt(&mut cook_args)?;
            if cook_args.preview {
                return run::preview_cook(*cook_args, provenance);
            }
            // `--after` prerequisites hold the admitted Cook here, before it
            // validates its source, resolves its base, or asks for capacity,
            // so it starts on the base tip that carries them (#20593).
            prerequisites::await_cook_prerequisites(&cook_args)?;
            // Reject unsupported Cook source shapes before discovering a provider
            // or preparing the local/Lab execution route.
            run::validate_cook_admission(&mut cook_args.as_ref().clone(), provenance)?;
            run::run_cook(
                *cook_args,
                run::CookEntryContext {
                    executor: std::sync::Arc::new(
                        homeboy::agents::agent_task_provider::ExtensionProviderAgentTaskExecutor::discover(),
                    ),
                    attempt_dispatcher: None,
                    progress,
                    provenance,
                },
            )
            .map(|(value, exit_code)| (with_top_level_cook_run_id(value), exit_code))
        }
        AgentTaskCommand::CookFeedback(args) => feedback::feedback(args),
        AgentTaskCommand::Steer(args) => feedback::steer(args),
        AgentTaskCommand::Ship(args) => landing::land(args),
        AgentTaskCommand::RunPlan(run_args) => run::run_plan(run_args),
        AgentTaskCommand::ExecutionStep { intent_id } => {
            let (report, exit_code) =
                homeboy::agents::agent_task_service::execute_execution_step_reported(
                    &intent_id,
                    Arc::new(homeboy::agents::agent_task_provider::ExtensionProviderAgentTaskExecutor::discover()),
                    crate::commands::infra::route::reconstruct_cook_attempt_dispatcher,
                    &crate::commands::infra::route::CliExecutionStepTransport,
                )?;
            Ok((
                execution_step_result(&intent_id, &report, exit_code),
                exit_code,
            ))
        }
        AgentTaskCommand::Run(status_args) => run::run_submitted(status_args),
        AgentTaskCommand::ValidatePlan(args) => run::validate_plan(args),
        AgentTaskCommand::Status(status_args) => status::status(status_args),
        AgentTaskCommand::Candidate { command } => candidate::run(command),
        AgentTaskCommand::ActiveScope(scope) => {
            let path = homeboy::core::paths::observation_db()?;
            let exists = path.try_exists().map_err(|error| {
                homeboy::core::Error::internal_io(
                    error.to_string(),
                    Some("active scope store".into()),
                )
            })?;
            let value = if exists {
                homeboy::core::observation::ObservationStore::open_readonly_at(path)?
                    .active_task_scope(&scope.context)?
            } else {
                serde_json::json!({"schema": "homeboy/agent-task-active-scope/v1", "caller_context": scope.context, "workspaces": [], "pending_run_ids": []})
            };
            Ok((value, 0))
        }
        AgentTaskCommand::History(args) => history::history(args),
        AgentTaskCommand::List(args) => list::list(args),
        AgentTaskCommand::Reconcile(args) => status::reconcile_run(args),
        AgentTaskCommand::RetainedArtifacts(args) => retained_artifacts::run(args),
        AgentTaskCommand::Diagnose(diagnose_args) => status::diagnose(diagnose_args),
        AgentTaskCommand::Cancel(cancel_args) => status::cancel(cancel_args),
        AgentTaskCommand::Retry(retry_args) => run::retry(retry_args),
        AgentTaskCommand::Recover(args) => recover::recover(args),
        AgentTaskCommand::Fanout(fanout_args) => cook_batch::fanout(fanout_args),
        AgentTaskCommand::BatchPrepare(args) => cook_batch::batch_prepare(args),
        AgentTaskCommand::BatchPreflight(args) => cook_batch::batch_preflight(args),
        AgentTaskCommand::Review(review_args) => review::review(review_args),
        AgentTaskCommand::PromotionProvider(provider_args) => {
            run::promotion_provider(provider_args)
        }
        AgentTaskCommand::FinalizePr(finalize_args) => {
            review::finalize_pull_request(*finalize_args)
        }
        AgentTaskCommand::Accept(args) => {
            let verdict = if args.verdict == "accepted" {
                homeboy::agents::agent_task_lifecycle::AgentTaskAcceptanceVerdict::Accepted
            } else {
                homeboy::agents::agent_task_lifecycle::AgentTaskAcceptanceVerdict::Rejected
            };
            let record =
                homeboy::agents::agent_task_lifecycle::record_acceptance_verdict_with_feedback_in_store(
                    &homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
                    &args.run_id,
                    verdict,
                    args.evidence_refs,
                    args.token,
                    args.feedback,
                )?;
            Ok((serde_json::to_value(record).unwrap_or(Value::Null), 0))
        }
        AgentTaskCommand::TerminalContinuationWorker { request, outcome } => {
            crate::commands::route::run_terminal_cook_worker(&request, &outcome)
        }
        AgentTaskCommand::Gate { cook_id, id } => {
            use homeboy::agents::agent_task_gate;
            let recipe = if let Some(root) = std::env::var_os("HOMEBOY_GATE_VERDICT_DATA_ROOT") {
                homeboy::agents::agent_task_service::CookRecipeStore::from_data_root(
                    std::path::PathBuf::from(root),
                )
                .load_recipe(&cook_id)?
            } else {
                homeboy::agents::agent_task_service::load_recipe(&cook_id)?
            };
            // Bind the generated lint gate to the recorded base, as the Cook's
            // own gate runs do (#18388).
            let cook_base = homeboy::agents::agent_task_service::gate_cook_base(&recipe);
            let cook_target = homeboy::agents::agent_task_service::gate_cook_target_branch(&recipe);
            let gates: agent_task_gate::VerifyGateOptions =
                serde_json::from_value(recipe.gate_policy).map_err(|error| {
                    homeboy::core::Error::invalid_argument("gate_policy", error.to_string())
                })?;
            let index = id
                .strip_prefix("gate-")
                .and_then(|id| id.parse::<usize>().ok())
                .filter(|index| *index > 0)
                .ok_or_else(|| {
                    homeboy::core::Error::invalid_argument(
                        "gate.id",
                        "expected gate-1, gate-2, ...",
                    )
                })?;
            let cwd = std::env::current_dir()
                .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
            // A candidate rebased onto a newer target tip diffs from its
            // current merge base (#18861).
            let cook_base = cook_base.map(|base| {
                homeboy::agents::agent_task_service::rebased_gate_base(
                    &cwd,
                    &base,
                    "HEAD",
                    cook_target.as_deref(),
                )
            });
            let offset = usize::from(gates.test_execution_plan.is_some());
            let declared = index
                .checked_sub(offset + 1)
                .and_then(|index| gates.verify.get(index));
            let command = declared.map(|command| match &cook_base {
                Some(base) => command.replace("__HOMEBOY_COOK_BASE_SHA__", base),
                None => command.clone(),
            });
            if command.is_none() && !(index == 1 && offset == 1) {
                return Err(homeboy::core::Error::invalid_argument(
                    "gate.id",
                    "not a declared public gate",
                ));
            }
            let supervision = agent_task_gate::GateSupervision {
                timeout: gates.gate_timeout(),
                no_progress_timeout: gates.gate_no_progress_timeout(),
                heartbeat_interval: gates.gate_heartbeat_interval(),
                on_spawn: std::sync::Arc::new(|_, _| Ok(())),
                on_heartbeat: std::sync::Arc::new(|_| Ok(())),
                placement_override: std::sync::Arc::new(|| None),
                is_cancelled: std::sync::Arc::new(|| false),
            };
            let runtime = tempfile::tempdir()
                .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
            let mut report = if let Some(command) = command {
                agent_task_gate::run_gate_command_with_supervision(
                    &cwd,
                    index,
                    &command,
                    agent_task_gate::AgentTaskGateVisibility::Visible,
                    agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence,
                    Some(runtime.path()),
                    Some(&supervision),
                    &gates.gate_environment,
                    &gates.gate_package_artifacts,
                )?
            } else {
                agent_task_gate::run_declared_test_with_supervision(
                    &cwd,
                    index,
                    gates.test_execution_plan.as_ref().unwrap(),
                    agent_task_gate::AgentTaskGateVisibility::Visible,
                    agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence,
                    Some(runtime.path()),
                    Some(&supervision),
                    &gates.gate_environment,
                    &gates.gate_package_artifacts,
                )?
            };
            report.baseline_policy = Some(gates.gate_baseline_policy(declared.map(String::as_str)));
            let exit = if report.status == agent_task_gate::AgentTaskGateStatus::Succeeded {
                0
            } else {
                1
            };
            Ok((serde_json::to_value(report).unwrap_or(Value::Null), exit))
        }
        AgentTaskCommand::GateExecute {
            request,
            resources,
            receipt_file,
        } => {
            let request =
                serde_json::from_str(&homeboy::core::config::read_json_spec_to_string(&request)?)
                    .map_err(|error| {
                    homeboy::core::Error::invalid_argument("gate.request", error.to_string())
                })?;
            let cwd = std::env::current_dir().map_err(|error| {
                homeboy::core::Error::internal_io(
                    error.to_string(),
                    Some("resolve Lab gate workspace".to_string()),
                )
            })?;
            let receipt =
                homeboy::agents::agent_task_gate::placement::execute_admitted_with_resources(
                    request,
                    &cwd,
                    resources
                        .map(|resources| {
                            serde_json::from_str(&homeboy::core::config::read_json_spec_to_string(
                                &resources,
                            )?)
                            .map_err(|error| {
                                homeboy::core::Error::invalid_argument(
                                    "gate.resources",
                                    error.to_string(),
                                )
                            })
                        })
                        .transpose()?,
                )?;
            let exit_code = if receipt.report.status
                == homeboy::agents::agent_task_gate::AgentTaskGateStatus::Succeeded
                || receipt
                    .readiness
                    .as_ref()
                    .and_then(|value| value.get("status"))
                    .and_then(Value::as_str)
                    == Some("ready")
            {
                0
            } else {
                1
            };
            // A non-zero exit always names its typed cause (#17649).
            let failure =
                homeboy::agents::agent_task_gate::placement::gate_execute_failure(&receipt);
            if let Some(path) = receipt_file {
                let bytes = serde_json::to_vec(&receipt).map_err(|error| {
                    homeboy::core::Error::internal_json(error.to_string(), None)
                })?;
                let path = std::path::Path::new(&path);
                let parent = path.parent().ok_or_else(|| {
                    homeboy::core::Error::invalid_argument(
                        "gate.receipt_file",
                        "receipt requires an owned directory",
                    )
                })?;
                std::fs::create_dir_all(parent)
                    .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
                let mut file = std::fs::OpenOptions::new();
                file.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    file.mode(0o600);
                }
                use std::io::Write;
                file.open(path)
                    .and_then(|mut file| file.write_all(&bytes))
                    .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
                let mut location = serde_json::json!({"schema":"homeboy/lab-gate-receipt-location/v1", "sha256":homeboy_engine_primitives::content_hash::sha256_hex(&bytes), "status":receipt.report.status, "readiness":receipt.readiness.as_ref().map(|value| value.get("status")), "executed":receipt.readiness.is_none()});
                if let Some(failure) = failure {
                    location["failure"] = failure;
                }
                return Ok((location, exit_code));
            }
            let mut value = serde_json::to_value(receipt).map_err(|error| {
                homeboy::core::Error::internal_json(
                    error.to_string(),
                    Some("serialize Lab gate receipt".to_string()),
                )
            })?;
            if let Some(failure) = failure {
                value["failure"] = failure;
            }
            Ok((value, exit_code))
        }
        AgentTaskCommand::Providers(providers_args) => review::providers(providers_args),
        AgentTaskCommand::Capacity(capacity_args) => capacity::capacity(capacity_args),
        AgentTaskCommand::Prompts(prompts_args) => prompts::prompts(prompts_args),
        AgentTaskCommand::Contract(contract_args) => contract::contract(contract_args),
        AgentTaskCommand::Auth(auth_args) => auth::auth(auth_args),
        AgentTaskCommand::Tool(tool_args) => match tool_args.command {
            tool::AgentTaskToolCommand::Dispatch(_) => {
                Err(homeboy::core::Error::validation_invalid_argument(
                    "agent-task tool dispatch",
                    "this internal bridge command is handled by the raw CLI runtime",
                    None,
                    None,
                ))
            }
        },
    }
}

#[cfg(test)]
mod progress_tests {
    use super::{
        cook_progress_message, cook_terminal_progress_message, next_machine_progress_message,
        CookProgressState, MAX_MACHINE_PROGRESS_LINES,
    };

    #[test]
    fn cook_json_names_its_run_id_at_the_top_level() {
        let continuation =
            serde_json::json!({"latest_run_id": "agent-task-1", "status": "in_flight"});
        let value = super::with_top_level_cook_run_id(continuation);
        assert_eq!(value["run_id"], "agent-task-1");
        let explicit = serde_json::json!({"run_id": "run-a", "latest_run_id": "run-b"});
        assert_eq!(
            super::with_top_level_cook_run_id(explicit)["run_id"],
            "run-a"
        );
    }

    #[test]
    fn non_tty_cook_progress_includes_durable_reconnect_commands() {
        // The formatter is the non-TTY client contract: callers can reconnect
        // after an interrupted observation without guessing the run identity.
        let message = cook_progress_message("provider_ready", None, Some("run-123"));
        assert!(message.contains("agent-task status run-123"));
        assert!(message.contains("agent-task status run-123 --watch"));
        assert!(message.contains("runs evidence run-123 --full"));
    }

    #[test]
    fn unchanged_heartbeats_keep_a_bounded_sampled_cadence() {
        // Repeating the same sentence is the flood the sampling cap exists to
        // prevent (#10455, #11087); only new information earns a line.
        for activity in [None, Some("no files written yet")] {
            let mut state = CookProgressState::default();
            let mut messages = Vec::new();
            for _ in 0..100 {
                if let Some(message) = next_machine_progress_message(
                    &mut state,
                    "heartbeat",
                    None,
                    Some("run-123"),
                    activity,
                    None,
                ) {
                    messages.push(message);
                }
            }

            assert_eq!(messages.len(), 3, "heartbeats must not scale with polls");
            assert!(messages
                .iter()
                .all(|message| message.contains("still running")));
        }
    }

    #[test]
    fn heartbeats_carry_the_provider_activity_that_diagnoses_a_stalled_cook() {
        // The whole point of #11482: the heartbeat has to say what the agent is
        // doing, not merely that something is running.
        let mut state = CookProgressState::default();

        let message = next_machine_progress_message(
            &mut state,
            "heartbeat",
            None,
            Some("run-123"),
            Some("no files written yet, 6m12s in `cargo test -p homeboy-agents`"),
            None,
        )
        .expect("first heartbeat is emitted");

        assert!(message.contains("no files written yet"));
        assert!(message.contains("cargo test -p homeboy-agents"));
    }

    #[test]
    fn a_changed_activity_earns_a_line_but_stays_bounded() {
        // An operator watching a cook must see the moment it stopped editing
        // and started compiling — bounded by the same total line budget.
        let mut state = CookProgressState::default();
        let mut messages = Vec::new();
        for sample in 0..100 {
            let activity = format!("no files written yet, {sample}s in `cargo test`");
            if let Some(message) = next_machine_progress_message(
                &mut state,
                "heartbeat",
                None,
                Some("run-123"),
                Some(&activity),
                None,
            ) {
                messages.push(message);
            }
        }

        assert_eq!(
            messages.len(),
            MAX_MACHINE_PROGRESS_LINES,
            "changing activity is still capped by the machine progress budget"
        );
    }

    #[test]
    fn terminal_machine_progress_is_emitted_after_the_heartbeat_budget() {
        let mut state = CookProgressState::default();
        for heartbeat in 0..MAX_MACHINE_PROGRESS_LINES {
            let activity = format!("sample {heartbeat}");
            assert!(next_machine_progress_message(
                &mut state,
                "heartbeat",
                None,
                Some("run-123"),
                Some(&activity),
                None,
            )
            .is_some());
        }

        let terminal = next_machine_progress_message(
            &mut state,
            "terminal",
            None,
            Some("run-123"),
            Some("failed"),
            Some("homeboy agent-task recover run-123"),
        )
        .expect("terminal outcome remains visible");

        assert_eq!(
            terminal,
            "Cook terminal: durable run `run-123`. Phase: terminal. Outcome: failed. Next: `homeboy agent-task status run-123`. Diagnose: `homeboy agent-task diagnose run-123 --full`. Recover: `homeboy agent-task recover run-123`."
        );
        assert_eq!(state.emitted_lines, MAX_MACHINE_PROGRESS_LINES + 1);
        assert!(next_machine_progress_message(
            &mut state,
            "terminal",
            None,
            Some("run-123"),
            Some("failed"),
            Some("homeboy agent-task recover run-123"),
        )
        .is_none());
        assert_eq!(state.emitted_lines, MAX_MACHINE_PROGRESS_LINES + 1);
    }

    #[test]
    fn terminal_progress_only_advertises_durably_legal_retries_on_tty_and_non_tty() {
        // Both output modes render this same terminal sentence. The durable
        // recovery action, not the process exit code, is its retry authority.
        let cases = [
            (
                "pre-execution",
                Some("homeboy agent-task recover run-123"),
                true,
            ),
            ("provider", None, false),
            ("gate", None, false),
            ("finalization", None, false),
            ("policy/nonretryable", None, false),
            ("success", None, false),
        ];

        for (path, retry_command, expects_retry) in cases {
            let outcome = (path != "success")
                .then_some("failed")
                .or(Some("succeeded"));
            let tty = cook_terminal_progress_message("run-123", outcome, retry_command);
            let non_tty = next_machine_progress_message(
                &mut CookProgressState::default(),
                "terminal",
                None,
                Some("run-123"),
                outcome,
                retry_command,
            )
            .expect("terminal progress is emitted once");

            assert_eq!(tty, non_tty, "{path} uses one terminal contract");
            assert_eq!(
                tty.contains("agent-task recover run-123"),
                expects_retry,
                "{path} retry guidance follows durable legal_actions"
            );
        }
    }
}

/// Every Cook submission result names its run at the top level as `run_id`,
/// so callers never dig through `latest_run_id` or nested provider state to
/// learn what they just started (#18059). An existing `run_id` is kept.
pub(crate) fn with_top_level_cook_run_id(mut value: Value) -> Value {
    let Value::Object(report) = &mut value else {
        return value;
    };
    if report.get("run_id").and_then(Value::as_str).is_some() {
        return value;
    }
    let run_id = report
        .get("latest_run_id")
        .and_then(Value::as_str)
        .or_else(|| {
            report
                .get("provider")
                .and_then(|provider| provider.get("run_id"))
                .and_then(Value::as_str)
        })
        .or_else(|| report.get("cook_id").and_then(Value::as_str))
        .map(str::to_string);
    if let Some(run_id) = run_id.filter(|run_id| !run_id.is_empty()) {
        report.insert("run_id".to_string(), Value::String(run_id));
    }
    value
}

pub(crate) fn command_json_value<T: Serialize>(value: T) -> homeboy::core::Result<Value> {
    serde_json::to_value(value)
        .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod output_projection_tests {
    use super::status::project_operator_output;
    use serde_json::json;

    const REALISTIC_OPERATOR_RESPONSE_MAX_BYTES: usize = 24 * 1024;

    fn production_shaped_evidence() -> serde_json::Value {
        let event = json!({ "timestamp": "2026-08-12T00:00:00Z", "message": "x".repeat(512) });
        json!({
            "hydrated_evidence": [{
                "kind": "provider-transcript",
                "uri": "file:///tmp/provider-transcript.json",
                "status": "ok",
                "content": {
                    "current_diff": "d".repeat(256 * 1024),
                    "transcript": "t".repeat(256 * 1024),
                    "runtime_log": "r".repeat(256 * 1024),
                    "body": "b".repeat(256 * 1024),
                    "raw_events": vec![event.clone(); 80],
                    "resource_timeline": vec![event; 80],
                }
            }],
            "artifact_refs": [{ "kind": "patch", "uri": "file:///tmp/change.patch" }],
            "next_actions": [{ "command": "homeboy agent-task status run-1" }],
            "identity": { "run_id": "run-1" },
            "gates": [{ "name": "check", "status": "passed" }],
        })
    }

    #[test]
    fn default_operator_projection_bounds_expanding_evidence_families() {
        let mut value = production_shaped_evidence();
        let original = value.clone();

        project_operator_output(&mut value);

        assert!(
            serde_json::to_vec(&value)
                .expect("serialize projection")
                .len()
                < REALISTIC_OPERATOR_RESPONSE_MAX_BYTES
        );
        let content = &value["hydrated_evidence"][0]["content"];
        for field in ["current_diff", "transcript", "runtime_log", "body"] {
            assert!(
                content[field].is_string(),
                "{field} keeps its string schema"
            );
            assert!(content[field].as_str().unwrap().len() < 256);
        }
        assert_eq!(content["raw_events"].as_array().unwrap().len(), 12);
        assert_eq!(content["raw_events_projection"]["omitted_items"], 68);
        assert_eq!(content["resource_timeline"].as_array().unwrap().len(), 12);
        assert_eq!(content["resource_timeline_projection"]["omitted_items"], 68);
        assert_eq!(
            value["next_actions"][0]["command"],
            "homeboy agent-task status run-1"
        );
        assert_eq!(value["identity"]["run_id"], "run-1");
        assert_eq!(value["gates"][0]["status"], "passed");
        assert_eq!(value["artifact_refs"], original["artifact_refs"]);
    }

    #[test]
    fn default_diagnosis_keeps_cause_and_refs_without_runtime_payloads() {
        let mut value = json!({
            "schema": "homeboy/agent-task-diagnose/v1",
            "run_id": "run-diagnosis",
            "state": "failed",
            "root_cause": {
                "class": "provider.process_stream",
                "message": "task worktree has no .git",
                "details": { "transcript": "t".repeat(256 * 1024) },
            },
            "hydrated_evidence": [{
                "kind": "provider-transcript",
                "uri": "file:///tmp/transcript.json",
                "status": "ok",
                "content": {
                    "body": "b".repeat(256 * 1024),
                    "runtime_log": "r".repeat(256 * 1024),
                    "raw_events": vec![json!({ "body": "event".repeat(512) }); 100],
                },
            }],
            "next_commands": ["homeboy runs evidence run-diagnosis --full"],
        });

        project_operator_output(&mut value);

        assert!(serde_json::to_vec(&value).unwrap().len() < REALISTIC_OPERATOR_RESPONSE_MAX_BYTES);
        assert_eq!(value["root_cause"]["class"], "provider.process_stream");
        assert_eq!(value["root_cause"]["message"], "task worktree has no .git");
        assert!(value["root_cause"]["details"]["transcript"]
            .as_str()
            .unwrap()
            .starts_with("[omitted"));
        assert_eq!(
            value["next_commands"][0],
            "homeboy runs evidence run-diagnosis --full"
        );
    }
}
