use clap::{ArgMatches, Command, FromArgMatches, Parser};
use std::collections::BTreeSet;
use std::io::{IsTerminal, Read, Write};
use std::process::Command as ProcessCommand;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::cli_surface::{
    command_safety_manifest_from_dynamic, command_surface_from, Cli, CommandSafetyManifest,
    CommandSurfaceCommandProvenance, CommandSurfaceDoctorReport, CommandSurfaceRegistry, Commands,
    DynamicCommandDescriptor, ExtensionCommandArgContract, ExtensionCommandArgsContract,
    ExtensionCommandHealth, ExtensionCommandManifest,
};
use crate::command_capability::{
    classify as classify_command_capability, homeboy_owned_args, CommandCapability,
};
use crate::commands;
use crate::commands::cli;
use crate::commands::output_runtime;
use crate::commands::utils::{args, entity_suggest, resource_policy, response as output};
use homeboy_core::extension::catalog::{is_extension_linked, load_all_extensions};
use homeboy_core::extension::readiness::ExtensionReadinessMode;
#[cfg(test)]
use homeboy_core::extension::readiness::READY_CHECK_SKIPPED_REASON;
use homeboy_core::extension::resolve::is_extension_compatible;
use homeboy_extension_contract::{
    api::v1::{
        ExtensionApiCatalogDiagnosticCode, ExtensionApiCatalogEntry, ExtensionApiCatalogRequest,
        ExtensionApiReadinessState, ExtensionApiReadinessStatus,
        EXTENSION_API_CATALOG_REQUEST_SCHEMA, EXTENSION_API_V1,
    },
    CliConfig, ExtensionCapability, ExtensionManifest as InstalledExtensionManifest,
};
use homeboy_runner_contract::{
    RunnerApiCapabilitiesRequest, RunnerApiCapabilitiesResponse, RunnerCapabilities,
    RUNNER_API_CAPABILITIES_REQUEST_SCHEMA, RUNNER_API_V1,
};
use homeboy_upgrade::upgrade;

pub(crate) const COOK_STARTUP_LAUNCHER_ID_ENV: &str = "HOMEBOY_COOK_STARTUP_LAUNCHER_ID";
const CONTROLLER_FALLBACK_RECONCILIATION_ENV: &str = "HOMEBOY_CONTROLLER_FALLBACK_RECONCILIATION";
const RELEASE_DEADLINE_CHILD_ENV: &str = "HOMEBOY_RELEASE_DEADLINE_CHILD";
const RELEASE_DEADLINE_SECS_ENV: &str = "HOMEBOY_RELEASE_DEADLINE_SECS";
const RELEASE_DISCOVERY_DEADLINE: Duration = Duration::from_secs(30);
const RELEASE_EXECUTION_DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);

const RELEASE_EXECUTION_STAGE: &str = "executing release pipeline";

/// Holds a local Cook's caller-visible identity before supervision starts.
struct CookStartupAdmission {
    store: homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: String,
    launcher_id: String,
    owns_launcher: bool,
}

impl CookStartupAdmission {
    fn establish(
        cli: &Cli,
        resolved: Option<&crate::commands::agent_task::AgentTaskCookArgs>,
    ) -> homeboy::core::Result<Option<Self>> {
        if cli.placement != crate::cli_surface::Placement::Local {
            return Ok(None);
        }
        let Commands::AgentTask(agent_task) = &cli.command else {
            return Ok(None);
        };
        let crate::commands::agent_task::AgentTaskCommand::Cook(cook) = &agent_task.command else {
            return Ok(None);
        };
        if cook.preview {
            return Ok(None);
        }

        let caller_workspace = crate::commands::agent_task::run::existing_cook_caller_workspace(
            resolved.unwrap_or(cook),
        )?;

        let cook_id = cook
            .dispatch
            .run_id
            .clone()
            .unwrap_or_else(crate::commands::route::new_cook_id);
        let inherited_launcher_id = std::env::var(COOK_STARTUP_LAUNCHER_ID_ENV).ok();
        let launcher_id = inherited_launcher_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let owns_launcher = inherited_launcher_id.is_none();
        let is_local_detached_child =
            std::env::var_os(homeboy::core::daemon::step_job::STEP_JOB_ID_ENV).is_some();
        let store =
            homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
        let mut record = if inherited_launcher_id.is_some() && is_local_detached_child {
            // The Cook step binds itself to the handoff its launcher claimed.
            // It inherits that launcher's id for the binding, but is not
            // permitted to reclaim custody: a killed pre-binding parent must
            // remain reclaimable by the next operator invocation.
            store.read_record_bounded(&cook_id)?
        } else {
            homeboy::agents::agent_task_lifecycle::claim_detached_cook_handoff_parent_in_store(
                &store,
                &cook_id,
                &launcher_id,
            )?
        };
        if let Some(workspace) = caller_workspace {
            record = store.bind_caller_workspace(&cook_id, &workspace)?;
        }
        std::env::set_var(COOK_STARTUP_LAUNCHER_ID_ENV, &launcher_id);
        let Some(handoff) = record.detached_handoff() else {
            return Ok(None);
        };
        let progress_is_current = record.cook_progress_phase() == Some("pre_supervisor");
        if !record.state().is_terminal()
            && matches!(
                handoff.admission,
                homeboy::agents::agent_task_lifecycle::DetachedAdmission::PreSupervisor
                    | homeboy::agents::agent_task_lifecycle::DetachedAdmission::StepAdmitted
            )
            && handoff.launcher_id() == Some(launcher_id.as_str())
            && !progress_is_current
        {
            if let Err(error) = homeboy::agents::agent_task_lifecycle::record_cook_progress_in_store(
                &store,
                &cook_id,
                "pre_supervisor",
                0,
                Some("Cook identity is durable; preparing local supervision"),
            ) {
                let _ = homeboy::agents::agent_task_lifecycle::fail_claimed_detached_cook_handoff_parent_in_store(
                    &store,
                    &cook_id,
                    &launcher_id,
                    &error.message,
                );
                return Err(error);
            }
            eprintln!(
                "{}",
                serde_json::json!({
                    "schema": "homeboy/agent-task-admission-progress/v1",
                    "run_id": cook_id,
                    "launcher_id": launcher_id,
                    "state": "pending",
                    "phase": "pre_supervisor",
                    "status_command": format!("homeboy agent-task status {cook_id}"),
                })
            );
        }
        Ok(Some(Self {
            store,
            cook_id,
            launcher_id,
            owns_launcher,
        }))
    }

    fn fail(&mut self, reason: &str) {
        if !self.owns_launcher {
            return;
        }
        let Ok(record) = self.store.read_record_bounded(&self.cook_id) else {
            return;
        };
        let Some(handoff) = record.detached_handoff() else {
            return;
        };
        // This process may fail only the startup claim it owns. A replay
        // or a transferred local launcher has a different token and must retain
        // its own handoff custody.
        if record.state().is_terminal()
            || handoff.admission
                != homeboy::agents::agent_task_lifecycle::DetachedAdmission::PreSupervisor
            || handoff.launcher_id() != Some(self.launcher_id.as_str())
            || handoff.launcher_pid() != Some(std::process::id())
            || handoff.materializing_attempt_run_id.is_some()
        {
            return;
        }
        let _ = homeboy::agents::agent_task_lifecycle::fail_claimed_detached_cook_handoff_parent_in_store(
            &self.store,
            &self.cook_id,
            &self.launcher_id,
            reason,
        );
    }
}

pub(crate) fn persist_cook_stdin_replay_prompt(
    data_root: &std::path::Path,
    cook_id: &str,
    prompt: &str,
) -> homeboy::core::Result<std::path::PathBuf> {
    use std::io::Write;

    let category = data_root.join("cook-replay-inputs");
    let cook_root = category.join(homeboy::core::paths::sanitize_path_segment(cook_id));
    let root = cook_root.join(Uuid::new_v4().to_string());
    for directory in [&category, &cook_root, &root] {
        std::fs::create_dir_all(directory).map_err(|error| {
            homeboy::core::Error::internal_io(
                error.to_string(),
                Some(format!(
                    "create Cook replay input directory {}",
                    directory.display()
                )),
            )
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for directory in [&category, &cook_root, &root] {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).map_err(
                |error| {
                    homeboy::core::Error::internal_io(
                        error.to_string(),
                        Some(format!(
                            "protect Cook replay input directory {}",
                            directory.display()
                        )),
                    )
                },
            )?;
        }
    }
    let path = root.join("prompt.stdin");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&path).map_err(|error| {
            homeboy::core::Error::internal_io(
                error.to_string(),
                Some(format!(
                    "create Cook replay prompt snapshot {}",
                    path.display()
                )),
            )
        })?;
        file.write_all(prompt.as_bytes()).map_err(|error| {
            homeboy::core::Error::internal_io(
                error.to_string(),
                Some(format!(
                    "write Cook replay prompt snapshot {}",
                    path.display()
                )),
            )
        })?;
        file.sync_all().map_err(|error| {
            homeboy::core::Error::internal_io(
                error.to_string(),
                Some(format!(
                    "sync Cook replay prompt snapshot {}",
                    path.display()
                )),
            )
        })?;
        Ok(path.clone())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&root);
    }
    result
}

impl Drop for CookStartupAdmission {
    fn drop(&mut self) {
        self.fail("local Cook exited before runtime admission or handoff materialization");
    }
}

fn release_stage_deadline(stage: &str) -> Duration {
    if stage == RELEASE_EXECUTION_STAGE {
        RELEASE_EXECUTION_DEADLINE
    } else {
        RELEASE_DISCOVERY_DEADLINE
    }
}

fn release_deadline(override_secs: Option<u64>, stage: &str) -> Duration {
    override_secs
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| release_stage_deadline(stage))
}

/// Stage the watchdog should track after a child stderr `line`, or `None` to
/// keep the current stage.
///
/// Explicit `[release] stage: <name>` markers always win. Other `[release] ...`
/// lines name a sub-step for discovery-phase diagnostics, but once the release
/// has entered the execution stage they must not demote it: quality gates
/// (lint, tests) run inside that stage and emit their own `[release]` progress
/// lines, and downgrading to the discovery window would kill a live gate after
/// 30s of quiet subprocess output (#15069).
fn release_stage_after_line(current: &str, line: &str) -> Option<String> {
    if let Some(value) = line.strip_prefix("[release] stage: ") {
        return Some(value.to_string());
    }
    if current == RELEASE_EXECUTION_STAGE {
        return None;
    }
    line.strip_prefix("[release]")
        .map(|rest| rest.trim_start().to_string())
}

fn release_deadline_expired(idle_for: Duration, deadline: Duration) -> bool {
    idle_for >= deadline
}

/// Run release commands in a killable child. Release resolution uses synchronous
/// filesystem and git calls, so a timer in this process could report a timeout
/// while the blocked call kept the CLI alive indefinitely.
fn run_release_with_deadline(args: &[String]) -> Option<std::process::ExitCode> {
    if std::env::var_os(RELEASE_DEADLINE_CHILD_ENV).is_some()
        || args.get(1).map(String::as_str) != Some("release")
    {
        return None;
    }

    let deadline_override = std::env::var(RELEASE_DEADLINE_SECS_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0);
    let executable = std::env::current_exe().ok()?;
    let mut child = ProcessCommand::new(executable)
        .args(args.iter().skip(1))
        .env(RELEASE_DEADLINE_CHILD_ENV, "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let stderr = child.stderr.take()?;
    // Both pipes must be drained while the child runs. A pipe holds about 64 KiB
    // before a write blocks, and release output is far larger: `release
    // changelog` emits roughly 480 KB. Reading stdout only after the child exits
    // therefore deadlocks -- the child blocks writing, the parent blocks waiting,
    // and the deadline fires against a command that had already finished its
    // work. Buffer it on a thread and print it only on success, so a timeout
    // still emits one clean envelope instead of partial output.
    let mut child_stdout = child.stdout.take()?;
    let stdout_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = child_stdout.read_to_end(&mut bytes);
        bytes
    });
    let stage = Arc::new(Mutex::new(String::from("startup")));
    let stage_for_reader = Arc::clone(&stage);
    let last_progress = Arc::new(AtomicU64::new(0));
    let progress_for_reader = Arc::clone(&last_progress);
    let stderr_thread = thread::spawn(move || {
        let mut stderr = stderr;
        let mut buffer = [0_u8; 4096];
        let mut pending = Vec::new();
        while let Ok(bytes) = stderr.read(&mut buffer) {
            if bytes == 0 {
                break;
            }
            progress_for_reader.fetch_add(1, Ordering::Relaxed);
            let chunk = &buffer[..bytes];
            let _ = std::io::stderr().write_all(chunk);
            let _ = std::io::stderr().flush();
            pending.extend_from_slice(chunk);
            while let Some(index) = pending.iter().position(|byte| *byte == b'\n') {
                let line = String::from_utf8_lossy(&pending[..index])
                    .trim()
                    .to_string();
                if let Ok(mut current) = stage_for_reader.lock() {
                    if let Some(next) = release_stage_after_line(&current, &line) {
                        *current = next;
                    }
                }
                pending.drain(..=index);
            }
        }
    });

    let started = Instant::now();
    let mut last_progress_at = started;
    let mut observed_progress = 0;
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = stderr_thread.join();
                if let Ok(bytes) = stdout_thread.join() {
                    let _ = std::io::stdout().write_all(&bytes);
                    let _ = std::io::stdout().flush();
                }
                return Some(std::process::ExitCode::from(
                    status.code().unwrap_or(1).try_into().unwrap_or(1),
                ));
            }
            Ok(None) => {
                // The child is allowed to run as long as it keeps producing output;
                // the deadline is an inactivity window, not a pipeline runtime cap.
                let observed = last_progress.load(Ordering::Relaxed);
                if observed != observed_progress {
                    observed_progress = observed;
                    last_progress_at = Instant::now();
                }
                let current_stage = stage
                    .lock()
                    .map(|current| current.clone())
                    .unwrap_or_else(|_| "unknown".to_string());
                let deadline = release_deadline(deadline_override, &current_stage);
                if release_deadline_expired(last_progress_at.elapsed(), deadline) {
                    break true;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break false,
        }
    };

    if timed_out {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_thread.join();
        // Discard buffered stdout: a timeout emits its own envelope, and partial
        // output ahead of it would hand the caller two conflicting results.
        let _ = stdout_thread.join();
        let stalled_stage = stage
            .lock()
            .map(|current| current.clone())
            .unwrap_or_else(|_| "unknown".to_string());
        let deadline = release_deadline(deadline_override, &stalled_stage);
        let error = crate::core::Error::release_deadline_exceeded(
            format!(
                "release command made no progress for {}s while stalled in stage `{stalled_stage}`",
                deadline.as_secs(),
            ),
            stalled_stage,
            deadline.as_secs(),
        );
        crate::commands::output_runtime::emit_json_result_for_identity(
            Err(error),
            None,
            124,
            &crate::commands::utils::response::CommandIdentity::top_level("release"),
        );
        return Some(std::process::ExitCode::from(124));
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = stderr_thread.join();
    let _ = stdout_thread.join();
    None
}

#[cfg(test)]
mod release_deadline_tests {
    use super::{
        release_deadline, release_deadline_expired, release_stage_after_line,
        RELEASE_EXECUTION_DEADLINE,
    };
    use std::time::Duration;

    #[test]
    fn child_without_progress_expires_and_reports_typed_error() {
        let deadline = Duration::from_secs(2);
        assert!(release_deadline_expired(Duration::from_secs(2), deadline));
        let error = crate::core::Error::release_deadline_exceeded(
            "stalled in stage `resolving component`",
            "resolving component",
            2,
        );
        assert_eq!(error.code.as_str(), "release_deadline_exceeded");
        assert!(error.details["recovery"]
            .as_str()
            .unwrap()
            .contains("HOMEBOY_RELEASE_DEADLINE_SECS"));
    }

    #[test]
    fn deadline_changes_from_discovery_to_execution_and_override_is_explicit() {
        assert_eq!(
            release_deadline(None, "resolving component"),
            Duration::from_secs(30)
        );
        assert_eq!(
            release_deadline(None, "executing release pipeline"),
            RELEASE_EXECUTION_DEADLINE
        );
        assert_eq!(
            release_deadline(Some(7), "executing release pipeline"),
            Duration::from_secs(7)
        );
    }

    #[test]
    fn gate_output_lines_do_not_demote_the_execution_stage() {
        let mut stage = String::from("startup");
        for line in [
            "[release] stage: executing release pipeline",
            "[release] Running lint (wordpress)...",
            "[release] Running tests (scripts.test)...",
        ] {
            if let Some(next) = release_stage_after_line(&stage, line) {
                stage = next;
            }
        }
        assert_eq!(stage, "executing release pipeline");
    }

    #[test]
    fn discovery_sub_steps_still_track_and_explicit_stage_markers_always_win() {
        assert_eq!(
            release_stage_after_line("startup", "[release] version show: resolving component"),
            Some("version show: resolving component".to_string())
        );
        assert_eq!(
            release_stage_after_line("executing release pipeline", "[release] stage: publishing"),
            Some("publishing".to_string())
        );
        assert_eq!(
            release_stage_after_line("startup", "unrelated output"),
            None
        );
    }

    #[test]
    fn gate_longer_than_discovery_window_stays_alive_while_silent_or_chatty() {
        // Simulate a 2-minute test gate: the stage is fixed at execution, so
        // the watchdog applies the execution deadline, not the 30s window.
        let mut stage = String::from("executing release pipeline");
        if let Some(next) =
            release_stage_after_line(&stage, "[release] Running tests (scripts.test)...")
        {
            stage = next;
        }
        let deadline = release_deadline(None, &stage);
        assert_eq!(deadline, RELEASE_EXECUTION_DEADLINE);
        // Silent gate output for two minutes: still within the inactivity window.
        assert!(!release_deadline_expired(
            Duration::from_secs(120),
            deadline
        ));
        // A chatty gate resets the idle clock on every chunk.
        assert!(!release_deadline_expired(Duration::from_secs(1), deadline));
        // A genuinely stalled gate still trips the deadline.
        assert!(release_deadline_expired(deadline, deadline));
    }
}

/// The host placement policy, when it denies local execution and this command
/// is a workload (lint, test, build, bench, fuzz, trace, workload, review in
/// every shape, Cook). Read-only and controller-owned commands are not
/// workloads; neither is `agent-task recover`, whose step enforces the policy
/// where its work executes, nor maintenance of this host. No environment
/// marker exempts a process: a denying host never runs workloads,
/// so a process on it is on the controller.
fn host_placement_denial(
    cli: &Cli,
) -> Option<crate::core::placement_policy::EffectivePlacementPolicy> {
    resource_policy::hot_command_for_cli(cli)?;
    crate::core::placement_policy::local_denial()
}

/// Refuse, before anything is spawned or admitted, every workload request the
/// host placement policy forbids: an explicit local placement, and a workload
/// shape with no Lab route. Lab-routable workloads continue with a required
/// Lab placement that fails with the same error when no runner is ready.
/// `agent-task recover` is not a workload, but its placement is the step's, so
/// only an explicit local one is refused here.
fn enforce_host_placement_policy(cli: &Cli) -> crate::core::Result<()> {
    let hot = resource_policy::hot_command_for_cli(cli);
    let label = match &hot {
        Some(hot) => hot.label,
        None if resource_policy::is_step_coordination(&cli.command) => "agent-task recover",
        None => return Ok(()),
    };
    let Some(denial) = crate::core::placement_policy::local_denial() else {
        return Ok(());
    };
    if matches!(
        cli.placement,
        crate::cli_surface::Placement::Local | crate::cli_surface::Placement::LabOrLocal
    ) {
        return Err(crate::core::placement_policy::local_denied_by_host_error(
            &denial,
            &format!("`{label}`: the requested local placement is refused"),
            cli.runner.as_deref(),
            None,
        ));
    }
    let Some(hot) = hot else {
        return Ok(());
    };
    if !hot.lab_offload_supported {
        return Err(crate::core::placement_policy::local_denied_by_host_error(
            &denial,
            &format!(
                "`{}` has no Lab route and would run on this host",
                hot.label
            ),
            cli.runner.as_deref(),
            hot.lab_offload_unsupported_reason,
        ));
    }
    Ok(())
}

fn validate_extension_maintenance_placement(cli: &Cli) -> crate::core::Result<()> {
    // The synchronous runner-resident path does not stage a workspace. The
    // default detached route cannot stage these commands at all.
    if cli.detach_after_handoff()
        && !resource_policy::is_host_maintenance(cli)
        && matches!(&cli.command, Commands::Extension(args) if args.acts_on_installed_extension())
    {
        return Err(crate::core::Error::validation_invalid_argument(
            "placement",
            "Detached Lab placement cannot maintain runner-installed extensions. Run `homeboy runner exec <runner-id> -- homeboy extension refresh <installed-id>` instead.",
            cli.runner.clone(),
            None,
        ));
    }
    Ok(())
}

fn generic_route_policy_snapshot(
    cli: &Cli,
    selected_runner_id: Option<String>,
) -> crate::core::parsed_command_preflight::GenericRoutePolicySnapshot {
    // Placement needs policy, not the source or extension requirements of a
    // materialized offload. In particular, don't resolve a Review target here.
    let command = resource_policy::lab_contract_for_cli(cli);
    crate::core::parsed_command_preflight::GenericRoutePolicySnapshot {
        command_supports_lab: command.is_some(),
        automatic_authorized: command.as_ref().is_some_and(|command| {
            cli.runner.is_some()
                || resource_policy::is_cook_id_route(&cli.command)
                || crate::core::lab_routing::authorizes_policy_lab_runner(
                    command,
                    cli.placement,
                    crate::core::lab_routing::captured_pressure_severity().as_deref(),
                )
        }),
        selected_runner_id,
    }
}

pub(crate) fn runner_satisfies_admission_capabilities(
    runner_id: &str,
    required: &BTreeSet<&str>,
) -> crate::core::Result<bool> {
    if required.is_empty() {
        return Ok(true);
    }
    let inventory = capabilities_from_response(
        crate::runner::runners::RunnerDiscoveryService::capabilities_api(
            &RunnerApiCapabilitiesRequest {
                schema: RUNNER_API_CAPABILITIES_REQUEST_SCHEMA.to_string(),
                api_version: RUNNER_API_V1,
                runner_id: runner_id.to_string(),
            },
        )?,
    )?;
    Ok(runner_inventory_satisfies_admission_capabilities(
        &inventory, required,
    ))
}

fn capabilities_from_response(
    response: RunnerApiCapabilitiesResponse,
) -> crate::core::Result<RunnerCapabilities> {
    if let Some(failure) = response.failure {
        let failure_code = serde_json::to_value(failure.code)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string));
        return Err(crate::core::Error::validation_invalid_argument(
            "runner_api.capabilities",
            failure.message,
            failure_code,
            None,
        ));
    }

    response.capabilities.ok_or_else(|| {
        crate::core::Error::validation_invalid_argument(
            "runner_api.capabilities",
            "Runner API capabilities response omitted both capabilities and failure",
            None,
            None,
        )
    })
}

pub(crate) fn runner_inventory_satisfies_admission_capabilities(
    inventory: &crate::runner::runners::RunnerCapabilities,
    required: &BTreeSet<&str>,
) -> bool {
    required.iter().all(|required| {
        inventory.capabilities.contains(*required) || inventory.runtime_ids.contains(*required)
    })
}

/// Selects the runner for an admitted non-local Cook: `Ok(runner_id)`, or
/// `Err(reason)` when no runner is currently eligible.
pub(crate) fn select_unmaterialized_cook_runner(
    runner_ref: Option<&str>,
    required: &BTreeSet<&str>,
) -> crate::core::Result<Result<String, String>> {
    use crate::runner::runners::LabRunnerReadinessState as Readiness;
    let eligible = |runner_id: String| -> crate::core::Result<Result<String, String>> {
        Ok(
            if runner_satisfies_admission_capabilities(&runner_id, required)? {
                Ok(runner_id)
            } else {
                Err(format!(
                    "runner `{runner_id}` does not satisfy required provider capabilities"
                ))
            },
        )
    };
    if let Some(runner_id) = runner_ref {
        let snapshot = crate::runner::runners::runner_admission_snapshot(
            runner_id,
            None,
            crate::runner::runners::RunnerAdmissionReadiness::Observation,
        )?;
        if snapshot.summary.accepting_jobs {
            return eligible(runner_id.to_string());
        }
        return Ok(Err(snapshot.summary.next_action.unwrap_or_else(|| {
            format!("runner `{runner_id}` is not accepting jobs")
        })));
    }
    let readiness = crate::runner::refresh_lab_runner_readiness_for_admission()?;
    // A capacity-blocked runner is not eligible: admission reports the
    // readiness reason instead of queueing work behind the busy runner.
    let selection = match readiness.state {
        Readiness::ConnectedReady => readiness.selected_runner_id.clone(),
        _ => None,
    };
    match selection {
        Some(runner_id) => eligible(runner_id),
        None => Ok(Err(readiness.reasons.first().cloned().unwrap_or_else(
            || "no configured Lab runner currently satisfies admission policy".to_string(),
        ))),
    }
}

pub struct CliRuntime {
    extension_discovery: OnceLock<ExtensionCliDiscovery>,
}

struct ExtensionCliCommand {
    tool: String,
    project_id: String,
    args: Vec<String>,
}

struct ExtensionCliInfo {
    tool: String,
    descriptor: DynamicCommandDescriptor,
    project_id_help: Option<String>,
    args_help: Option<String>,
    examples: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct ExtensionCliHealth {
    load_error: Option<String>,
    broken_link_ids: Vec<String>,
}

struct ExtensionCliDiscovery {
    info: Vec<ExtensionCliInfo>,
    health: ExtensionCliHealth,
}

struct ComposedCommandRegistry {
    command: Command,
    provenance: Vec<CommandSurfaceCommandProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupFastPath {
    Help,
    Version,
    Identity,
}

/// Payload a startup fast path emits. Resolving the payload separately from
/// printing it keeps the user-visible `--help` surface reachable from tests:
/// rendering help inline is why the root-help tests could only assert against a
/// builder the binary never called.
enum StartupFastPathOutput {
    Help(String),
    ArgumentError(String),
    Version(String),
    Identity(serde_json::Value),
}

fn startup_fast_path_output(
    runtime: &CliRuntime,
    args: &[String],
) -> Option<StartupFastPathOutput> {
    Some(match startup_fast_path(args)? {
        // Root help renders the augmented command because extension-provided
        // subcommands are part of the user-visible surface; the static derive
        // command hides every one of them. Discovery here is metadata-only: it
        // reads installed manifests and broken symlinks, and spawns nothing.
        // Rendered help never displays readiness, so probing it was pure cost
        // on the hottest command in the CLI (#10616).
        StartupFastPath::Help => {
            // Fall through to normal parsing rather than asserting. This used
            // to `expect_err`, so any argv the fast path read as help but clap
            // parsed successfully aborted the process instead of running the
            // command (#11577). The fast path is an optimization; disagreeing
            // with clap must cost a slow path, never a panic.
            let Err(error) = runtime.build_augmented_command().try_get_matches_from(args) else {
                return None;
            };
            if error.kind() == clap::error::ErrorKind::DisplayHelp {
                match project_startup_help_options(args) {
                    Ok(()) => StartupFastPathOutput::Help(error.to_string()),
                    Err(error) => StartupFastPathOutput::ArgumentError(format!("error: {error}\n")),
                }
            } else {
                // A request containing Homeboy's help flag must never initialize
                // the runtime just to report invalid arguments.
                StartupFastPathOutput::ArgumentError(error.to_string())
            }
        }
        StartupFastPath::Version => {
            StartupFastPathOutput::Version(upgrade::current_build_version())
        }
        StartupFastPath::Identity => {
            StartupFastPathOutput::Identity(crate::commands::self_cmd::identity_report())
        }
    })
}

pub fn run_startup_fast_path(args: &[String]) -> Option<std::process::ExitCode> {
    CliRuntime::new().run_startup_fast_path(args)
}

/// Reject the retired root `update` spelling before building any CLI command
/// surface. Constructing that surface discovers extensions, which is unrelated
/// to a local typo diagnostic and can block on a damaged installation.
pub fn run_update_help_fast_path(args: &[String]) -> Option<std::process::ExitCode> {
    let diagnostic = update_help_diagnostic(args)?;
    eprint!("{diagnostic}");
    Some(std::process::ExitCode::from(2))
}

pub fn update_help_diagnostic(args: &[String]) -> Option<&'static str> {
    let owned_args = homeboy_owned_args(args.get(1..)?);
    if owned_args.first().map(String::as_str) != Some("update")
        || !owned_args.iter().any(|arg| arg == "--help" || arg == "-h")
    {
        return None;
    }
    Some(
        "error: unrecognized subcommand 'update'\n\n  tip: a similar subcommand exists: 'upgrade'\n\nUsage: homeboy <COMMAND>\n\nFor more information, try '--help'.\n",
    )
}

fn emit_startup_fast_path_output(output: StartupFastPathOutput) -> std::process::ExitCode {
    let exit_code = match &output {
        StartupFastPathOutput::ArgumentError(_) => std::process::ExitCode::from(2),
        _ => std::process::ExitCode::SUCCESS,
    };
    match output {
        StartupFastPathOutput::Help(help) => print!("{help}"),
        StartupFastPathOutput::ArgumentError(error) => eprint!("{error}"),
        StartupFastPathOutput::Version(version) => println!("{version}"),
        StartupFastPathOutput::Identity(identity) => {
            output_runtime::emit_json_result_for_identity(
                Ok(identity),
                None,
                0,
                &output::CommandIdentity::with_operation("self", "identity"),
            );
        }
    }

    exit_code
}

pub(crate) fn current_augmented_command_safety_manifest() -> CommandSafetyManifest {
    let discovery = collect_extension_cli_info();
    let dynamic_descriptors = discovery
        .info
        .iter()
        .map(|info| info.descriptor.clone())
        .collect::<Vec<_>>();

    command_safety_manifest_from_dynamic(
        command_surface_from(build_augmented_command(&discovery.info, &discovery.health)),
        &dynamic_descriptors,
    )
}

pub(crate) fn current_augmented_command_contract() -> clap::Command {
    let discovery = collect_extension_cli_info_metadata_only();
    build_augmented_command(&discovery.info, &discovery.health)
}

/// Register every provider hook the CLI wires before the startup terminal-run
/// reconcile.
///
/// Split out of [`CliRuntime::run_from_args`] so the set of registrations is a
/// named, callable list instead of an inline sequence no test could reach. An
/// omission here is silent at runtime — a boxed provider registry with an empty
/// slot dispatches to its no-op — so the completeness test calls this and
/// [`register_startup_providers_after_reconcile`], the wiring the binary performs.
///
/// Order is load-bearing and preserved verbatim from the original inline block.
pub fn register_startup_providers_before_reconcile() {
    // Register the config-level artifact_root resolver before any command runs
    // so paths::artifact_root() can honor global config without paths depending
    // on the defaults layer (breaks the paths <-> defaults dependency cycle).
    crate::core::paths::set_config_artifact_root_resolver(|| {
        crate::core::defaults::load_config().artifact_root
    });
    // Register optional feature crates' config entities with core so their
    // IDs/aliases participate in cross-entity collision detection. Core owns
    // the collision invariant but must not depend on these optional features.
    // Register the in-core release provider so core's status mechanics
    // (fleet/project/context/git change reporting/tag-gap) get deploy+release
    // behavior through the hook. Moves out with deploy/release when they
    // become the homeboy-release crate.
    crate::release::provider_impl::register();
    crate::release::register_action_delegate();
    homeboy_core::extension::component_script::register_component_script_runner();
    homeboy_core::extension::build::register_component_build_runner();
    homeboy_core::extension::lifecycle::register_component_install_runner();
    // Register the rig toolchain provider so core's extension exec-env
    // builder can prepend the rig toolchain PATH.
    crate::rig::provider::register();
    // Register the runner-evidence provider so observation::runs_service can
    // enrich run/artifact lookups with live runner + daemon evidence without
    // core depending on runner behavior. (Runner is still in-crate today;
    // this registration is the seam that lets it become its own crate.)
    crate::runner::register_runner_evidence_provider();
    // Register the runner job-preparation provider so api_jobs can compute
    // the secret-env plan and validate workload dispatch for remote-runner
    // jobs without core depending on runner behavior.
    crate::runner::register_runner_job_preparation_provider();
    crate::runner::register_runner_staging_provider();
    // Register the lab-workspace provenance provider so the agent-task
    // scheduler can verify lab-materialized workspaces without core depending
    // on runner behavior.
    crate::runner::register_lab_workspace_provenance_provider();
    // Register the runner-continuation provider so the agent-task lifecycle
    // can reconcile and resume runs dispatched to a remote runner without
    // core depending on runner behavior.
    crate::runner::register_runner_continuation_provider();
}

/// Register every provider hook the CLI wires after the startup terminal-run
/// reconcile.
///
/// Takes the agent-task config rather than loading it so the completeness test
/// can drive the full registration sequence without touching the ambient home
/// directory.
pub fn register_startup_providers_after_reconcile(
    agent_task: &crate::core::defaults::AgentTaskConfig,
) -> Result<(), crate::core::error::Error> {
    // Register the runner daemon-exec driver so the daemon's /exec endpoint
    // can prepare and run a runner job as a local child without core
    // depending on runner process-execution behavior.
    crate::runner::register_runner_daemon_exec_driver();
    // Lab owns its durable staging/dispatch controller-job interpretation;
    // core only owns the generic daemon lifecycle.
    crate::runner::register_lab_staging_controller_driver();
    crate::agents::agent_task_service::register_promotion_job_driver();
    // Register the agent-task orchestration driver so the daemon's
    // orchestration tick can reconcile orphaned `running` records without core
    // depending on the agent-task subsystem. Loop waits are owned by their
    // durable Work jobs below rather than this unrelated periodic sweep.
    crate::agents::agent_task_service::register_orchestration_driver();
    crate::commands::agent_task::capacity::register_capacity_snapshot_provider();
    crate::commands::agent_task::history::register_task_history_resource();
    crate::commands::route::register_execution_orchestration();
    crate::agents::agent_task_service::register_controller_upgrade_admission_provider();
    // Terminal-run retention prunes a Cook's directory only once the Cook
    // layer says it settled.
    crate::agents::agent_task_service::register_cook_retention();
    // New orchestration submissions share one versioned lifecycle driver.
    crate::agents::agent_task_service::register_work_job_driver();
    // A detached Cook is a daemon `step`: the daemon spawns it with the
    // environment its launcher admitted and reconciles its Cook record when
    // the child exits.
    crate::agents::agent_task_service::register_cook_step_hooks();
    crate::agents::recovery_action::register_preflight(
        crate::commands::agent_task::recover::recovery_preflight,
    );
    crate::agents::recovery_action::register_dispatcher(
        crate::commands::route::reconstruct_cook_attempt_dispatcher,
    );
    // A workflow instance is a daemon job that submits `step` jobs and
    // evaluates gates; it never runs work itself.
    homeboy::core::daemon::workflow_job::register_workflow_job_driver();
    // The daemon registers built-in cadences (`homeboy.retention`) through
    // the same admission the CLI uses.
    crate::commands::workflow::register_builtin_cadence_factory();
    crate::commands::cleanup::register_cleanup_job_driver();
    // The configured acceptance verifier is the one registration that is
    // conditional: `register_acceptance_verifier_from_config` is a no-op when
    // no verifier is configured, which is why the completeness test treats
    // that registry as deliberately optional.
    crate::agents::agent_task_lifecycle::register_acceptance_verifier_from_config(agent_task)?;
    crate::runner::enable_production_lab_staging();
    // Register Runner as a config entity so it participates in config
    // id/alias collision detection, mirroring how feature crates register
    // their own entities (moves into the runner crate once extracted).
    crate::runner::register_runner_config_entity();
    // Register the runner-upgrade provider so the core upgrade flow can
    // refresh configured runners without depending on runner behavior.
    crate::runner::register_runner_upgrade();
    // Register the runner-eligibility check so a `step` that waits for a
    // runner spawns only once that runner accepts jobs.
    crate::runner::register_runner_availability_provider();
    // Register the Lab-offload provider so core's lab_routing can execute an
    // offload without depending on runner behavior.
    crate::runner::register_runner_lab_offload_provider();
    crate::runner::gate_transport::register();
    crate::runner::set_gate_runner_resolver(
        crate::commands::agent_task::gate_contract::declared_lab_gate_runner,
    );
    // Register the orchestration service behind daemon HTTP control-plane
    // routes without making core depend on the agent-task subsystem.
    crate::agents::orchestration::register();
    // Register the agent-task terminal-recovery provider so core's job store
    // can recover terminal jobs from durable agent-task runs.
    crate::agents::api_jobs_terminal_recovery::register();
    // Register per-attempt storage reclamation so the daemon's maintenance
    // pass runs the cleanup planner without core depending on the command.
    crate::commands::cleanup::register_storage_maintenance();
    // Register runner unit health so the daemon's tick announces a failed or
    // restart-looping runner without core depending on the runner layer.
    crate::runner::register_runner_health_provider();
    // Register the pass that finishes interrupted runner execs from the daemon.
    crate::runner::register_runner_exec_recovery_provider();
    // Register the agent-task secret provider so core's trace secret
    // resolution can consult the agent-task secret store.
    crate::agents::agent_task_secrets::register();
    // Register the extension provider-discovery validator so core's
    // extension install/repair can verify declared agent-runtime providers.
    // Register the command-label resolver so core::runner can map dispatched
    // argv to a hot-command label without depending on the full CLI parser.
    crate::runner::set_command_label_resolver(|argv| {
        let cli = <crate::cli_surface::Cli as clap::Parser>::try_parse_from(argv).ok()?;
        let contract = cli.command.portability_contract().lab_command()?;
        Some(contract.hot_label.to_string())
    });
    // Register the agent-task dispatch resolver so core::runner can extract a
    // cook dispatch command from argv without depending on the CLI parser.
    crate::runner::set_agent_task_dispatch_resolver(|argv| {
        let cli =
            <crate::cli_surface::Cli as clap::Parser>::try_parse_from(argv).map_err(|error| {
                crate::core::error::Error::validation_invalid_argument(
                    "agent-task",
                    "failed to parse agent-task arguments while compiling Lab provider policy",
                    Some(error.to_string()),
                    None,
                )
            })?;
        Ok(match cli.command {
            crate::cli_surface::Commands::AgentTask(agent_task) => match agent_task.command {
                crate::commands::agent_task::AgentTaskCommand::Cook(cook) => {
                    Some(cook.dispatch.into())
                }
                _ => None,
            },
            _ => None,
        })
    });
    // Register the Lab-runner hint provider so core::runner can compose
    // `--runner`/`--placement` unsupported errors from the command-spec table
    // without depending on `command_contract`.
    crate::runner::set_lab_runner_hint_provider(|| {
        let summary = crate::command_contract::lab_runner_support_summary();
        crate::runner::LabRunnerHint {
            hint: summary.hint,
            unsupported_message: summary.unsupported_message,
        }
    });

    Ok(())
}

impl CliRuntime {
    pub fn new() -> Self {
        Self {
            extension_discovery: OnceLock::new(),
        }
    }

    pub fn run_startup_fast_path(&self, args: &[String]) -> Option<std::process::ExitCode> {
        startup_fast_path_output(self, args).map(emit_startup_fast_path_output)
    }

    pub fn run_from_args(&self, args: Vec<String>) -> std::process::ExitCode {
        crate::invocation::run(|| self.run_from_args_inner(args, live_lab_readiness))
    }

    fn run_from_args_inner(
        &self,
        args: Vec<String>,
        observe_lab: impl Fn(
            Option<&str>,
        ) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness>,
    ) -> std::process::ExitCode {
        match homeboy::core::daemon::step_job::await_step_child_start() {
            Ok(true) => {}
            Ok(false) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("step child start gate: {}", error.message);
                return std::process::ExitCode::FAILURE;
            }
        }
        #[cfg(feature = "test-support")]
        if let Some(path) = std::env::var_os("HOMEBOY_TEST_RUNTIME_INITIALIZATION_SENTINEL") {
            std::fs::write(path, b"initialized").expect("write runtime initialization sentinel");
        }

        let normalized = args::normalize(args);
        // Identify store-light fast paths from clap's schema, never argv heuristics.
        if let Ok(matches) = Cli::command_with_scoped_lab_args().try_get_matches_from(&normalized) {
            crate::invocation::identify(&matches);
        }
        if let Some(exit) = run_release_with_deadline(&normalized) {
            return exit;
        }
        if let Some(exit) = run_config_read_fast_path(&normalized) {
            return exit;
        }
        let command_capability = classify_command_capability(&normalized);
        if let Some(message) = args::runner_exec_option_boundary_error(&normalized) {
            eprintln!("error: {message}");
            return std::process::ExitCode::from(2);
        }

        register_startup_providers_before_reconcile();
        if std::env::var_os(CONTROLLER_FALLBACK_RECONCILIATION_ENV).is_some() {
            let config = crate::core::defaults::load_config();
            if register_startup_providers_after_reconcile(&config.agent_task).is_err() {
                return std::process::ExitCode::from(2);
            }
            let _ =
                crate::runner::controller_fallback_projection::reconcile_on_controller_startup();
            return std::process::ExitCode::SUCCESS;
        }
        let config = crate::core::defaults::load_config();
        if let Err(error) = register_startup_providers_after_reconcile(&config.agent_task) {
            eprintln!("error: {error}");
            return std::process::ExitCode::from(2);
        }

        if is_top_level_version_request(&normalized) {
            println!("{}", upgrade::current_build_version());
            return std::process::ExitCode::SUCCESS;
        }

        // Parse before any background side effect: argv clap rejects is not a
        // command, so it must exit without spawning reconcilers or workers.
        let matches = self.parse_matches(normalized.clone());
        crate::invocation::identify(&matches);
        // Global-arg conflicts are only enforced by clap when the flags follow
        // the subcommand, so this must be checked explicitly (#11826).
        if let Err(error) = crate::cli_surface::reject_conflicting_placement_selection(&matches) {
            eprintln!("{error}");
            return std::process::ExitCode::from(2);
        }

        // Runner-owned fallback staging may outlive the controller process. A
        // detached bounded pass keeps command startup independent of remote I/O.
        // The pass persists projection state (and its lock), so read-only
        // commands must not start it: they may run while a runtime promotion
        // holds the mutation lock and must leave config and runtime untouched.
        // The replay worker carries a one-use claim token. Background startup
        // reconcilers spawn sibling Homeboy processes, which would inherit and
        // race to consume that exact token before the supervised Cook runs.
        // `daemon serve` starts no child before it claims its delegated cgroup,
        // so it schedules this pass itself once it has (#18449).
        if command_capability == CommandCapability::Mutation
            && matches
                .subcommand()
                .and_then(|(name, sub)| (name == "daemon").then(|| sub.subcommand_name())?)
                != Some("serve")
        {
            schedule_controller_fallback_reconciliation();
        }

        if crate::commands::route::is_provider_readiness_query(&normalized) {
            if let Some(runner_id) = matches.get_one::<String>("runner") {
                return match crate::commands::route::run_runner_provider_query(
                    runner_id,
                    &normalized,
                ) {
                    Ok((result, exit_code)) => {
                        if let Some(path) = matches.get_one::<std::path::PathBuf>("output") {
                            if let Err(error) = std::fs::write(path, &result.stdout) {
                                eprintln!("failed to write runner readiness output: {error}");
                                return std::process::ExitCode::from(2);
                            }
                        }
                        print!("{}", result.stdout);
                        if !result.stderr.is_empty() {
                            eprint!("{}", result.stderr);
                        }
                        std::process::ExitCode::from(exit_code.clamp(0, 255) as u8)
                    }
                    Err(error) => {
                        output_runtime::emit_json_result_for_identity(
                            Err(error),
                            matches
                                .get_one::<std::path::PathBuf>("output")
                                .map(|path| path.to_string_lossy().to_string())
                                .as_deref(),
                            2,
                            &command_identity_from_matches(&matches),
                        );
                        std::process::ExitCode::from(2)
                    }
                };
            }
        }
        self.run_matches(matches, normalized, observe_lab)
    }

    fn parse_matches(&self, normalized: Vec<String>) -> ArgMatches {
        let diagnostic_args = normalized.clone();
        match Cli::command_with_scoped_lab_args().try_get_matches_from(normalized.clone()) {
            Ok(matches) => matches,
            Err(static_err) => match self
                .build_augmented_command()
                .try_get_matches_from(normalized)
            {
                Ok(matches) => matches,
                Err(err) => {
                    if matches!(
                        err.kind(),
                        clap::error::ErrorKind::DisplayHelp
                            | clap::error::ErrorKind::DisplayVersion
                    ) {
                        crate::invocation::parse_exit(true);
                        err.exit();
                    }
                    if let Some(removed) =
                        crate::removed_commands::find_removed_command(&err, &diagnostic_args)
                            .or_else(|| {
                                crate::removed_commands::find_removed_command(
                                    &static_err,
                                    &diagnostic_args,
                                )
                            })
                    {
                        std::process::exit(removed.emit());
                    }
                    if let Some(output) =
                        try_augment_clap_error(&err, &self.extension_discovery().health)
                    {
                        eprintln!("{}", output);
                        crate::invocation::parse_exit(false);
                        std::process::exit(2);
                    }

                    if let Some(output) =
                        try_augment_clap_error(&static_err, &self.extension_discovery().health)
                    {
                        eprintln!("{}", output);
                        crate::invocation::parse_exit(false);
                        std::process::exit(2);
                    }

                    crate::invocation::parse_exit(false);
                    err.exit();
                }
            },
        }
    }

    fn run_matches(
        &self,
        matches: ArgMatches,
        mut normalized: Vec<String>,
        observe_lab: impl Fn(
            Option<&str>,
        ) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness>,
    ) -> std::process::ExitCode {
        let command_identity = command_identity_from_matches(&matches);

        // Extract --output early so it's available for all code paths (including
        // extension CLI commands which exit before Cli::from_arg_matches).
        let mut output_file: Option<String> = matches
            .try_get_one::<std::path::PathBuf>("output")
            .ok()
            .flatten()
            .map(|path| path.to_string_lossy().to_string());

        output::set_human_output(human_output_for_matches(&matches, || {
            !homeboy::core::lab_routing::is_lab_offload_subprocess()
                && std::io::stdout().is_terminal()
        }));
        // `--human` only changes how this process prints its envelope. Strip it
        // before any routing so runners and detached children keep emitting
        // the JSON the controller parses.
        if matches.try_get_one::<bool>("human").ok().flatten() == Some(&true) {
            strip_human_flag(&mut normalized);
        }

        let artifact_root_override = matches
            .try_get_one::<std::path::PathBuf>("artifact_root")
            .ok()
            .flatten()
            .cloned();
        crate::core::set_artifact_root_override(artifact_root_override.clone());

        if let Some(extension_cmd) = self.try_parse_extension_cli_command(&matches) {
            if let Some(path) = output_file.as_deref() {
                if let Some(exit) = output_file_path_exit_code(path, &command_identity) {
                    return exit;
                }
            }

            // Shell extensions are not typed descriptor capabilities, so they
            // cannot declare Lab routing or resource admission. Capture their
            // validated local contract before the shell adapter executes.
            let input = crate::core::parsed_command_preflight::ParsedCommandPreflightInput {
                identity: crate::core::parsed_command_preflight::ParsedCommandIdentity {
                    family: extension_cmd.tool.clone(),
                    operation: Vec::new(),
                },
                resource_admission:
                    crate::core::parsed_command_preflight::ResourceAdmissionRequirement::Exempt,
                controller_execution:
                    crate::core::parsed_command_preflight::ControllerExecution::ControllerOnly,
                deferred_workload:
                    crate::core::parsed_command_preflight::DeferredWorkloadPolicy::Forbidden,
                placement: crate::core::parsed_command_preflight::PlacementIntent::Local,
                runner: crate::core::parsed_command_preflight::RunnerIntent::CommandLocal,
                runner_normalization:
                    crate::core::parsed_command_preflight::RunnerNormalization::None,
                lab_route: crate::core::parsed_command_preflight::LabRouteIntent::Unsupported,
                provenance:
                    crate::core::parsed_command_preflight::ProvenanceRequirement::CaptureExecution,
            };
            let policy = crate::core::parsed_command_preflight::ParsedCommandPolicySnapshot {
                resource_admission_evidence:
                    crate::core::parsed_command_preflight::ResourceAdmissionEvidence::Unavailable,
                resource_policy: None,
                lab_readiness: None,
                selected_runner_id: None,
                generic_route: crate::core::parsed_command_preflight::GenericRoutePolicySnapshot {
                    command_supports_lab: false,
                    automatic_authorized: false,
                    selected_runner_id: None,
                },
                deferred_pressure_refusal: false,
                runner_admitted: false,
                auto_local_capacity_fallback: false,
            };
            let preflight =
                match crate::core::parsed_command_preflight::resolve_parsed_command_preflight(
                    normalized.clone(),
                    input,
                    policy,
                ) {
                    Ok(preflight) => preflight,
                    Err(error) => {
                        output_runtime::emit_json_result_for_identity(
                            Err(error),
                            output_file.as_deref(),
                            2,
                            &command_identity,
                        );
                        return std::process::ExitCode::from(2);
                    }
                };
            crate::core::parsed_command_preflight::capture_result(preflight.clone());
            crate::commands::utils::execution_provenance::capture(&preflight);
            let cli_args = cli::CliArgs {
                tool: extension_cmd.tool,
                identifier: extension_cmd.project_id,
                args: extension_cmd.args,
            };
            let result = cli::run(cli_args);

            let (json_result, exit_code) = output::map_cmd_result_to_json(result);
            output_runtime::emit_json_result_for_identity(
                json_result,
                output_file.as_deref(),
                exit_code,
                &command_identity,
            );
            return std::process::ExitCode::from(exit_code_to_u8(exit_code));
        }

        let (compiled, command_spec) = match Cli::compile_registered_arg_matches(&matches) {
            Ok(parsed) => parsed,
            Err(err) => err.exit(),
        };
        let mut cli = compiled.value;
        let command_provenance = compiled.provenance;
        // A durable snapshot has no placement or runner to resolve. Dispatch
        // before prefix resolution and preflight can perform additional reads.
        if matches!(&cli.command, Commands::AgentTask(args)
            if matches!(&args.command, crate::commands::agent_task::AgentTaskCommand::Status(status) if status.summary))
        {
            if let Some(path) = output_file.as_deref() {
                if let Some(exit) = output_file_path_exit_code(path, &command_identity) {
                    return exit;
                }
            }
            crate::invocation::skip_persistence();
            crate::commands::utils::response::set_human_output(true);
            let code = commands::output_runtime::run_command(
                cli.command,
                command_spec,
                output_file.as_deref(),
                &command_identity,
                command_provenance,
                cli.placement,
            );
            return std::process::ExitCode::from(exit_code_to_u8(code));
        }
        // Forward the client's resolved wait policy rather than asking a
        // non-TTY worker to infer it again.
        if cli.resolve_wait_default(std::io::stdout().is_terminal()) {
            normalized.insert(1, "--wait".to_string());
        }
        if let (Commands::Runs(runs), Some(json_path)) = (&cli.command, output_file.as_deref()) {
            if runs.artifact_destination_conflicts_with(std::path::Path::new(json_path)) {
                let error = crate::core::Error::validation_invalid_argument(
                    "output",
                    "--output and --to (-o) must name different files",
                    Some(json_path.to_owned()),
                    None,
                );
                // Do not emit the error to the conflicting path either.
                output_runtime::emit_json_result_for_identity(
                    Err(error),
                    None,
                    2,
                    &command_identity,
                );
                return std::process::ExitCode::from(2);
            }
        }
        if let Err(error) = enforce_host_placement_policy(&cli)
            .and_then(|()| normalize_cook_step_identity(&mut cli, &mut normalized))
        {
            output_runtime::emit_json_result_for_identity(
                Err(error),
                output_file.as_deref(),
                2,
                &command_identity,
            );
            return std::process::ExitCode::from(2);
        }

        let new_cook_submission =
            match crate::commands::route::allocate_cli_cook_id(&mut cli, &mut normalized) {
                Ok(is_new) => is_new,
                Err(error) => {
                    output_runtime::emit_json_result_for_identity(
                        Err(error),
                        output_file.as_deref(),
                        2,
                        &command_identity,
                    );
                    return std::process::ExitCode::from(2);
                }
            };
        // Keep placement and launch validation in one identity observation.
        let _cook_identities = matches!(&cli.command, Commands::AgentTask(args)
            if matches!(&args.command, commands::agent_task::AgentTaskCommand::Cook(cook) if !cook.preview))
        .then(crate::runner::StagingIdentityScope::enter);
        let mut early_detach = new_cook_submission && cli.detach_after_handoff();
        // A new submission that waits runs the resource preflight before its
        // launch validation; a detached one leaves it to the step that runs it.
        place_colocated_auto_cook(&mut cli, crate::runner::lab_runner_wait_target);
        if let Err(error) = place_required_environment(&mut cli) {
            output_runtime::emit_json_result_for_identity(
                Err(error),
                output_file.as_deref(),
                2,
                &command_identity,
            );
            return std::process::ExitCode::from(2);
        }
        if let Err(error) = project_cli_options(&mut cli) {
            output_runtime::emit_json_result_for_identity(
                Err(error),
                output_file.as_deref(),
                2,
                &command_identity,
            );
            return std::process::ExitCode::from(2);
        }
        let mut notification_resolution =
            match crate::core::notification_route_resolver::resolve_from_cli_or_env_with_evidence(
                cli.notification_transport.as_deref(),
                cli.notification_route.as_deref(),
            ) {
                Ok(resolution) => resolution,
                Err(err) => {
                    output_runtime::emit_json_result_for_identity(
                        Err(err),
                        output_file.as_deref(),
                        2,
                        &command_identity,
                    );
                    return std::process::ExitCode::from(2);
                }
            };
        let mut notification_route = notification_resolution.route.clone();
        if let Some(route) = &notification_route {
            // Placement routing happens before the thread-local command scope.
            // Mirror the selected route into its existing durable handoff input.
            cli.notification_transport = Some(route.transport.clone());
            cli.notification_route = Some(route.route.clone());
        }
        commands::set_skip_deps_hydration(cli.skip_deps_hydration);
        normalize_runs_runner_options(&mut cli, &normalized);
        if let Err(error) = normalize_runner_hosted_pin(&mut cli, &mut normalized)
            .and_then(|()| validate_extension_maintenance_placement(&cli))
        {
            output_runtime::emit_json_result_for_identity(
                Err(error),
                output_file.as_deref(),
                2,
                &command_identity,
            );
            return std::process::ExitCode::from(2);
        }
        crate::invocation::mark_read_only(
            crate::commands::utils::resource_policy::is_cook_state_read(&cli.command),
        );
        if let Commands::AgentTask(agent_task) = &mut cli.command {
            if let Err(err) = agent_task.command.resolve_run_id_prefix() {
                output_runtime::emit_json_result_for_identity(
                    Err(err),
                    output_file.as_deref(),
                    2,
                    &command_identity,
                );
                return std::process::ExitCode::from(2);
            }
            if let crate::commands::agent_task::AgentTaskCommand::Cook(cook) =
                &mut agent_task.command
            {
                if let Err(err) = crate::commands::agent_task::run::snapshot_cook_prompt(cook) {
                    output_runtime::emit_json_result_for_identity(
                        Err(err),
                        output_file.as_deref(),
                        2,
                        &command_identity,
                    );
                    return std::process::ExitCode::from(2);
                }
            }
        }
        let wait = !cli.detach_after_handoff();
        if let Commands::Workflow(args) = &mut cli.command {
            args.absorb_wait(wait);
            args.absorb_placement(cli.placement);
        }

        if matches!(&cli.command, Commands::Runs(args) if args.is_bundle_export()) {
            output_file = None;
        }

        if let Some(path) = output_file.as_deref() {
            if let Some(exit) = output_file_path_exit_code(path, &command_identity) {
                return exit;
            }
        }

        let mut validated_owned_cook = None;
        if let Commands::AgentTask(agent_task) = &cli.command {
            if let crate::commands::agent_task::AgentTaskCommand::Cook(cook) = &agent_task.command {
                cook.export_lab_admission();
                // New submissions and dry runs both validate in the preview
                // compiler. Owned children still validate their replay inputs.
                let validation = if new_cook_submission || cook.preview {
                    Ok(())
                } else {
                    let mut validated = cook.clone();
                    crate::commands::agent_task::run::validate_cook_admission(
                        &mut validated,
                        Some(&command_provenance),
                    )
                    .map(|_| validated_owned_cook = Some(validated))
                };
                if let Err(err) = validation {
                    output_runtime::emit_json_result_for_identity(
                        Err(err),
                        output_file.as_deref(),
                        2,
                        &command_identity,
                    );
                    return std::process::ExitCode::from(2);
                }
            }
        }

        if let Err(err) = guard_cook_runtime_compatibility(&cli, &normalized)
            .and_then(|()| reject_invalid_cook_batch(&cli))
        {
            output_runtime::emit_json_result_for_identity(
                Err(err),
                output_file.as_deref(),
                2,
                &command_identity,
            );
            return std::process::ExitCode::from(2);
        }

        use crate::commands::agent_task::run::{CookLaunch, CookLaunchSubmission};
        let mut resolved_launch = None;
        if new_cook_submission {
            let input = resource_policy::parsed_command_preflight_input(&cli, &normalized);
            let mut hot_placement = None;
            if !early_detach {
                if let Some(code) = preflight_hot_command(
                    &cli,
                    &normalized,
                    input.clone(),
                    output_file.as_deref(),
                    &command_identity,
                    Some(&mut hot_placement),
                    &observe_lab,
                ) {
                    return std::process::ExitCode::from(exit_code_to_u8(code));
                }
            }
            let result = (|| {
                let (placement, local_admission) = match hot_placement {
                    Some((placement, local)) => (placement, Some(local)),
                    None => (resolve_live_parsed_command_preflight_with(
                        &cli,
                        normalized.clone(),
                        input,
                        &observe_lab,
                        crate::runner::auto_placement_reconnect::attempt_auto_placement_reconnect,
                    )?, None),
                };
                let Commands::AgentTask(agent_task) = &mut cli.command else {
                    unreachable!()
                };
                let commands::agent_task::AgentTaskCommand::Cook(cook) = &mut agent_task.command
                else {
                    unreachable!()
                };
                crate::commands::agent_task::run::compile_cook_preview(
                    *cook.clone(),
                    Some(&command_provenance),
                    Some(placement),
                    Some(CookLaunchSubmission {
                        args: cook,
                        argv: &mut normalized,
                        local_admission,
                    }),
                )
            })();
            match result {
                Ok(CookLaunch::Ready { resolved, .. }) => {
                    resolved_launch = Some(resolved);
                    // A Cook routing persists as a queued admission has no
                    // local step to hand off to: the launcher records it.
                    early_detach &= !crate::core::parsed_command_preflight::captured_result()
                        .is_some_and(|preflight| {
                            crate::commands::route::cook_requires_unmaterialized_admission(
                                &cli, &preflight,
                            )
                        });
                }
                Ok(CookLaunch::Existing(existing)) => {
                    let code = output_runtime::emit_existing_cook(existing, output_file.as_deref());
                    return std::process::ExitCode::from(exit_code_to_u8(code));
                }
                Ok(CookLaunch::Blocked(report)) => {
                    let code = 1;
                    output_runtime::emit_json_result_for_identity(
                        Ok(report),
                        output_file.as_deref(),
                        code,
                        &command_identity,
                    );
                    return std::process::ExitCode::from(exit_code_to_u8(code));
                }
                Err(error) => {
                    if error
                        .details
                        .get(homeboy::agents::agent_task_service::CONCURRENT_TASK_COOK_DETAIL)
                        .is_some()
                    {
                        output_runtime::emit_duplicate_cook_result(
                            Err(error),
                            output_file.as_deref(),
                            2,
                            &command_identity,
                        );
                    } else {
                        output_runtime::emit_json_result_for_identity(
                            Err(error),
                            output_file.as_deref(),
                            2,
                            &command_identity,
                        );
                    }
                    return std::process::ExitCode::from(2);
                }
            }
        }

        // Cook identity belongs to the controller's durable state, not to
        // placement. Refuse duplicates before acquiring a handoff, and carry
        // a derived slice head into any replay.
        if let Commands::AgentTask(agent_task) = &mut cli.command {
            if let crate::commands::agent_task::AgentTaskCommand::Cook(cook) =
                &mut agent_task.command
            {
                if !new_cook_submission && !cook.preview {
                    match crate::commands::agent_task::run::precheck_cook_submission(
                        cook,
                        &mut normalized,
                    ) {
                        Ok(None) => {}
                        Ok(Some(existing)) => {
                            let code = output_runtime::emit_existing_cook(
                                existing,
                                output_file.as_deref(),
                            );
                            return std::process::ExitCode::from(exit_code_to_u8(code));
                        }
                        Err(err) => {
                            if err.details.get(homeboy::agents::agent_task_service::CONCURRENT_TASK_COOK_DETAIL).is_some() {
                                output_runtime::emit_duplicate_cook_result(
                                    Err(err), output_file.as_deref(), 2, &command_identity,
                                );
                            } else {
                                output_runtime::emit_json_result_for_identity(
                                    Err(err), output_file.as_deref(), 2, &command_identity,
                                );
                            }
                            return std::process::ExitCode::from(2);
                        }
                    }
                }
            }
        }

        // A resolved-but-route-less transport (evidence.transport is set) was
        // an explicit caller choice, even though it carries no route; ambient
        // discovery must not override that choice with an unrelated
        // installed transport. Only truly empty context falls through here.
        let cook_notification_commands = Self::cook_notification_commands(&cli.command);
        if cook_notification_commands.is_some()
            && notification_route.is_none()
            && notification_resolution.evidence.transport.is_none()
        {
            notification_resolution =
                match crate::core::notification_route_resolver::resolve_installed_with_evidence() {
                    Ok(resolution) => resolution,
                    Err(err) => {
                        output_runtime::emit_json_result_for_identity(
                            Err(err),
                            output_file.as_deref(),
                            2,
                            &command_identity,
                        );
                        return std::process::ExitCode::from(2);
                    }
                };
            notification_route = notification_resolution.route.clone();
            if let Some(route) = &notification_route {
                cli.notification_transport = Some(route.transport.clone());
                cli.notification_route = Some(route.route.clone());
            }
        }
        // Startup creates the handoff parent before routing or supervision.
        // Bind the resolved route now so a daemon settling that parent can
        // still notify even if no attempt was ever materialized.
        let mut cook_startup_admission =
            match crate::core::notification_route::with_current_resolution(
                Some(notification_resolution.evidence.clone()),
                || {
                    crate::core::notification_route::with_current(
                        notification_route.clone(),
                        || {
                            if early_detach {
                                Ok(None)
                            } else {
                                CookStartupAdmission::establish(
                                    &cli,
                                    resolved_launch
                                        .as_ref()
                                        .map(|launch| &launch.args)
                                        .or(validated_owned_cook.as_deref()),
                                )
                            }
                        },
                    )
                },
            ) {
                Ok(admission) => admission,
                Err(error) => {
                    output_runtime::emit_json_result_for_identity(
                        Err(error),
                        output_file.as_deref(),
                        2,
                        &command_identity,
                    );
                    return std::process::ExitCode::from(2);
                }
            };

        let route_less_warning = || {
            if cli.detach_after_handoff() && notification_route.is_none() {
                if let Some((command, status_command)) = cook_notification_commands {
                    if let Some(warning) =
                        crate::commands::agent_task::run::detached_cook_route_less_warning(
                            &notification_resolution.evidence,
                            command,
                            status_command,
                        )
                    {
                        eprintln!("{warning}");
                    }
                }
            }
        };

        if early_detach {
            let result = crate::core::notification_route::with_current_resolution(
                Some(notification_resolution.evidence.clone()),
                || {
                    crate::core::notification_route::with_current(
                        notification_route.clone(),
                        || {
                            crate::commands::route::detach_cook_before_admission(
                                &cli,
                                &normalized,
                                output_file.as_deref(),
                            )
                        },
                    )
                },
            );
            return match result {
                Ok(()) => {
                    route_less_warning();
                    std::process::ExitCode::SUCCESS
                }
                Err(error) => {
                    output_runtime::emit_json_result_for_identity(
                        Err(error),
                        output_file.as_deref(),
                        2,
                        &command_identity,
                    );
                    std::process::ExitCode::from(2)
                }
            };
        }
        route_less_warning();

        // Exact internal adapters run through the shared command executor
        // before generic preflight, routing or startup work can consume their
        // stdin request or capture a placement decision over a recorded one.
        if matches!(
            &cli.command,
            Commands::AgentTask(agent_task) if agent_task.command.is_exact_internal_adapter()
        ) {
            let exit_code = commands::output_runtime::run_command(
                cli.command,
                command_spec,
                output_file.as_deref(),
                &command_identity,
                command_provenance,
                cli.placement,
            );
            return std::process::ExitCode::from(exit_code_to_u8(exit_code));
        }
        if let Some(exit_code) = run_raw_agent_tool_dispatch(&cli.command) {
            return std::process::ExitCode::from(exit_code_to_u8(exit_code));
        }

        // Resolve the parsed command contract before any admission probe. The
        // completed result is captured exactly once after preflight.
        let preflight_input = resource_policy::parsed_command_preflight_input(&cli, &normalized);

        // Capture controller pressure once before placement routing. The route
        // and persisted evidence reuse this preflight decision rather than
        // probing the host a second time.
        let managed_runner_placement = resource_policy::is_managed_runner_placement_context();
        if !new_cook_submission {
            if let Some(exit_code) = preflight_hot_command(
                &cli,
                &normalized,
                preflight_input.clone(),
                output_file.as_deref(),
                &command_identity,
                None,
                &observe_lab,
            ) {
                if managed_runner_placement {
                    resource_policy::clear_managed_runner_placement_context();
                }
                return std::process::ExitCode::from(exit_code_to_u8(exit_code));
            }
        }
        if crate::core::parsed_command_preflight::captured_result().is_none() {
            let result = match resolve_live_parsed_command_preflight(
                &cli,
                normalized.clone(),
                preflight_input.clone(),
            ) {
                Ok(result) => result,
                Err(err) => {
                    output_runtime::emit_json_result_for_identity(
                        Err(err),
                        output_file.as_deref(),
                        2,
                        &command_identity,
                    );
                    return std::process::ExitCode::from(2);
                }
            };
            crate::core::parsed_command_preflight::capture_result(result);
        }

        // Persist the actual preflight decision with the command intent before
        // placement routing can consume controller transport markers.
        let preflight = crate::core::parsed_command_preflight::captured_result()
            .expect("completed parsed-command preflight was captured");
        if matches!(
            preflight.fallback,
            crate::core::parsed_command_preflight::FallbackDirective::LocalAllowed
        ) {
            if let Some(reason) = preflight.placement.fallback.reason.as_deref() {
                eprintln!("{reason}");
            }
        }
        crate::commands::utils::execution_provenance::capture(&preflight);

        let route_result = crate::core::notification_route::with_current_resolution(
            Some(notification_resolution.evidence.clone()),
            || {
                crate::core::notification_route::with_current(notification_route.clone(), || {
                    crate::commands::route::route_after_parse_with_provenance(
                        &cli,
                        &normalized,
                        output_file.as_deref(),
                        Some(&command_provenance),
                        resolved_launch.as_deref(),
                    )
                })
            },
        );
        if managed_runner_placement {
            resource_policy::clear_managed_runner_placement_context();
        }
        match route_result {
            Ok(None) => {}
            Ok(Some(exit_code)) => {
                return std::process::ExitCode::from(exit_code_to_u8(exit_code));
            }
            Err(err) => {
                if let Some(admission) = &mut cook_startup_admission {
                    admission.fail(&err.message);
                }
                output_runtime::emit_json_result_for_identity(
                    Err(err),
                    output_file.as_deref(),
                    2,
                    &command_identity,
                );
                return std::process::ExitCode::from(exit_code_to_u8(2));
            }
        }

        crate::core::set_artifact_root_override(
            cli.artifact_root.clone().or(artifact_root_override),
        );

        run_startup_update_checks(&cli.command);

        let command_surface_doctor_report = matches!(
            &cli.command,
            Commands::SelfCmd(crate::commands::self_cmd::SelfArgs {
                command: crate::commands::self_cmd::SelfCommand::Doctor(_),
            })
        )
        .then(|| self.command_surface_doctor_report());
        let docs_command = matches!(
            &cli.command,
            Commands::SelfCmd(crate::commands::self_cmd::SelfArgs {
                command: crate::commands::self_cmd::SelfCommand::Docs(_),
            })
        )
        .then(|| self.build_augmented_command());
        let exit_code = crate::help_topics::with_command(docs_command, || {
            crate::cli_surface::with_command_surface_doctor_report(
                command_surface_doctor_report,
                || {
                    crate::core::notification_route::with_current_resolution(
                        Some(notification_resolution.evidence),
                        || {
                            crate::core::notification_route::with_current(
                                notification_route,
                                || {
                                    #[cfg(test)]
                                    record_marker_context_before_run_command();
                                    commands::output_runtime::run_command(
                                        cli.command,
                                        command_spec,
                                        output_file.as_deref(),
                                        &command_identity,
                                        command_provenance,
                                        cli.placement,
                                    )
                                },
                            )
                        },
                    )
                },
            )
        });
        std::process::ExitCode::from(exit_code_to_u8(exit_code))
    }

    /// Cook and cook-batch resolve caller context before placement, including
    /// previews. Looking up a route does not admit any durable work.
    fn cook_notification_commands(command: &Commands) -> Option<(&'static str, &'static str)> {
        use crate::commands::agent_task::{AgentTaskCommand, AgentTaskFanoutCommand};
        let Commands::AgentTask(agent_task) = command else {
            return None;
        };
        match &agent_task.command {
            AgentTaskCommand::Cook(_) => Some(("cook", "homeboy agent-task status <cook-id>")),
            AgentTaskCommand::Fanout(fanout)
                if matches!(&fanout.command, AgentTaskFanoutCommand::CookBatch(_)) =>
            {
                Some(("cook-batch", "homeboy runs show <instance>"))
            }
            _ => None,
        }
    }

    fn build_augmented_command(&self) -> Command {
        self.composed_command_registry().command
    }

    fn command_surface_doctor_report(&self) -> CommandSurfaceDoctorReport {
        let registry = self.composed_command_registry();
        crate::cli_surface::command_surface_doctor_report_from_composed(
            registry.command,
            registry.provenance,
        )
    }

    fn composed_command_registry(&self) -> ComposedCommandRegistry {
        let discovery = self.extension_discovery();
        let command = build_augmented_command(&discovery.info, &discovery.health);
        let mut provenance = Cli::command_with_scoped_lab_args()
            .get_subcommands()
            .filter(|subcommand| !subcommand.is_hide_set())
            .map(|subcommand| CommandSurfaceCommandProvenance {
                command: subcommand.get_name().to_string(),
                registry: CommandSurfaceRegistry::Core,
            })
            .collect::<Vec<_>>();
        provenance.extend(
            discovery
                .info
                .iter()
                .map(|info| CommandSurfaceCommandProvenance {
                    command: info.descriptor.name.clone(),
                    registry: CommandSurfaceRegistry::Extension,
                }),
        );
        ComposedCommandRegistry {
            command,
            provenance,
        }
    }

    fn try_parse_extension_cli_command(&self, matches: &ArgMatches) -> Option<ExtensionCliCommand> {
        let (tool, _) = matches.subcommand()?;
        if is_builtin_subcommand(tool) {
            return None;
        }

        try_parse_extension_cli_command(matches, &self.extension_discovery().info)
    }

    /// Runtime discovery never probes readiness.
    ///
    /// Every consumer on this path — [`Self::build_augmented_command`], the
    /// clap-error augmenter, and extension command dispatch — reads only the
    /// command surface and link health. A `ready_check` is an arbitrary
    /// operator-authored shell command, and spawning one per installed
    /// extension to render `--help` or to route `homeboy rust ...` is pure
    /// latency. The safety manifest still probes via
    /// [`collect_extension_cli_info`]. (#10616)
    fn extension_discovery(&self) -> &ExtensionCliDiscovery {
        self.extension_discovery
            .get_or_init(collect_extension_cli_info_metadata_only)
    }
}

/// Resolve a parsed command's placement from live Lab evidence, the decision
/// the CLI captures when hot-command preflight did not. A cook-batch resolves
/// its children's placement through this same resolver (#20151).
pub(crate) fn resolve_live_parsed_command_preflight(
    cli: &Cli,
    normalized: Vec<String>,
    preflight_input: crate::core::parsed_command_preflight::ParsedCommandPreflightInput,
) -> crate::core::Result<crate::core::parsed_command_preflight::ParsedCommandPreflightResult> {
    resolve_live_parsed_command_preflight_with(
        cli,
        normalized,
        preflight_input,
        live_lab_readiness,
        crate::runner::auto_placement_reconnect::attempt_auto_placement_reconnect,
    )
}

/// [`resolve_live_parsed_command_preflight`] with its readiness observation
/// and bounded reconnect injected.
fn resolve_live_parsed_command_preflight_with(
    cli: &Cli,
    normalized: Vec<String>,
    preflight_input: crate::core::parsed_command_preflight::ParsedCommandPreflightInput,
    observe_lab: impl FnOnce(
        Option<&str>,
    ) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness>,
    reconnect: impl FnOnce(
        &crate::runner::runners::LabRunnerReadiness,
    ) -> (
        crate::runner::runners::LabRunnerReadiness,
        crate::runner::auto_placement_reconnect::AutoPlacementReconnect,
    ),
) -> crate::core::Result<crate::core::parsed_command_preflight::ParsedCommandPreflightResult> {
    let (mut lab_readiness, mut selected_runner_id) = parsed_command_runner_evidence(
        cli,
        &preflight_input,
        observe_lab,
        crate::runner::lab_runner_wait_target,
    );
    if reconnect_disconnected_auto_lab(cli, &mut lab_readiness, reconnect)
        .is_some_and(|attempt| attempt.succeeded)
    {
        // Only an unpinned Auto workload reconnects, so the refreshed
        // readiness names the runner.
        selected_runner_id = lab_readiness
            .as_ref()
            .and_then(|readiness| readiness.selected_runner_id.clone());
    }
    crate::core::parsed_command_preflight::resolve_with_local_execution_policy(
        normalized,
        preflight_input,
        crate::core::parsed_command_preflight::ParsedCommandPolicySnapshot {
            resource_admission_evidence:
                crate::core::parsed_command_preflight::ResourceAdmissionEvidence::Unavailable,
            resource_policy: None,
            lab_readiness: lab_readiness
                .as_ref()
                .map(|readiness| parsed_lab_readiness_snapshot(cli, readiness)),
            selected_runner_id: selected_runner_id.clone(),
            generic_route: generic_route_policy_snapshot(cli, selected_runner_id.clone()),
            deferred_pressure_refusal: false,
            runner_admitted: selected_runner_id.as_ref().is_some_and(|runner_id| {
                lab_readiness.as_ref().is_some_and(|readiness| {
                    readiness.state
                        == crate::runner::runners::LabRunnerReadinessState::ConnectedReady
                        && readiness.available_runner_ids.contains(runner_id)
                })
            }),
            auto_local_capacity_fallback: false,
        },
        host_placement_denial(cli).as_ref(),
    )
}

/// Revalidate the recorded Cook through the normal placement policy when an
/// exact execution-step child starts. This is transport policy, not lifecycle
/// authorization (which the agents executor already claimed).
pub(crate) fn execution_step_cook_preflight(
    cli: &Cli,
    argv: &[String],
    admitted_runner: Option<&str>,
) -> crate::core::Result<crate::core::parsed_command_preflight::ParsedCommandPreflightResult> {
    use crate::core::parsed_command_preflight as preflight;
    let input = resource_policy::parsed_command_preflight_input(cli, argv);
    // An admission worker's selected runner is not an operator pin.
    let runner = cli.runner.as_deref().or(admitted_runner);
    let readiness = if cli.placement == crate::cli_surface::Placement::Local {
        None
    } else {
        Some(
            runner
                .map(crate::runner::lab_runner_readiness_for_admission)
                .unwrap_or_else(crate::runner::refresh_lab_runner_readiness_for_admission)?,
        )
    };
    let selected = runner.map(str::to_string).or_else(|| {
        readiness
            .as_ref()
            .and_then(|value| value.selected_runner_id.clone())
    });
    if let Some(runner_id) = runner {
        if !crate::runner::runners::runner_admission_snapshot(
            runner_id,
            None,
            crate::runner::runners::RunnerAdmissionReadiness::Observation,
        )?
        .summary
        .accepting_jobs
        {
            let mut error = crate::core::Error::validation_invalid_argument(
                "runner",
                "runner lost eligibility before execution-step transport preparation",
                Some(runner_id.to_string()),
                None,
            );
            error.retryable = Some(true);
            error.details["execution_step_disposition"] = serde_json::json!("runner_ineligible");
            return Err(error);
        }
    }
    let mut result = preflight::resolve_with_local_execution_policy(
        argv.to_vec(),
        input,
        preflight::ParsedCommandPolicySnapshot {
            resource_admission_evidence: preflight::ResourceAdmissionEvidence::Unavailable,
            resource_policy: None,
            lab_readiness: readiness
                .as_ref()
                .map(|value| parsed_lab_readiness_snapshot(cli, value)),
            selected_runner_id: selected.clone(),
            generic_route: generic_route_policy_snapshot(cli, selected.clone()),
            deferred_pressure_refusal: false,
            runner_admitted: selected.as_ref().is_some_and(|id| {
                readiness.as_ref().is_some_and(|value| {
                    value.state == crate::runner::runners::LabRunnerReadinessState::ConnectedReady
                        && value.available_runner_ids.contains(id)
                })
            }),
            auto_local_capacity_fallback: false,
        },
        host_placement_denial(cli).as_ref(),
    )?;
    use crate::commands::agent_task::cook_materialization;
    cook_materialization::apply_live_budget(
        cli,
        &mut result,
        cook_materialization::observe_local_admission,
    )?;
    if cli.placement == crate::cli_surface::Placement::Lab && result.placement.runner.is_none() {
        let mut error = crate::core::Error::validation_invalid_argument(
            "runner",
            "required Lab runner is unavailable at execution-step start",
            None,
            None,
        );
        if cli.runner.is_some() {
            error.retryable = Some(true);
            error.details["execution_step_disposition"] = serde_json::json!("runner_ineligible");
        }
        return Err(error);
    }
    preflight::capture_result(result.clone());
    crate::commands::utils::execution_provenance::capture(&result);
    Ok(result)
}

fn human_output_for_matches(matches: &ArgMatches, is_terminal: impl FnOnce() -> bool) -> bool {
    let explicit_human = matches.try_get_one::<bool>("human").ok().flatten() == Some(&true);
    let output_file = matches.get_one::<std::path::PathBuf>("output").is_some();
    // Diagnose and the status line read as text on a terminal and as the
    // JSON envelope when piped, so scripts and agents always get JSON.
    match matches
        .subcommand_matches("agent-task")
        .and_then(|task| task.subcommand())
    {
        Some(("diagnose", diagnose)) => {
            !diagnose.get_flag("diagnose_json") && !output_file && (explicit_human || is_terminal())
        }
        Some(("status", status)) => {
            explicit_human
                || (!output_file
                    && !["json", "full", "watch"]
                        .into_iter()
                        .any(|flag| status.get_flag(flag))
                    && is_terminal())
        }
        _ => explicit_human,
    }
}

fn strip_human_flag(args: &mut Vec<String>) {
    let passthrough = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let mut index = 0;
    args.retain(|arg| {
        index += 1;
        index > passthrough || arg != "--human"
    });
}

/// Config inspection must not initialize daemon reconciliation or provider
/// discovery. Those are unrelated to a local JSON read.
fn run_config_read_fast_path(args: &[String]) -> Option<std::process::ExitCode> {
    let cli = Cli::try_parse_from(args).ok()?;
    let Commands::Config(config) = cli.command else {
        return None;
    };
    if !crate::commands::config::is_read(&config) {
        return None;
    }

    let (result, exit_code) = output::map_cmd_result_to_json(crate::commands::config::run(config));
    output_runtime::emit_json_result_for_identity(
        result,
        cli.output.as_deref().and_then(std::path::Path::to_str),
        exit_code,
        &output::CommandIdentity::with_operation("config", "show"),
    );
    Some(std::process::ExitCode::from(exit_code_to_u8(exit_code)))
}

/// A cook-batch whose inputs are statically invalid fails here, before
/// placement preflight can wait on Lab readiness (#19557).
fn reject_invalid_cook_batch(cli: &Cli) -> homeboy::core::Result<()> {
    match &cli.command {
        Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command:
                crate::commands::agent_task::AgentTaskCommand::Fanout(
                    crate::commands::agent_task::AgentTaskFanoutArgs {
                        command:
                            crate::commands::agent_task::AgentTaskFanoutCommand::CookBatch(batch),
                    },
                ),
        }) => crate::commands::agent_task::cook_batch::validate_static(batch),
        _ => Ok(()),
    }
}

/// Durable Cook must not create a recipe under a runtime that the existing
/// update policy has already proven incompatible with the allowed stable.
/// Preview stays read-only and deliberately does not acquire this admission.
fn guard_cook_runtime_compatibility(
    cli: &Cli,
    normalized_args: &[String],
) -> homeboy::core::Result<()> {
    let is_durable_cook = matches!(
        &cli.command,
        Commands::AgentTask(agent_task)
            if matches!(
                &agent_task.command,
                crate::commands::agent_task::AgentTaskCommand::Cook(cook) if !cook.preview
            )
    );
    if !is_durable_cook {
        return Ok(());
    }
    let controller = homeboy_product_identity::build_identity();
    let Some(stable) =
        homeboy_upgrade::upgrade::update_check::incompatible_allowed_stable(&controller.display)
    else {
        return Ok(());
    };
    let replay = homeboy_core::engine::shell::quote_args(normalized_args);
    let recovery = format!("homeboy upgrade && {replay}");
    let mut error = homeboy::core::Error::validation_invalid_argument(
        "runtime_set",
        format!(
            "Durable Cook refused before preview or materialization because installed controller `{}` cannot satisfy the declared runtime contracts for latest allowed stable `{}`",
            controller.display, stable.version
        ),
        Some(controller.display),
        Some(vec![recovery.clone()]),
    );
    error.details["runtime_set"] = serde_json::json!({
        "latest_allowed_stable": stable.version,
        "required_contracts": stable.compatibility.map(|compatibility| compatibility.required_contracts),
        "recovery_command": recovery,
        "preserved_invocation": replay,
    });
    Err(error)
}

pub(crate) fn schedule_controller_fallback_reconciliation() {
    // The production binary can safely re-exec itself; the unit-test binary
    // would recursively launch the complete test harness and escape nextest.
    if cfg!(test) {
        return;
    }
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let mut command = ProcessCommand::new(executable);
    command
        .env(CONTROLLER_FALLBACK_RECONCILIATION_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _ = crate::core::process::spawn_detached(&mut command);
}

fn run_raw_agent_tool_dispatch(command: &Commands) -> Option<i32> {
    let Commands::AgentTask(args) = command else {
        return None;
    };
    let crate::commands::agent_task::AgentTaskCommand::Tool(tool_args) = &args.command else {
        return None;
    };
    match &tool_args.command {
        crate::commands::agent_task::tool::AgentTaskToolCommand::Dispatch(_args) => {
            Some(crate::commands::agent_task::tool::dispatch_raw(
                crate::commands::agent_task::tool::AgentTaskToolDispatchArgs {},
            ))
        }
    }
}

#[cfg(test)]
fn record_marker_context_before_run_command() {
    *marker_context_before_run_command()
        .lock()
        .expect("marker test state") = Some(resource_policy::is_managed_runner_placement_context());
}

#[cfg(test)]
fn marker_context_before_run_command() -> &'static std::sync::Mutex<Option<bool>> {
    static STATE: OnceLock<std::sync::Mutex<Option<bool>>> = OnceLock::new();
    STATE.get_or_init(|| std::sync::Mutex::new(None))
}

fn is_top_level_version_request(args: &[String]) -> bool {
    matches!(args, [_, flag] if flag == "--version" || flag == "-V")
}

fn startup_fast_path(args: &[String]) -> Option<StartupFastPath> {
    if classify_command_capability(args) != CommandCapability::ReadOnly {
        return None;
    }

    match args {
        // Only Homeboy's own arguments can request help. A forwarded remote
        // command may legitimately contain `-h` (#11577).
        [_, rest @ ..]
            if homeboy_owned_args(rest)
                .iter()
                .any(|arg| arg == "--help" || arg == "-h") =>
        {
            Some(StartupFastPath::Help)
        }
        [_, flag] if flag == "--version" || flag == "-V" => Some(StartupFastPath::Version),
        [_, command, subcommand]
            if command == "self" && matches!(subcommand.as_str(), "identity" | "inspect") =>
        {
            Some(StartupFastPath::Identity)
        }
        _ => None,
    }
}

/// Apply command-level option projection before either help is rendered or a
/// parsed command is routed. Keeping this typed makes the two paths share the
/// same conflict and action-support rules.
/// `--cook-id` is how the daemon `step` names the Cook it runs. It pins the
/// same durable identity `--run-id` does, so it is projected onto `--run-id`
/// before anything reads or forwards the argv; it is valid only inside a step.
fn normalize_cook_step_identity(
    cli: &mut Cli,
    normalized_args: &mut [String],
) -> crate::core::Result<()> {
    let Commands::AgentTask(agent_task) = &mut cli.command else {
        return Ok(());
    };
    let crate::commands::agent_task::AgentTaskCommand::Cook(cook) = &mut agent_task.command else {
        return Ok(());
    };
    let Some(cook_id) = cook.cook_id.clone() else {
        return Ok(());
    };
    if std::env::var_os(homeboy::core::daemon::step_job::STEP_JOB_ID_ENV).is_none() {
        return Err(crate::core::Error::validation_invalid_argument(
            "cook_id",
            "--cook-id is reserved for the daemon step that runs a detached Cook; use --run-id",
            Some(cook_id),
            None,
        ));
    }
    cook.dispatch.run_id = Some(cook_id);
    let owned = crate::command_capability::homeboy_owned_args(normalized_args).len();
    for arg in &mut normalized_args[..owned] {
        if arg == "--cook-id" {
            *arg = "--run-id".to_string();
        } else if let Some(value) = arg.strip_prefix("--cook-id=") {
            *arg = format!("--run-id={value}");
        }
    }
    Ok(())
}

fn project_cli_options(cli: &mut Cli) -> crate::core::Result<()> {
    if let Commands::Review(args) = &mut cli.command {
        args.project_effective_child_args()?;
    }
    Ok(())
}

/// Clap returns its rendered help instead of matches, so validate the same
/// command after removing Homeboy's help switches. Parse failures are left to
/// the original help parser so its diagnostics remain authoritative.
fn project_startup_help_options(args: &[String]) -> Result<(), crate::core::Error> {
    let args_without_help = args
        .iter()
        .filter(|arg| arg.as_str() != "--help" && arg.as_str() != "-h")
        .cloned()
        .collect::<Vec<_>>();
    let Ok(matches) = Cli::command_with_scoped_lab_args().try_get_matches_from(args_without_help)
    else {
        return Ok(());
    };
    let Ok(mut cli) = Cli::from_arg_matches(&matches) else {
        return Ok(());
    };
    project_cli_options(&mut cli)
}

impl Default for CliRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// Discovery with readiness probed. Only the safety manifest needs this: it is
/// the sole consumer of [`ExtensionCommandManifest::health`].
fn collect_extension_cli_info() -> ExtensionCliDiscovery {
    collect_extension_cli_info_with(ExtensionReadinessMode::Probe)
}

/// Discovery in metadata-only mode: no `ready_check` is spawned.
///
/// The extension-provided command surface comes from each installed manifest's
/// `cli` block, and broken-link health comes from the catalog's
/// `BrokenInstallation` diagnostics.
/// Neither reads readiness, so the rendered `--help` surface and the augmented
/// parser are byte-identical either way (#10616).
fn collect_extension_cli_info_metadata_only() -> ExtensionCliDiscovery {
    collect_extension_cli_info_with(ExtensionReadinessMode::Cached)
}

fn collect_extension_cli_info_with(readiness: ExtensionReadinessMode) -> ExtensionCliDiscovery {
    let catalog = homeboy_core::extension::catalog::list_api(&ExtensionApiCatalogRequest {
        schema: EXTENSION_API_CATALOG_REQUEST_SCHEMA.to_string(),
        api_version: EXTENSION_API_V1,
    });
    let readiness_by_id =
        commands::extension::extension_inventory_readiness(&catalog.entries, readiness);
    let broken_link_ids: Vec<String> = catalog
        .entries
        .iter()
        .filter(|entry| {
            entry.diagnostic.as_ref().is_some_and(|diagnostic| {
                diagnostic.code == ExtensionApiCatalogDiagnosticCode::BrokenInstallation
            })
        })
        .map(|entry| entry.id.clone())
        .collect();

    let (extensions, load_error) = match load_all_extensions() {
        Ok(extensions) => (extensions, None),
        Err(error) => (Vec::new(), Some(error.message)),
    };

    let info = extensions
        .into_iter()
        .filter_map(|m| {
            let cli = m.cli.clone()?;
            Some({
                let help = cli.help.clone().unwrap_or_default();
                let project_id_help = help.project_id_help.clone();
                let args_help = help.args_help.clone();
                let examples = help.examples.clone();
                let about = format!("Run {} commands via {}", cli.display_name, m.name);
                let health = catalog
                    .entries
                    .iter()
                    .find(|entry| entry.id == m.id)
                    .map(|entry| {
                        extension_command_health_from_api(&m, entry, readiness_by_id.get(&m.id))
                    })
                    .unwrap_or_else(extension_command_health_missing);
                let extension_manifest = extension_command_manifest(
                    &m,
                    &cli,
                    project_id_help.clone(),
                    args_help.clone(),
                    examples.clone(),
                    health,
                );
                ExtensionCliInfo {
                    descriptor: DynamicCommandDescriptor::installed_extension_command(
                        cli.tool.clone(),
                        about,
                        extension_command_docs_path(&m, &cli.tool),
                        extension_manifest,
                    ),
                    tool: cli.tool,
                    project_id_help,
                    args_help,
                    examples,
                }
            })
        })
        .collect();

    ExtensionCliDiscovery {
        info,
        health: ExtensionCliHealth {
            load_error,
            broken_link_ids,
        },
    }
}

fn extension_command_manifest(
    extension: &InstalledExtensionManifest,
    cli: &CliConfig,
    project_id_help: Option<String>,
    args_help: Option<String>,
    examples: Vec<String>,
    health: ExtensionCommandHealth,
) -> ExtensionCommandManifest {
    let project_id_help = project_id_help.unwrap_or_else(|| "Project ID".to_string());
    let args_help = args_help.unwrap_or_else(|| "Command arguments".to_string());
    ExtensionCommandManifest {
        extension_id: extension.id.clone(),
        extension_name: extension.name.clone(),
        extension_version: extension.version.clone(),
        tool_name: cli.tool.clone(),
        display_name: cli.display_name.clone(),
        args_contract: ExtensionCommandArgsContract {
            project_id: ExtensionCommandArgContract {
                name: "project_id".to_string(),
                help: project_id_help,
                required: true,
                multiple: false,
            },
            args: ExtensionCommandArgContract {
                name: "args".to_string(),
                help: args_help,
                required: false,
                multiple: true,
            },
            trailing_var_arg: true,
            allow_hyphen_values: true,
            examples,
        },
        health,
    }
}

fn extension_command_health_from_api(
    extension: &InstalledExtensionManifest,
    entry: &ExtensionApiCatalogEntry,
    readiness: Option<&ExtensionApiReadinessStatus>,
) -> ExtensionCommandHealth {
    // An extension whose `ready_check` was never run is `unknown`, not `ready`.
    // A command-health contract that treated an absent measurement as ready
    // would reproduce the fail-open defect class in #10685. (#10616)
    let readiness_state = readiness.map(|status| status.state);
    let readiness_unknown = readiness_state == Some(ExtensionApiReadinessState::Unknown);
    let error = entry
        .diagnostic
        .as_ref()
        .map(|diagnostic| diagnostic.category.clone());
    let compatible = is_extension_compatible(extension, None);

    let status = if error.is_some() {
        "error"
    } else if !compatible {
        "incompatible"
    } else if readiness_unknown {
        "unknown"
    } else if readiness.is_some_and(|status| status.ready == Some(true)) {
        "ready"
    } else if readiness_state == Some(ExtensionApiReadinessState::TimedOut) {
        "timed_out"
    } else {
        "not_ready"
    };

    ExtensionCommandHealth {
        status: status.to_string(),
        ready: readiness.is_some_and(|status| status.ready == Some(true)),
        compatible,
        linked: is_extension_linked(&extension.id),
        reason: error.or_else(|| readiness.and_then(|status| status.reason.clone())),
        detail: readiness.and_then(|status| status.detail.clone()),
    }
}

fn extension_command_health_missing() -> ExtensionCommandHealth {
    ExtensionCommandHealth {
        status: "unknown".to_string(),
        ready: false,
        compatible: false,
        linked: false,
        reason: Some("summary_missing".to_string()),
        detail: Some("Extension loaded, but no extension catalog entry was available".to_string()),
    }
}

fn extension_command_docs_path(
    extension: &InstalledExtensionManifest,
    tool: &str,
) -> Option<String> {
    let docs_path = format!("docs/commands/{tool}.md");
    let extension_path = extension.extension_path.as_ref()?;

    std::path::Path::new(extension_path)
        .join(&docs_path)
        .exists()
        .then_some(docs_path)
}

fn build_augmented_command(
    extension_info: &[ExtensionCliInfo],
    extension_health: &ExtensionCliHealth,
) -> Command {
    let mut cmd = Cli::command_with_scoped_lab_args();

    for info in extension_info {
        let project_id_help = info
            .project_id_help
            .clone()
            .unwrap_or_else(|| "Project ID".to_string());
        let args_help = info
            .args_help
            .clone()
            .unwrap_or_else(|| "Command arguments".to_string());

        let mut subcommand = Command::new(info.descriptor.name.clone())
            .about(info.descriptor.about.clone())
            .arg(
                clap::Arg::new("project_id")
                    .help(project_id_help)
                    .required(true)
                    .index(1),
            )
            .arg(
                clap::Arg::new("args")
                    .help(args_help)
                    .index(2)
                    .num_args(0..)
                    .allow_hyphen_values(true),
            )
            .trailing_var_arg(true);

        if !info.examples.is_empty() {
            let examples_text = format!("Examples:\n  {}", info.examples.join("\n  "));
            subcommand = subcommand.after_help(examples_text);
        }

        cmd = cmd.subcommand(subcommand);
    }

    if let Some(after_help) = extension_after_help(extension_info, extension_health) {
        cmd = cmd.after_help(after_help);
    }

    cmd
}

fn extension_after_help(
    extension_info: &[ExtensionCliInfo],
    extension_health: &ExtensionCliHealth,
) -> Option<String> {
    let mut lines = Vec::new();

    if !extension_info.is_empty() {
        let commands = extension_info
            .iter()
            .map(|info| info.tool.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Extension-provided commands: {commands}"));
    }

    if let Some(error) = &extension_health.load_error {
        lines.push(format!(
            "Extension discovery warning: {error}. Run `homeboy extension list` for details."
        ));
    }

    if !extension_health.broken_link_ids.is_empty() {
        lines.push(format!(
            "Extension health warning: {} broken extension link(s): {}. Run `homeboy extension list` for details.",
            extension_health.broken_link_ids.len(),
            extension_health.broken_link_ids.join(", ")
        ));
        lines.extend(extension_health.broken_link_ids.iter().map(|id| {
            format!(
                "Repair `{id}`: `homeboy extension relink {id} <path>` or `homeboy extension uninstall {id}`."
            )
        }));
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn try_parse_extension_cli_command(
    matches: &ArgMatches,
    extension_info: &[ExtensionCliInfo],
) -> Option<ExtensionCliCommand> {
    let (tool, sub_matches) = matches.subcommand()?;

    if !extension_info.iter().any(|m| m.tool == tool) {
        return None;
    }

    let project_id = sub_matches.get_one::<String>("project_id")?.clone();
    let args: Vec<String> = sub_matches
        .get_many::<String>("args")
        .map(|vals| vals.cloned().collect())
        .unwrap_or_default();

    Some(ExtensionCliCommand {
        tool: tool.to_string(),
        project_id,
        args,
    })
}

fn is_builtin_subcommand(name: &str) -> bool {
    crate::command_contract::registered_command(name).is_some()
}

#[derive(Debug, serde::Serialize)]
struct LabInventoryAdmissionDiagnostic {
    observed_state: String,
    observed_at_ms: u128,
    source_freshness: Option<String>,
    refresh_attempted: bool,
    refreshed_state: Option<String>,
    refreshed_at_ms: Option<u128>,
    terminal_reason: &'static str,
    refresh_error_code: Option<String>,
    refresh_error: Option<String>,
    refresh_error_details: Option<serde_json::Value>,
}

/// Resolve the inventory used by a terminal resource-policy placement decision.
/// A stale projection gets one runner-owned live refresh; a fresh empty result
/// is already authoritative enough to refuse without opening another probe.
fn resolve_terminal_lab_inventory<F>(
    observed: crate::runner::runners::LabRunnerReadiness,
    observed_at_ms: u128,
    refresh: F,
) -> (
    crate::runner::runners::LabRunnerReadiness,
    LabInventoryAdmissionDiagnostic,
)
where
    F: FnOnce() -> crate::core::Result<(crate::runner::runners::LabRunnerReadiness, u128)>,
{
    use crate::runner::runners::LabRunnerReadinessState;

    let observed_state = observed.state.as_str().to_string();
    let source_freshness = Some(observed_state.clone());
    if observed.state != LabRunnerReadinessState::Stale {
        return (
            observed,
            LabInventoryAdmissionDiagnostic {
                observed_state,
                observed_at_ms,
                source_freshness,
                refresh_attempted: false,
                refreshed_state: None,
                refreshed_at_ms: None,
                terminal_reason: "no_ready_capacity",
                refresh_error_code: None,
                refresh_error: None,
                refresh_error_details: None,
            },
        );
    }

    match refresh() {
        Ok((refreshed, refreshed_at_ms)) => {
            let terminal_reason = if refreshed.state == LabRunnerReadinessState::ConnectedReady {
                "ready_after_refresh"
            } else if refreshed.state == LabRunnerReadinessState::Stale {
                "inventory_stale"
            } else {
                "no_ready_capacity"
            };
            let refreshed_state = Some(refreshed.state.as_str().to_string());
            (
                refreshed,
                LabInventoryAdmissionDiagnostic {
                    observed_state,
                    observed_at_ms,
                    source_freshness,
                    refresh_attempted: true,
                    refreshed_state,
                    refreshed_at_ms: Some(refreshed_at_ms),
                    terminal_reason,
                    refresh_error_code: None,
                    refresh_error: None,
                    refresh_error_details: None,
                },
            )
        }
        Err(error) => {
            let timed_out = error.code == crate::core::ErrorCode::RemoteCommandTimeout;
            let refresh_error_code = error.code.as_str().to_string();
            let mut resolved = observed;
            resolved.reasons.insert(
                0,
                if timed_out {
                    "bounded_admission_refresh_timeout"
                } else {
                    "bounded_admission_refresh_failed"
                }
                .to_string(),
            );
            (
                resolved,
                LabInventoryAdmissionDiagnostic {
                    observed_state,
                    observed_at_ms,
                    source_freshness,
                    refresh_attempted: true,
                    refreshed_state: None,
                    refreshed_at_ms: Some(unix_timestamp_ms()),
                    terminal_reason: if timed_out {
                        "refresh_timeout"
                    } else {
                        "refresh_failed"
                    },
                    refresh_error_code: Some(refresh_error_code),
                    refresh_error: Some(error.message),
                    refresh_error_details: Some(error.details),
                },
            )
        }
    }
}

fn unix_timestamp_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

type CookHotPlacement = (
    crate::core::parsed_command_preflight::ParsedCommandPreflightResult,
    crate::core::parsed_command_preflight::ResourceAdmissionDecision,
);

fn preflight_hot_command(
    cli: &Cli,
    normalized_args: &[String],
    preflight_input: crate::core::parsed_command_preflight::ParsedCommandPreflightInput,
    output_file: Option<&str>,
    command_identity: &output::CommandIdentity,
    cook_launch: Option<&mut Option<CookHotPlacement>>,
    observe_lab: impl Fn(
        Option<&str>,
    ) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness>,
) -> Option<i32> {
    preflight_hot_command_with_input(
        cli,
        normalized_args,
        preflight_input,
        output_file,
        command_identity,
        cook_launch,
        crate::commands::resources::run_preflight,
        observe_lab,
    )
}

fn preflight_hot_command_with_input(
    cli: &Cli,
    normalized_args: &[String],
    preflight_input: crate::core::parsed_command_preflight::ParsedCommandPreflightInput,
    output_file: Option<&str>,
    command_identity: &output::CommandIdentity,
    cook_launch: Option<&mut Option<CookHotPlacement>>,
    preflight: impl FnOnce() -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput>,
    observe_lab: impl Fn(
        Option<&str>,
    ) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness>,
) -> Option<i32> {
    if controller_owned_unmaterialized_resume(cli) {
        return None;
    }
    let mut preflight = Some(preflight);
    if let Some(exit_code) = run_workflow_review_test(cli, output_file, command_identity, || {
        preflight.take().expect("single resource preflight")()
    }) {
        return Some(exit_code);
    }
    if let Err(err) = preflight_review_test_capability(cli) {
        output_runtime::emit_json_result_for_identity(Err(err), output_file, 2, command_identity);
        return Some(2);
    }
    if review_test_preflight_only(cli) {
        output_runtime::emit_json_result_for_identity(
            Ok(serde_json::json!({ "preflight": "ready", "capability": "test" })),
            output_file,
            0,
            command_identity,
        );
        return Some(0);
    }
    if let Some(hot_command) = resource_policy::hot_command_for_cli(cli) {
        if let Ok((resources, _)) = preflight.expect("native resource preflight")() {
            let local_execution_denial = host_placement_denial(cli);
            let mut lab_readiness = if hot_command.lab_offload_supported {
                parsed_command_runner_evidence(
                    cli,
                    &preflight_input,
                    &observe_lab,
                    crate::runner::lab_runner_wait_target,
                )
                .0
            } else {
                None
            };
            // A pin chooses the runner, not whether it has room right now.
            // Wait before making the immutable placement decision; never mark
            // busy readiness as admitted or fall back to controller execution.
            if let (Some(runner), Some(readiness)) = (cli.runner.as_deref(), lab_readiness.as_ref())
            {
                if matches!(&cli.command, Commands::Review(review)
                    if matches!(&review.command, Some(crate::commands::review::ReviewCommand::Test(_))))
                    && crate::core::parsed_command_preflight::runner_capacity_error(
                        &resource_policy::lab_readiness_snapshot(readiness),
                    )
                    .is_some()
                {
                    match wait_for_review_runner_capacity(runner, readiness.clone(), &observe_lab) {
                        Ok(ready) => lab_readiness = Some(ready),
                        Err(error) => {
                            let code =
                                crate::commands::utils::response::exit_code_for_error(error.code);
                            output_runtime::emit_json_result_for_identity(
                                Err(error),
                                output_file,
                                code,
                                command_identity,
                            );
                            return Some(code);
                        }
                    }
                }
            }
            let auto_placement_reconnect_diagnostic = hot_command
                .lab_offload_supported
                .then(|| {
                    reconnect_disconnected_auto_lab(
                        cli,
                        &mut lab_readiness,
                        crate::runner::auto_placement_reconnect::attempt_auto_placement_reconnect,
                    )
                })
                .flatten()
                .map(|attempt| attempt.to_json());
            // Timestamp the projection after it has completed; it describes the
            // exact inventory consumed by the terminal placement decision.
            let lab_inventory_observed_at_ms = unix_timestamp_ms();
            let mut lab_inventory_diagnostic = None;
            // A cached/projection-based inventory is enough for normal routing,
            // but not for a terminal local-resource refusal. A stale inventory
            // receives exactly one bounded runner-owned refresh before placement.
            if should_refresh_terminal_lab_inventory(
                cli,
                hot_command,
                &resources,
                lab_readiness.as_ref(),
            ) {
                if let Some(observed) = lab_readiness.take() {
                    let (resolved, diagnostic) = resolve_terminal_lab_inventory(
                        observed,
                        lab_inventory_observed_at_ms,
                        || {
                            let refreshed =
                                crate::runner::refresh_lab_runner_readiness_for_admission()?;
                            Ok((refreshed, unix_timestamp_ms()))
                        },
                    );
                    lab_readiness = Some(resolved);
                    lab_inventory_diagnostic = Some(diagnostic);
                }
            }
            // An explicit runner is a routing decision, so its targeted snapshot
            // is the sole readiness evidence used for controller admission.
            let selected_lab_runner = resource_policy_runner_hint(
                cli,
                lab_readiness
                    .as_ref()
                    .and_then(|readiness| readiness.selected_runner_id.as_deref()),
            );
            let required_lab_placement =
                local_execution_denial.is_some() || required_lab_placement(cli, hot_command);
            // ConnectedReady already includes the runner's job-binary readiness.
            // A second PATH capability probe can reject a daemon with a valid
            // configured binary. Dispatch owns the workload-specific checks.
            let runner_admits_offload = resource_policy::runner_admits_lab_dispatch(
                hot_command,
                &resources,
                selected_lab_runner
                    .filter(|_| !matches!(cli.placement, crate::cli_surface::Placement::Local)),
                lab_readiness.as_ref(),
                required_lab_placement,
            );
            let auto_local_capacity_fallback = local_execution_denial.is_none()
                && resource_policy::admits_auto_local_capacity_fallback(
                    hot_command,
                    &resources,
                    lab_readiness.as_ref(),
                    cli.placement,
                );
            let required_lab_runner = required_lab_placement
                .then_some(selected_lab_runner)
                .flatten();
            // Required Lab placement resolves workload ownership before resource
            // guidance, whether policy selected the runner or the operator pinned
            // it. Controller pressure still matters for preparation and transport,
            // but it must not be presented as local provider execution.
            let warning = (!required_lab_placement && !runner_admits_offload)
                .then(|| {
                    resource_policy::evaluate_with_runner_hint(
                        hot_command,
                        &resources,
                        lab_readiness.as_ref(),
                    )
                })
                .flatten();
            let runner_hosted = resource_policy::is_runner_hosted_exec();
            if let Some(runner_id) = required_lab_runner.or_else(|| {
                runner_admits_offload
                    .then_some(selected_lab_runner)
                    .flatten()
            }) {
                if let Some(notice) = resource_policy::lab_routed_controller_notice_message(
                    hot_command,
                    &resources,
                    runner_id,
                ) {
                    eprintln!("{notice}");
                }
            }
            if let Some(warning) = warning.as_ref() {
                if !matches!(cli.placement, crate::cli_surface::Placement::Local) && !runner_hosted
                {
                    eprintln!("{}", warning.message);
                }
            }
            // Persist the preflight resource policy decision so observation
            // runs (bench, lint, test, etc.) can record it in their metadata
            // for later interpretation. This stays generic to Homeboy core.
            let mut resource_policy_context =
                resource_policy::resource_policy_context_from_evaluation(
                    hot_command,
                    &resources,
                    if runner_hosted {
                        None
                    } else {
                        warning.as_ref()
                    },
                    cli.placement.is_explicit_local_override(),
                    auto_local_capacity_fallback,
                    lab_readiness.as_ref(),
                    runner_hosted,
                );
            if cli.runner.is_some()
                && hot_command.lab_offload_supported
                && !matches!(cli.placement, crate::cli_surface::Placement::Local)
            {
                resource_policy_context.runner_selection.reason = "explicit_lab_runner".to_string();
                resource_policy_context.runner_selection.runner_id = cli.runner.clone();
            }
            resource_policy_context.auto_placement_reconnect = auto_placement_reconnect_diagnostic;
            let selected_runner_id = resource_policy_context.runner_selection.runner_id.clone();
            let mut result =
                match crate::core::parsed_command_preflight::resolve_with_local_execution_policy(
                    normalized_args.to_vec(),
                    preflight_input.clone(),
                    crate::core::parsed_command_preflight::ParsedCommandPolicySnapshot {
                        resource_admission_evidence: resource_policy::resource_admission_evidence(
                            &resources,
                        ),
                        resource_policy: Some(resource_policy_context),
                        lab_readiness: lab_readiness
                            .as_ref()
                            .map(|readiness| parsed_lab_readiness_snapshot(cli, readiness)),
                        selected_runner_id: selected_runner_id.clone(),
                        generic_route: generic_route_policy_snapshot(
                            cli,
                            selected_runner_id.clone(),
                        ),
                        // A selected runner that cannot admit the review test
                        // is not a reason to wait for it: deferral applies only
                        // when no runner was selected at all, and only when a
                        // Lab runner exists to wait for. Without Lab inventory
                        // (for example a nested gate under an isolated HOME)
                        // the command runs locally where it was invoked.
                        deferred_pressure_refusal: review_test_defers_to_lab_runner(
                            selected_runner_id.is_some(),
                            warning.as_ref().is_some_and(|warning| {
                                review_test_deferred_workload_eligible(
                                    cli,
                                    warning,
                                    runner_admits_offload,
                                )
                            }),
                            || {
                                crate::runner::lab_runner_wait_target()
                                    .ok()
                                    .flatten()
                                    .is_some()
                            },
                        ),
                        runner_admitted: runner_admits_offload,
                        auto_local_capacity_fallback,
                    },
                    local_execution_denial.as_ref(),
                ) {
                    Ok(result) => result,
                    Err(err) => {
                        output_runtime::emit_json_result_for_identity(
                            Err(err),
                            output_file,
                            2,
                            command_identity,
                        );
                        return Some(2);
                    }
                };
            let local = crate::core::parsed_command_preflight::evaluate_resource_admission(
                &result.input.resource_admission,
                resource_policy::resource_admission_evidence(&resources),
            );
            if let Some(cook_launch) = cook_launch {
                *cook_launch = Some((result, local));
            } else {
                if let Err(error) =
                    crate::commands::agent_task::cook_materialization::apply_live_budget(
                        cli,
                        &mut result,
                        || local,
                    )
                {
                    output_runtime::emit_json_result_for_identity(
                        Err(error),
                        output_file,
                        2,
                        command_identity,
                    );
                    return Some(2);
                }
                if let Some(context) = result.resource_policy.clone() {
                    resource_policy::capture_context(context);
                }
                crate::core::parsed_command_preflight::capture_result(result);
            }
            if let Some(warning) = warning.as_ref() {
                if let Some(mut err) = resource_policy::non_interactive_preflight_error(
                    warning,
                    cli.placement.is_explicit_local_override() || runner_hosted,
                    is_interactive_shell(),
                    (!nonlocal_cook_requires_durable_admission(cli))
                        .then(|| {
                            resource_policy::admission_recovery(
                                normalized_args,
                                lab_readiness.as_ref(),
                            )
                        })
                        .flatten(),
                    runner_admits_offload || auto_local_capacity_fallback,
                ) {
                    if let Some(diagnostic) = lab_inventory_diagnostic {
                        err.details["lab_inventory_admission"] = serde_json::to_value(diagnostic)
                            .expect("Lab inventory admission diagnostic serializes");
                    }
                    if review_test_deferred_workload_eligible(cli, warning, runner_admits_offload)
                        || nonlocal_cook_requires_durable_admission(cli)
                    {
                        return None;
                    }
                    output_runtime::emit_json_result_for_identity(
                        Err(err),
                        output_file,
                        2,
                        command_identity,
                    );
                    return Some(2);
                }
            }
        }
    }

    None
}

fn should_refresh_terminal_lab_inventory(
    cli: &Cli,
    hot_command: resource_policy::HotCommand,
    resources: &crate::commands::resources::DoctorOutput,
    lab_readiness: Option<&crate::runner::runners::LabRunnerReadiness>,
) -> bool {
    hot_command.lab_offload_supported
        && cli.runner.is_none()
        && !matches!(cli.placement, crate::cli_surface::Placement::Local)
        && lab_readiness.is_some_and(|readiness| {
            readiness.state == crate::runner::runners::LabRunnerReadinessState::Stale
        })
        && resource_policy::evaluate_with_runner_hint(hot_command, resources, lab_readiness)
            .is_some()
}

fn wait_for_review_runner_capacity(
    runner: &str,
    initial: crate::runner::runners::LabRunnerReadiness,
    refresh: impl Fn(Option<&str>) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness>,
) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness> {
    use crate::core::{foreground_wait, parsed_command_preflight, substrate_wait};
    let mut initial = Some(initial);
    foreground_wait::with_foreground_wait(Default::default(), || {
        substrate_wait::wait_through(
            "Review test Lab admission",
            substrate_wait::SUBSTRATE_WAIT_DEADLINE,
            || false,
            |_, _, _| Ok(()),
            || {
                let readiness = initial.take().map_or_else(|| refresh(Some(runner)), Ok)?;
                match parsed_command_preflight::runner_capacity_error(
                    &resource_policy::lab_readiness_snapshot(&readiness),
                ) {
                    Some(error) => Err(error),
                    None => Ok(readiness),
                }
            },
        )
    })
}

/// For `--placement auto` specifically, a disconnected Lab gets one bounded
/// reconnect attempt before placement refuses with `lab_unavailable` or
/// commits to local execution. Every live admission path (hot-command
/// preflight, Cook preview, cook-batch) routes through this, so a Lab daemon
/// that restarted on a new port after a self-upgrade is re-attached without an
/// operator `runner connect` (#20460). Explicit `--runner`/`--placement lab`
/// pin their own runner and surface their own connection failure (#14730).
fn reconnect_disconnected_auto_lab(
    cli: &Cli,
    lab_readiness: &mut Option<crate::runner::runners::LabRunnerReadiness>,
    reconnect: impl FnOnce(
        &crate::runner::runners::LabRunnerReadiness,
    ) -> (
        crate::runner::runners::LabRunnerReadiness,
        crate::runner::auto_placement_reconnect::AutoPlacementReconnect,
    ),
) -> Option<crate::runner::auto_placement_reconnect::AutoPlacementReconnect> {
    if resource_policy::is_cook_preview(&cli.command)
        || cli.runner.is_some()
        || !matches!(cli.placement, crate::cli_surface::Placement::Auto)
        || !lab_readiness.as_ref().is_some_and(|readiness| {
            readiness.state == crate::runner::runners::LabRunnerReadinessState::Disconnected
        })
    {
        return None;
    }
    let observed = lab_readiness.take().expect("checked Some above");
    let (resolved, attempt) = reconnect(&observed);
    if attempt.attempted {
        eprintln!(
            "{}",
            if attempt.succeeded {
                format!(
                    "Lab runner `{}` was disconnected; reconnected before dispatch.",
                    attempt.runner_id.as_deref().unwrap_or("?")
                )
            } else {
                format!(
                    "Lab runner `{}` was disconnected; a bounded reconnect was attempted and failed ({}).",
                    attempt.runner_id.as_deref().unwrap_or("?"),
                    attempt.reason.as_deref().unwrap_or("unknown reason")
                )
            }
        );
    }
    *lab_readiness = Some(resolved);
    Some(attempt)
}

fn live_lab_readiness(
    runner_id: Option<&str>,
) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness> {
    runner_id
        .map(crate::runner::lab_runner_readiness_for_admission)
        .unwrap_or_else(crate::runner::refresh_lab_runner_readiness_for_admission)
}

/// On a co-located controller the only Lab runner is this host's own daemon,
/// so `--placement auto` for a Cook means local execution. Resolving it once,
/// before admission, keeps every later stage on the local route: offloading
/// would hand the Cook back to this machine, and a queued admission would wait
/// on that daemon's runner admission instead of this host's local Cook slots.
fn place_colocated_auto_cook(
    cli: &mut Cli,
    lab_wait_target: impl FnOnce() -> crate::core::Result<Option<String>>,
) {
    let cook = matches!(
        cli.command,
        Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command: crate::commands::agent_task::AgentTaskCommand::Cook(_),
        })
    );
    if cook
        && cli.placement == crate::cli_surface::Placement::Auto
        && cli.runner.is_none()
        && host_placement_denial(cli).is_none()
        && lab_wait_target()
            .ok()
            .flatten()
            .as_deref()
            .is_some_and(crate::runner::runners::is_host_daemon_runner)
    {
        cli.placement = crate::cli_surface::Placement::Local;
    }
}

fn place_required_environment(cli: &mut Cli) -> crate::core::Result<()> {
    let Some(requested) = &cli.require_environment else {
        return Ok(());
    };
    if resource_policy::is_host_maintenance(cli) {
        return Err(crate::core::Error::validation_invalid_argument(
            "require_environment",
            "Host maintenance does not select a runner by environment",
            None,
            None,
        ));
    }
    let requires_remote = cli.placement.requests_lab() || host_placement_denial(cli).is_some();
    let mut offered = Vec::new();
    for runner in crate::runner::runners::list()? {
        if cli.runner.as_ref().is_some_and(|id| id != &runner.id) {
            continue;
        }
        if cli.placement == crate::cli_surface::Placement::Local
            && runner.kind != homeboy_runner_contract::RunnerKind::Local
        {
            continue;
        }
        if requires_remote && runner.kind == homeboy_runner_contract::RunnerKind::Local {
            continue;
        }
        offered.push(homeboy_runner_contract::RunnerEnvironmentOffer {
            environment: crate::runner::runners::RunnerDiscoveryService::environment(&runner.id)
                .ok(),
            runner_id: runner.id,
        });
    }
    let selected = crate::runner::runners::select_environment_runner(requested, offered).map_err(
        |diagnostic| {
            let mut error = crate::core::Error::validation_invalid_argument(
                "require_environment",
                "no runner satisfies the requested environment",
                None,
                None,
            );
            error.code = crate::core::ErrorCode::RunnerEnvironmentMismatch;
            error.details = serde_json::json!(diagnostic);
            error
        },
    )?;
    crate::commands::utils::execution_provenance::capture_environment(requested, &selected);
    if crate::runner::runners::load(&selected.runner_id)?.kind
        == homeboy_runner_contract::RunnerKind::Local
    {
        cli.placement = crate::cli_surface::Placement::Local;
    } else {
        cli.runner = Some(selected.runner_id);
        cli.placement = crate::cli_surface::Placement::Lab;
    }
    Ok(())
}

fn parsed_command_runner_evidence(
    cli: &Cli,
    input: &crate::core::parsed_command_preflight::ParsedCommandPreflightInput,
    refresh: impl FnOnce(
        Option<&str>,
    ) -> crate::core::Result<crate::runner::runners::LabRunnerReadiness>,
    lab_wait_target: impl FnOnce() -> crate::core::Result<Option<String>>,
) -> (
    Option<crate::runner::runners::LabRunnerReadiness>,
    Option<String>,
) {
    use crate::core::parsed_command_preflight::{LabRouteIntent, PlacementIntent};
    if matches!(input.placement, PlacementIntent::Local)
        || matches!(input.lab_route, LabRouteIntent::Unsupported)
    {
        return (None, None);
    }
    if matches!(input.lab_route, LabRouteIntent::ReadPolling) {
        // The controller mirror wins regardless of where the Cook executed.
        // On a miss, consult the configured runner without probing capacity.
        let cook_lookup = resource_policy::is_cook_id_route(&cli.command);
        if cook_lookup
            && crate::commands::route::controller_owns_agent_task_lifecycle_command(cli)
                .unwrap_or(true)
        {
            return (None, None);
        }
        let selected = cli.runner.clone().or_else(|| {
            (cook_lookup || matches!(input.placement, PlacementIntent::Lab))
                .then(|| lab_wait_target().ok().flatten())
                .flatten()
        });
        return (None, selected);
    }
    // Cook's coordinator cannot offload an attempt to a local runner. In
    // particular, the discovered host daemon means we are already on the Lab,
    // not that there is a remote SSH destination to wait for.
    let split_cook = input.controller_execution
        == crate::core::parsed_command_preflight::ControllerExecution::SplitPlacementCoordinator;
    if split_cook {
        if let Some(runner_id) = cli.runner.as_deref() {
            if crate::runner::runners::load(runner_id)
                .is_ok_and(|runner| runner.kind == homeboy_runner_contract::RunnerKind::Local)
            {
                return (Some(lab_readiness_refresh_failure(
                    &crate::core::Error::validation_invalid_argument(
                        "runner",
                        "Lab offload requires a remote direct SSH runner; local runners would execute on this machine",
                        Some(runner_id.to_string()),
                        None,
                    ),
                )), Some(runner_id.to_string()));
            }
        }
    }
    let readiness = match refresh(cli.runner.as_deref()) {
        Ok(readiness) => Some(readiness),
        // A split-placement Cook must never read a failed Lab observation as
        // "no Lab configured": missing readiness resolves `--placement auto`
        // to the controller, which queued Cooks locally behind controller
        // pressure while a ready Lab runner sat idle (#18334). Keep the
        // failure as typed, non-admitting readiness evidence instead so Auto
        // refuses with `lab_unavailable` (or re-observes) rather than
        // selecting the controller.
        Err(error)
            if input.controller_execution
                == crate::core::parsed_command_preflight::ControllerExecution::SplitPlacementCoordinator =>
        {
            Some(lab_readiness_refresh_failure(&error))
        }
        Err(_) => None,
    };
    let selected = cli.runner.clone().or_else(|| {
        readiness
            .as_ref()
            .and_then(|value| value.selected_runner_id.clone())
    });
    if split_cook
        && selected
            .as_deref()
            .is_some_and(crate::runner::runners::is_host_daemon_runner)
    {
        return (Some(lab_readiness_refresh_failure(
            &crate::core::Error::validation_invalid_argument(
                "placement",
                "Lab offload requires a remote direct SSH runner; use --placement local on the Lab host",
                selected.clone(),
                None,
            ),
        )), selected);
    }
    (readiness, selected)
}

/// Readiness evidence for a Lab admission refresh that failed outright. It
/// admits no runner and is never `absent`, so the shared resolver treats the
/// configured Lab as unavailable (stale admission evidence) instead of
/// treating the host as Lab-less and placing the workload on the controller.
fn lab_readiness_refresh_failure(
    error: &crate::core::Error,
) -> crate::runner::runners::LabRunnerReadiness {
    let recovery = std::iter::once(&error.details)
        .chain(
            error
                .details
                .get("runner_failures")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|failure| failure.get("details")),
        )
        .find_map(|details| {
            details
                .get("recovery_command")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "homeboy runner status --full".to_string());
    crate::runner::runners::LabRunnerReadiness {
        state: crate::runner::runners::LabRunnerReadinessState::Stale,
        selected_runner_id: None,
        available_runner_ids: Vec::new(),
        reasons: vec![format!("lab_readiness_refresh_failed: {}", error.message)],
        remediation_commands: vec![recovery],
    }
}

fn parsed_lab_readiness_snapshot(
    cli: &Cli,
    readiness: &crate::runner::runners::LabRunnerReadiness,
) -> crate::core::parsed_command_preflight::LabReadinessSnapshot {
    let mut snapshot = resource_policy::lab_readiness_snapshot(readiness);
    if let (Some(runner_id), Commands::Extension(args)) = (&cli.runner, &cli.command) {
        if args.is_readiness_repair_command()
            && crate::runner::runners::runner_readiness_repair_admitted(runner_id).unwrap_or(false)
        {
            snapshot.repair_admitted_runner_ids.push(runner_id.clone());
        }
    }
    snapshot
}

#[cfg(test)]
pub(crate) fn placement_directive(
    cli: &Cli,
    selected_runner_id: Option<&str>,
    auto_local_capacity_fallback: bool,
) -> crate::core::parsed_command_preflight::PlacementDirective {
    let normalized_args = vec!["homeboy".to_string()];
    let input = resource_policy::parsed_command_preflight_input(cli, &normalized_args);
    crate::core::parsed_command_preflight::resolve_parsed_command_preflight(
        normalized_args,
        input.clone(),
        crate::core::parsed_command_preflight::ParsedCommandPolicySnapshot {
            resource_admission_evidence:
                crate::core::parsed_command_preflight::ResourceAdmissionEvidence::Unavailable,
            resource_policy: None,
            lab_readiness: selected_runner_id.map(|runner_id| {
                crate::core::parsed_command_preflight::LabReadinessSnapshot {
                    state: "connected_ready".to_string(),
                    selected_runner_id: Some(runner_id.to_string()),
                    available_runner_ids: vec![runner_id.to_string()],
                    reasons: Vec::new(),
                    remediation_commands: Vec::new(),
                    repair_admitted_runner_ids: Vec::new(),
                }
            }),
            selected_runner_id: selected_runner_id.map(str::to_string),
            generic_route: generic_route_policy_snapshot(
                cli,
                selected_runner_id.map(str::to_string),
            ),
            deferred_pressure_refusal: false,
            runner_admitted: selected_runner_id.is_some(),
            auto_local_capacity_fallback,
        },
    )
    .expect("test placement fixture supplies admitted runner evidence")
    .placement
}

/// Capture the exact preflight result a real dispatch would compute for
/// `cli` when Lab readiness resolves to `lab_readiness`, then persist it into
/// the process-wide captured slot preview and dispatch both read. Exercises
/// the production `resolve_parsed_command_preflight` (including
/// `generic_route_policy_snapshot`) rather than hand-building a placement
/// directive, so tests prove the same wiring a real invocation uses (#14729).
#[cfg(test)]
pub(crate) fn capture_preflight_result_for_test(
    cli: &Cli,
    lab_readiness: Option<crate::core::parsed_command_preflight::LabReadinessSnapshot>,
) {
    crate::core::parsed_command_preflight::reset_captured_result_for_test();
    let result = resolve_preflight_for_test(cli, lab_readiness)
        .expect("test preflight fixture resolves without a selected runner");
    crate::core::parsed_command_preflight::capture_result(result);
}

/// Resolve the preflight a real dispatch computes for `cli` when Lab readiness
/// yields no selected runner, returning the resolver's refusal instead of
/// capturing it.
#[cfg(test)]
pub(crate) fn resolve_preflight_for_test(
    cli: &Cli,
    lab_readiness: Option<crate::core::parsed_command_preflight::LabReadinessSnapshot>,
) -> crate::core::Result<crate::core::parsed_command_preflight::ParsedCommandPreflightResult> {
    let normalized_args = vec!["homeboy".to_string()];
    let input = resource_policy::parsed_command_preflight_input(cli, &normalized_args);
    crate::core::parsed_command_preflight::resolve_parsed_command_preflight(
        normalized_args,
        input,
        crate::core::parsed_command_preflight::ParsedCommandPolicySnapshot {
            resource_admission_evidence:
                crate::core::parsed_command_preflight::ResourceAdmissionEvidence::Unavailable,
            resource_policy: None,
            lab_readiness,
            selected_runner_id: None,
            generic_route: generic_route_policy_snapshot(cli, None),
            deferred_pressure_refusal: false,
            runner_admitted: false,
            auto_local_capacity_fallback: false,
        },
    )
}

/// Capture an admitted Lab runner as the resolved placement, the same way a
/// real dispatch records `connected_ready` evidence before Cook preview runs.
#[cfg(test)]
pub(crate) fn capture_admitted_runner_preflight_for_test(cli: &Cli, runner_id: &str) {
    crate::core::parsed_command_preflight::reset_captured_result_for_test();
    let normalized_args = vec!["homeboy".to_string()];
    let input = resource_policy::parsed_command_preflight_input(cli, &normalized_args);
    let selected_runner_id = Some(runner_id.to_string());
    let result = crate::core::parsed_command_preflight::resolve_parsed_command_preflight(
        normalized_args,
        input,
        crate::core::parsed_command_preflight::ParsedCommandPolicySnapshot {
            resource_admission_evidence:
                crate::core::parsed_command_preflight::ResourceAdmissionEvidence::Unavailable,
            resource_policy: None,
            lab_readiness: Some(
                crate::core::parsed_command_preflight::LabReadinessSnapshot {
                    state: "connected_ready".to_string(),
                    selected_runner_id: selected_runner_id.clone(),
                    available_runner_ids: vec![runner_id.to_string()],
                    reasons: Vec::new(),
                    remediation_commands: Vec::new(),
                    repair_admitted_runner_ids: Vec::new(),
                },
            ),
            selected_runner_id: selected_runner_id.clone(),
            generic_route: generic_route_policy_snapshot(cli, selected_runner_id),
            deferred_pressure_refusal: false,
            runner_admitted: true,
            auto_local_capacity_fallback: false,
        },
    )
    .expect("test preflight fixture supplies admitted connected readiness evidence");
    crate::core::parsed_command_preflight::capture_result(result);
}

#[cfg(test)]
fn preflight_hot_command_with(
    cli: &Cli,
    output_file: Option<&str>,
    command_identity: &output::CommandIdentity,
    preflight: impl FnOnce() -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput>,
) -> Option<i32> {
    let normalized_args = vec!["homeboy".to_string()];
    preflight_hot_command_with_input(
        cli,
        &normalized_args,
        resource_policy::parsed_command_preflight_input(cli, &normalized_args),
        output_file,
        command_identity,
        None,
        preflight,
        live_lab_readiness,
    )
}

fn controller_owned_unmaterialized_resume(cli: &Cli) -> bool {
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Recover(args),
    }) = &cli.command
    else {
        return false;
    };
    crate::agents::agent_task_lifecycle::exact_record(&args.id).is_ok_and(|record| {
        !record.state().is_terminal()
            && crate::agents::agent_task_lifecycle::is_unmaterialized_cook_admission(&record)
    })
}

/// A non-local Cook owns a durable admission boundary. Resource pressure may
/// influence Lab placement, but cannot prevent creating an inspectable Cook.
/// Explicit local placement remains the only authorization for controller
/// provider execution.
fn nonlocal_cook_requires_durable_admission(cli: &Cli) -> bool {
    !matches!(cli.placement, crate::cli_surface::Placement::Local)
        && matches!(
            cli.command,
            Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
                command: crate::commands::agent_task::AgentTaskCommand::Cook(_),
            })
        )
}

/// Workflow plans describe this checkout, not a portable extension invocation.
fn run_workflow_review_test(
    cli: &Cli,
    output_file: Option<&str>,
    identity: &output::CommandIdentity,
    preflight: impl FnOnce() -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput>,
) -> Option<i32> {
    use crate::commands::review::{workflow_test, ReviewCommand};
    let Commands::Review(review) = &cli.command else {
        return None;
    };
    let Some(ReviewCommand::Test(args)) = &review.command else {
        return None;
    };
    let result = match workflow_test::resolve(args) {
        Err(error) => Err(error),
        Ok(Some((_, plan))) if args.preview => Ok((serde_json::json!({ "plan": plan }), 0)),
        Ok(Some((_, plan))) if args.preflight_only => {
            let status = if plan.commands.is_empty() { "skipped" } else { "ready" };
            Ok((serde_json::json!({ "preflight": status, "plan": plan }), 0))
        }
        Ok(Some(_)) if host_placement_denial(cli).is_some() => {
            Err(homeboy::core::placement_policy::local_denied_by_host_error(
                &host_placement_denial(cli).expect("checked above"),
                "workflow-derived review test runs in the local checkout",
                cli.runner.as_deref(),
                None,
            ))
        }
        Ok(Some(_)) if cli.runner.is_some() || cli.placement.requests_lab() => {
            Err(homeboy::core::Error::validation_invalid_argument(
                "placement", "workflow-derived review test runs in the local checkout", None, None,
            ))
        }
        Ok(Some((root, plan))) => {
            let refusal = (!plan.commands.is_empty() && !cli.placement.is_explicit_local_override())
                .then(|| {
                    let mut command = resource_policy::hot_command_for_cli(cli)?;
                    command.lab_offload_supported = false;
                    command.lab_offload_unsupported_reason = Some("workflow-derived tests run in the local checkout");
                    let (resources, _) = preflight().ok()?;
                    let warning = resource_policy::evaluate(command, &resources)?;
                    resource_policy::non_interactive_preflight_error(&warning, false, is_interactive_shell(), None, false)
                })
                .flatten();
            match refusal {
                Some(error) => Err(error),
                None => workflow_test::run(&root, plan),
            }
        }
        Ok(None) if args.preview => preflight_review_test_capability(cli).map(|()| {
            (serde_json::json!({ "plan": { "kind": "component", "command": "review test", "component": args.comp.component, "path": args.comp.path } }), 0)
        }),
        Ok(None) => return None,
    };
    let (result, code) = match result {
        Ok((value, code)) => (Ok(value), code),
        Err(error) => (Err(error), 2),
    };
    let run = output_runtime::CommandRun::from_stdout_result(result, code).with_identity(identity);
    Some(output_runtime::OutputService::new(output_file).emit_run(
        run,
        crate::command_contract::CommandOutputFileMode::GenericEnvelope,
    ))
}

/// `review test --preflight-only`: stop once the capability preflight passed.
fn review_test_preflight_only(cli: &Cli) -> bool {
    let Commands::Review(review) = &cli.command else {
        return false;
    };
    matches!(
        review.command.as_ref(),
        Some(crate::commands::review::ReviewCommand::Test(args)) if args.preflight_only
    )
}

/// Verify `review test` can execute without creating work, admitting controller
/// capacity, selecting a runner, or preparing a Lab workspace.
fn preflight_review_test_capability(cli: &Cli) -> homeboy::core::Result<()> {
    let Commands::Review(review) = &cli.command else {
        return Ok(());
    };
    let Some(crate::commands::review::ReviewCommand::Test(args)) = review.command.as_ref() else {
        return Ok(());
    };

    let source = crate::commands::source_command::resolve_source_context(
        &args.comp,
        &args.setting_args,
        &args.extension_override,
        None,
    )?;
    let passthrough_args = crate::commands::utils::args::filter_passthrough_args(
        crate::commands::utils::args::PassthroughCommand::Test,
        &args.args,
    );
    if args.uses_component_script(&source.component, &passthrough_args)? {
        return Ok(());
    }

    crate::commands::source_command::resolve_source_context(
        &args.comp,
        &args.setting_args,
        &args.extension_override,
        Some(ExtensionCapability::Test),
    )
	.and_then(|context| {
		homeboy::core::extension::resolve::resolve_execution_context(
			&context.component,
            ExtensionCapability::Test,
		)
		.map(|_| ())
	})
    .map_err(|mut error| {
        error.details["review_capability_preflight"] = serde_json::json!({
            "capability": "test",
            "effective_component": {
                "id": source.component_id,
                "source_path": source.source_path,
                "config_provenance": review_test_config_provenance(&source),
            },
        });
        error.with_hint(
            "Review capability preflight failed before resource admission or Lab routing; repair the component capability, then retry the same command.",
        )
    })
}

fn review_test_config_provenance(
    source: &homeboy::core::engine::execution_context::ExecutionContext,
) -> String {
    let portable_config = source.source_path.join("homeboy.json");
    if portable_config.is_file() {
        return format!("portable component config: {}", portable_config.display());
    }
    format!(
        "resolved component '{}' without a portable homeboy.json at {} (registry or synthetic target)",
        source.component_id,
        source.source_path.display()
    )
}

fn review_test_deferred_workload_eligible(
    cli: &Cli,
    warning: &resource_policy::ResourcePolicyWarning,
    runner_admits_offload: bool,
) -> bool {
    cli.runner.is_none()
        && !runner_admits_offload
        && matches!(
            warning.recommendation,
            crate::commands::resources::ResourceRecommendation::Warm
                | crate::commands::resources::ResourceRecommendation::Hot
        )
        && matches!(
            cli.placement,
            crate::cli_surface::Placement::Auto | crate::cli_surface::Placement::LabOrLocal
        )
        && matches!(
            &cli.command,
            Commands::Review(review)
                if matches!(review.command, Some(crate::commands::review::ReviewCommand::Test(_)))
                    && review.lab_contract().is_some_and(|contract| contract.is_portable())
        )
}

/// Whether a resource-refused review test should be queued to wait for a Lab
/// runner. Waiting needs a runner to wait for: with no Lab inventory there is
/// nothing to route to, so the command executes locally instead (#18679).
fn review_test_defers_to_lab_runner(
    runner_selected: bool,
    deferral_eligible: bool,
    has_lab_wait_target: impl FnOnce() -> bool,
) -> bool {
    !runner_selected && deferral_eligible && has_lab_wait_target()
}

fn resource_policy_runner_hint<'a>(
    cli: &'a Cli,
    default_runner: Option<&'a str>,
) -> Option<&'a str> {
    cli.runner.as_deref().or(default_runner)
}

fn required_lab_placement(cli: &Cli, hot_command: resource_policy::HotCommand) -> bool {
    hot_command.lab_offload_supported
        && (cli.runner.is_some()
            || cli.placement == crate::cli_surface::Placement::Lab
            || (cli.placement == crate::cli_surface::Placement::Auto
                && matches!(
                    cli.command,
                    Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
                        command: crate::commands::agent_task::AgentTaskCommand::Cook(_),
                    })
                )))
}

fn run_startup_update_checks(command: &Commands) {
    // Startup update checks — skip for upgrade (it handles this itself).
    if !matches!(
        command,
        Commands::Upgrade(_) | Commands::Daemon(_) | Commands::SelfCmd(_)
    ) {
        homeboy_upgrade::upgrade::update_check::run_startup_check();
        homeboy_upgrade::upgrade::extension_update_check::run_startup_check();
    }
}

/// Validate the JSON-envelope output-file path. When the path is invalid,
/// emit the error envelope and return the process `ExitCode` the caller
/// should return; otherwise return `None` to continue.
fn output_file_path_exit_code(
    path: &str,
    command_identity: &output::CommandIdentity,
) -> Option<std::process::ExitCode> {
    if let Some(err) = output_runtime::validate_output_file_path(path) {
        output_runtime::emit_json_result_for_identity(Err(err), None, 2, command_identity);
        return Some(std::process::ExitCode::from(exit_code_to_u8(2)));
    }
    None
}

fn command_identity_from_matches(matches: &ArgMatches) -> output::CommandIdentity {
    let mut current = matches;
    let mut path = Vec::new();
    while let Some((name, subcommand)) = current.subcommand() {
        path.push(name.to_string());
        current = subcommand;
    }

    let Some(command) = path.first() else {
        return output::CommandIdentity::top_level("unknown");
    };
    let operation = path[1..].join(" ");
    if operation.is_empty() {
        output::CommandIdentity::top_level(command)
    } else {
        output::CommandIdentity::with_operation(command, operation)
    }
}

fn exit_code_to_u8(code: i32) -> u8 {
    if code <= 0 {
        0
    } else if code >= 255 {
        255
    } else {
        code as u8
    }
}

fn is_interactive_shell() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn normalize_runs_runner_options(cli: &mut Cli, normalized_args: &[String]) {
    if crate::commands::route::is_runs_list_runner_option(normalized_args)
        || matches!(&cli.command, Commands::Runs(args) if args.is_artifacts() || args.is_find())
        || is_runs_artifact_get_runner_option(normalized_args)
        || matches!(&cli.command, Commands::Runs(args) if args.is_artifact_get())
    {
        if let Commands::Runs(args) = &mut cli.command {
            cli.runner = args.absorb_global_runner_for_command_option(cli.runner.take());
        }
    }
}

/// Resolve a global `--runner` pin inside a runner-hosted exec before any
/// admission or placement consumer reads it. A pin naming the hosting runner
/// executes in place, so it is removed from both the typed CLI and the argv;
/// a pin naming another runner is a validation error.
fn normalize_runner_hosted_pin(
    cli: &mut Cli,
    normalized_args: &mut Vec<String>,
) -> crate::core::Result<()> {
    let Some(hosted) = crate::core::resource_policy_context::runner_hosted_runner_id() else {
        return Ok(());
    };
    let explicit = cli.runner.take();
    let pinned = explicit.is_some();
    cli.runner =
        crate::core::parsed_command_preflight::resolve_hosted_runner_pin(explicit, Some(&hosted))?;
    if pinned && cli.runner.is_none() {
        let mut args = std::mem::take(normalized_args).into_iter();
        while let Some(arg) = args.next() {
            if arg == "--" {
                normalized_args.push(arg);
                normalized_args.extend(args.by_ref());
            } else if arg == "--runner" {
                args.next();
            } else if !arg.starts_with("--runner=") {
                normalized_args.push(arg);
            }
        }
    }
    Ok(())
}

fn is_runs_artifact_get_runner_option(args: &[String]) -> bool {
    let Some(runs_index) = args.iter().position(|arg| arg == "runs") else {
        return false;
    };
    let Some(artifact_index) = args.iter().position(|arg| arg == "artifact") else {
        return false;
    };
    let Some(get_index) = args.iter().position(|arg| arg == "get") else {
        return false;
    };

    artifact_index > runs_index
        && get_index > artifact_index
        && args.iter().enumerate().any(|(index, arg)| {
            index > get_index && (arg == "--runner" || arg.starts_with("--runner="))
        })
}

/// Attempt to augment a clap error with entity suggestions.
/// Returns Some(augmented_message) when an actionable diagnostic is available.
fn try_augment_clap_error(
    e: &clap::Error,
    extension_health: &ExtensionCliHealth,
) -> Option<String> {
    // Extract unrecognized subcommand and parent command from error.
    let unrecognized = extract_unrecognized_from_error(e)?;
    let parent_command = extract_parent_command_from_error(e)?;

    // Entity matching (component/project/server/extension IDs) only makes
    // sense for a bare top-level token: that's the one place a user might
    // plausibly type an entity ID where a command was expected (`homeboy
    // catlog` instead of `homeboy component catlog`). For an unrecognized
    // subcommand nested under an already-known command (e.g. `agent-task
    // loop list`), the valid alternatives are a small, closed set that clap
    // itself already reports — there is no entity domain to consult. Running
    // full component/project inventory (which resolves git remotes for every
    // attached component) on every such error would turn a fail-fast parse
    // error into a slow, disk- and subprocess-heavy scan (#13630).
    let mut hints = command_domain_hints(&unrecognized, &parent_command).unwrap_or_else(|| {
        if parent_command.is_empty() {
            entity_suggest::find_entity_match(&unrecognized)
                .map(|entity_match| {
                    entity_suggest::generate_entity_hints(
                        &entity_match,
                        &parent_command,
                        &unrecognized,
                    )
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    });

    append_extension_health_hints(&mut hints, extension_health);

    if hints.is_empty() {
        return None;
    }

    // Build augmented output.
    let mut output = format!("error: unrecognized subcommand '{}'\n\n", unrecognized);
    for hint in hints {
        output.push_str(&format!("hint: {}\n", hint));
    }
    if parent_command.is_empty() {
        output.push_str("\nFor more information, try 'homeboy --help'");
    } else {
        output.push_str(&format!(
            "\nFor more information, try 'homeboy {} --help'",
            parent_command
        ));
    }

    Some(output)
}

/// Keep well-known control-plane terms out of persisted entity matching.
///
/// Entity IDs are user-defined, so a component can be a closer textual match
/// than the command domain the operator intended. These hints describe the
/// generic runner surface and deliberately require discovery before selecting
/// a runner ID.
fn command_domain_hints(unrecognized: &str, parent_command: &str) -> Option<Vec<String>> {
    if parent_command == "runner" && unrecognized == "jobs" {
        return Some(vec![
            "List runner jobs with `homeboy runner job list <runner-id>`".to_string(),
        ]);
    }

    if !parent_command.is_empty()
        || !(unrecognized.eq_ignore_ascii_case("lab")
            || homeboy::core::engine::text::levenshtein(&unrecognized.to_lowercase(), "runner")
                <= 2)
    {
        return None;
    }

    Some(vec![format!(
        "'{}' refers to the runner control plane. Discover runners with `homeboy runner list`, then inspect one with `homeboy runner status <runner-id>`",
        unrecognized
    )])
}

fn append_extension_health_hints(hints: &mut Vec<String>, extension_health: &ExtensionCliHealth) {
    if extension_health.load_error.is_some() || !extension_health.broken_link_ids.is_empty() {
        hints.push(
            "extension-provided commands may be unavailable; run `homeboy extension list` to inspect extension health".to_string(),
        );
    }

    if !extension_health.broken_link_ids.is_empty() {
        hints.extend(extension_health.broken_link_ids.iter().map(|id| {
            format!(
                "broken extension link `{id}`; repair with `homeboy extension relink {id} <path>` or `homeboy extension uninstall {id}`"
            )
        }));
    }
}

/// Extract the unrecognized subcommand string from a clap error.
fn extract_unrecognized_from_error(e: &clap::Error) -> Option<String> {
    use clap::error::ContextKind;

    // clap 4.x provides context via e.context().
    for (kind, value) in e.context() {
        if matches!(kind, ContextKind::InvalidSubcommand) {
            return Some(value.to_string());
        }
    }

    // Fallback: parse from error message. Clap wording varies between
    // contexts and versions.
    let msg = e.to_string();
    for marker in ["unrecognized subcommand '", "subcommand '"] {
        if let Some(start) = msg.find(marker) {
            let rest = &msg[start + marker.len()..];
            if let Some(end) = rest.find('\'') {
                return Some(rest[..end].to_string());
            }
        }
    }
    for marker in ["unrecognized subcommand `", "subcommand `"] {
        if let Some(start) = msg.find(marker) {
            let rest = &msg[start + marker.len()..];
            if let Some(end) = rest.find('`') {
                return Some(rest[..end].to_string());
            }
        }
    }

    None
}

/// Extract the parent command from a clap error's usage string.
fn extract_parent_command_from_error(e: &clap::Error) -> Option<String> {
    use clap::error::ContextKind;

    let usage = e
        .context()
        .find_map(|(kind, value)| matches!(kind, ContextKind::Usage).then(|| value.to_string()))
        .unwrap_or_else(|| e.to_string());
    let parent = usage
        .lines()
        .find_map(|line| line.strip_prefix("Usage: homeboy "))
        .unwrap_or_default();
    Some(
        parent
            .split_whitespace()
            .take_while(|word| !word.starts_with(['[', '<']))
            .collect::<Vec<_>>()
            .join(" "),
    )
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
    #[cfg(unix)]
    use std::path::Path;

    #[test]
    fn diagnose_and_status_human_default_to_terminal_unless_json_is_requested() {
        for (verb, flags, tty, piped) in [
            ("diagnose", &[][..], true, false),
            ("diagnose", &["--human"], true, true),
            ("diagnose", &["--json"], false, false),
            ("diagnose", &["--output", "diagnosis.json"], false, false),
            ("status", &[], true, false),
            ("status", &["--human"], true, true),
            ("status", &["--json"], false, false),
            ("status", &["--output", "status.json"], false, false),
            ("status", &["--full"], false, false),
            ("status", &["--full", "--human"], true, true),
        ] {
            let matches = Cli::command_with_scoped_lab_args()
                .try_get_matches_from(
                    ["homeboy", "agent-task", verb, "run"]
                        .into_iter()
                        .chain(flags.iter().copied()),
                )
                .unwrap();
            assert_eq!(human_output_for_matches(&matches, || true), tty);
            assert_eq!(human_output_for_matches(&matches, || false), piped);
        }
    }

    #[cfg(unix)]
    #[test]
    fn review_route_placement_does_not_run_git() {
        let name = crate::test_support::harness_test_name(
            module_path!(),
            "review_route_placement_does_not_run_git_child",
        );
        let output =
            crate::test_support::run_child_test(
                std::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args(["--exact", &name, "--ignored"]),
                &name,
            );
        assert!(output.status.success(), "{output:?}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "runs with an isolated CWD and PATH in a child process"]
    fn review_route_placement_does_not_run_git_child() {
        crate::test_support::with_isolated_home(|home| {
            let checkout = home.path().join("checkout");
            std::fs::create_dir(&checkout).unwrap();
            std::fs::write(checkout.join("homeboy.json"), r#"{"id":"fixture"}"#).unwrap();
            crate::core::component::write_standalone_component_config(
                &crate::core::component::Component {
                    id: "fixture".to_string(),
                    local_path: checkout.display().to_string(),
                    ..Default::default()
                },
            )
            .unwrap();
            std::env::set_current_dir(&checkout).unwrap();
            let bin = home.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            homeboy_test_support::write_executable(
                &bin.join("git"),
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> git-calls\nexit 1\n",
                0o755,
            )
            .unwrap();
            let _path = crate::test_support::EnvVarGuard::set("PATH", bin);

            let cli = Cli::parse_from(["homeboy", "--placement", "lab", "review", "test"]);
            let directive = placement_directive(&cli, Some("lab-a"), false);
            assert_eq!(directive.runner.as_ref().unwrap().runner_id, "lab-a");
            let calls = checkout.join("git-calls");
            assert!(
                !calls.exists(),
                "placement invoked git: {:?}",
                std::fs::read_to_string(calls)
            );
        });
    }

    #[test]
    fn review_test_without_lab_inventory_runs_locally_instead_of_waiting() {
        // No Lab runner to wait for (isolated gate HOME): never defer.
        assert!(!review_test_defers_to_lab_runner(false, true, || false));
        // A configured wait target keeps the durable runner-wait deferral.
        assert!(review_test_defers_to_lab_runner(false, true, || true));
        // A selected runner or an ineligible command never consults inventory.
        assert!(!review_test_defers_to_lab_runner(true, true, || {
            panic!("selected runner must not read inventory")
        }));
        assert!(!review_test_defers_to_lab_runner(false, false, || {
            panic!("ineligible command must not read inventory")
        }));
    }
    use homeboy::core::parsed_command_preflight::RunnerIntent;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    #[test]
    fn read_polling_and_local_placement_never_refresh_runner_readiness() {
        let _lock = env_lock().lock().unwrap_or_else(|err| err.into_inner());
        let _home = crate::core::test_support::HomeGuard::new();
        use crate::core::parsed_command_preflight::{
            resolve_parsed_command_preflight, ParsedCommandPolicySnapshot,
            ResourceAdmissionEvidence,
        };
        for args in [
            vec![
                "homeboy",
                "--placement",
                "local",
                "workload",
                "run",
                "--kind",
                "bench",
            ],
            vec!["homeboy", "agent-task", "status", "run-123"],
            vec!["homeboy", "runs", "list", "--kind", "agent-task"],
            vec!["homeboy", "runs", "logs", "run-123"],
            vec!["homeboy", "agent-task", "diagnose", "run-123"],
            vec![
                "homeboy",
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--prompt",
                "inspect",
                "--to-worktree",
                "fixture@task",
                "--verify",
                "true",
            ],
            vec![
                "homeboy",
                "--placement",
                "local",
                "agent-task",
                "run",
                "prompt",
            ],
            vec![
                "homeboy",
                "--placement",
                "local",
                "agent-task",
                "status",
                "run-123",
            ],
            vec![
                "homeboy",
                "--runner",
                "lab-a",
                "agent-task",
                "status",
                "run-123",
            ],
            vec![
                "homeboy",
                "--placement",
                "lab",
                "agent-task",
                "status",
                "run-123",
            ],
        ] {
            let cli = Cli::parse_from(&args);
            let normalized: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            let input = resource_policy::parsed_command_preflight_input(&cli, &normalized);
            let (readiness, selected) = parsed_command_runner_evidence(
                &cli,
                &input,
                |_| panic!("must not refresh live readiness: {args:?}"),
                || Ok(Some("lab-a".to_string())),
            );
            assert!(readiness.is_none());
            let result = resolve_parsed_command_preflight(
                normalized,
                input,
                ParsedCommandPolicySnapshot {
                    resource_admission_evidence: ResourceAdmissionEvidence::Observed {
                        pressure: crate::core::parsed_command_preflight::ResourceHeat::None,
                    },
                    resource_policy: None,
                    lab_readiness: None,
                    selected_runner_id: selected.clone(),
                    generic_route: generic_route_policy_snapshot(&cli, selected),
                    deferred_pressure_refusal: false,
                    runner_admitted: false,
                    auto_local_capacity_fallback: false,
                },
            )
            .expect("read routing needs no workload admission evidence");
            let falls_back = cli.placement != crate::cli_surface::Placement::Local
                && resource_policy::is_cook_id_route(&cli.command);
            assert_eq!(
                result.selected_runner_id.as_deref(),
                falls_back.then_some("lab-a"),
                "{args:?}"
            );
            assert_eq!(
                result.generic_route_runner_id.as_deref(),
                falls_back.then_some("lab-a"),
                "{args:?}"
            );
        }
    }

    /// #20972: on a host that denies local placement, `agent-task recover`
    /// passes preflight whether or not the controller owns the Cook, while an
    /// explicit local placement and a workload without an admitted runner stay
    /// refused.
    #[test]
    fn denying_host_admits_recover_coordination_and_refuses_workloads() {
        use crate::core::parsed_command_preflight::{
            resolve_with_local_execution_policy, ParsedCommandPolicySnapshot,
            ResourceAdmissionEvidence, ResourceHeat,
        };

        crate::test_support::with_isolated_home(|home| {
            let policy = home.path().join("policy.json");
            std::fs::write(&policy, r#"{"placement":{"local":"denied"}}"#).unwrap();
            let _policy = crate::test_support::EnvVarGuard::set(
                crate::core::placement_policy::HOST_POLICY_PATH_ENV,
                policy.to_str().unwrap(),
            );
            crate::agents::agent_task_lifecycle::prepare_unmaterialized_cook_admission(
                "owned-cook",
                serde_json::json!({ "request_ref": "sha256:fixture" }),
                "blocked_runner_unavailable",
                "runner disconnected",
            )
            .expect("record a controller-owned Cook");
            // The configured runner is known but was never admitted.
            let preflight = |args: &[&str]| {
                let argv: Vec<String> = ["homeboy"]
                    .iter()
                    .chain(args)
                    .map(|arg| arg.to_string())
                    .collect();
                let cli = Cli::parse_from(&argv);
                enforce_host_placement_policy(&cli)?;
                let input = resource_policy::parsed_command_preflight_input(&cli, &argv);
                let (_, selected) = parsed_command_runner_evidence(
                    &cli,
                    &input,
                    |_| {
                        Ok(lab_readiness(
                            crate::runner::runners::LabRunnerReadinessState::Disconnected,
                        ))
                    },
                    || Ok(Some("lab-a".to_string())),
                );
                resolve_with_local_execution_policy(
                    argv,
                    input,
                    ParsedCommandPolicySnapshot {
                        resource_admission_evidence: ResourceAdmissionEvidence::Observed {
                            pressure: ResourceHeat::None,
                        },
                        resource_policy: None,
                        lab_readiness: None,
                        selected_runner_id: selected.clone(),
                        generic_route: generic_route_policy_snapshot(&cli, selected),
                        deferred_pressure_refusal: false,
                        runner_admitted: false,
                        auto_local_capacity_fallback: false,
                    },
                    host_placement_denial(&cli).as_ref(),
                )
            };

            for (cook, runner) in [("owned-cook", None), ("lab-owned-cook", Some("lab-a"))] {
                for flags in [
                    &[][..],
                    &["--placement", "lab"],
                    &["--regate"],
                    &["--regate", "--placement", "lab"],
                    &["--publish-partial"],
                ] {
                    let args = [&["agent-task", "recover", cook], flags].concat();
                    let result = preflight(&args)
                        .unwrap_or_else(|error| panic!("{args:?} was refused: {error}"));
                    assert_eq!(
                        result.generic_route_runner_id.as_deref(),
                        runner,
                        "{args:?}"
                    );
                }
            }
            for args in [
                &[
                    "agent-task",
                    "recover",
                    "owned-cook",
                    "--placement",
                    "local",
                ][..],
                &[
                    "agent-task",
                    "recover",
                    "owned-cook",
                    "--placement",
                    "lab-or-local",
                ],
                &["review", "test", "fixture"],
            ] {
                let error = preflight(args).expect_err("local execution stays denied");
                assert_eq!(
                    error.code.as_str(),
                    "placement.local_denied_by_host",
                    "{args:?}"
                );
            }
        });
    }

    /// #18334: Auto Cook resolves its placement from live Lab evidence. A ready
    /// Lab (including one carrying non-blocking warning reasons) is selected;
    /// a failed Lab observation refuses with `lab_unavailable` and never
    /// selects the controller.
    #[test]
    fn auto_cook_never_selects_the_controller_when_lab_evidence_is_missing() {
        use crate::core::parsed_command_preflight::{
            resolve_parsed_command_preflight, ParsedCommandPolicySnapshot,
            ResourceAdmissionEvidence, ResourceHeat,
        };
        use homeboy_lab_contract::EffectiveExecutionPlacement;

        let _lock = env_lock().lock().unwrap_or_else(|err| err.into_inner());
        let args = [
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "inspect",
            "--to-worktree",
            "fixture@task",
            "--verify",
            "true",
        ];
        let cli = Cli::parse_from(args);
        let normalized: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let input = resource_policy::parsed_command_preflight_input(&cli, &normalized);
        let resolve = |readiness: Option<crate::runner::runners::LabRunnerReadiness>,
                       selected: Option<String>| {
            resolve_parsed_command_preflight(
                normalized.clone(),
                input.clone(),
                ParsedCommandPolicySnapshot {
                    // Hot controller: a controller-local route would queue
                    // behind pressure exactly as in the incident.
                    resource_admission_evidence: ResourceAdmissionEvidence::Observed {
                        pressure: ResourceHeat::Hot,
                    },
                    resource_policy: None,
                    lab_readiness: readiness
                        .as_ref()
                        .map(|readiness| parsed_lab_readiness_snapshot(&cli, readiness)),
                    selected_runner_id: selected.clone(),
                    generic_route: generic_route_policy_snapshot(&cli, selected.clone()),
                    deferred_pressure_refusal: false,
                    runner_admitted: selected.as_ref().is_some_and(|runner_id| {
                        readiness.as_ref().is_some_and(|readiness| {
                            readiness.state
                                == crate::runner::runners::LabRunnerReadinessState::ConnectedReady
                                && readiness.available_runner_ids.contains(runner_id)
                        })
                    }),
                    auto_local_capacity_fallback: false,
                },
            )
        };

        // Ready Lab, with and without a non-blocking warning reason.
        for reasons in [Vec::new(), vec!["daemon_unverified".to_string()]] {
            let (readiness, selected) = parsed_command_runner_evidence(
                &cli,
                &input,
                |_| {
                    let mut ready = lab_readiness(
                        crate::runner::runners::LabRunnerReadinessState::ConnectedReady,
                    );
                    ready.reasons = reasons.clone();
                    Ok(ready)
                },
                || Ok(Some("lab-a".to_string())),
            );
            let result = resolve(readiness, selected).expect("a ready Lab admits the Cook");
            assert_eq!(result.placement.selected, EffectiveExecutionPlacement::Lab);
            assert_eq!(result.selected_runner_id.as_deref(), Some("lab-a"));
        }

        let explicit_args: Vec<&str> = args.iter().copied().chain(["--placement", "lab"]).collect();
        let explicit = Cli::parse_from(explicit_args);
        let explicit_input =
            resource_policy::parsed_command_preflight_input(&explicit, &normalized);
        let (readiness, selected) = parsed_command_runner_evidence(
            &explicit,
            &explicit_input,
            |_| {
                let mut ready =
                    lab_readiness(crate::runner::runners::LabRunnerReadinessState::ConnectedReady);
                ready.selected_runner_id = Some("host-daemon".to_string());
                Ok(ready)
            },
            || panic!("cook requires live evidence"),
        );
        let refusal = resolve(readiness, selected).expect_err("self-offload must fail at launch");
        assert!(refusal.to_string().contains("remote direct SSH runner"));

        // The Lab admission refresh itself failed: this is not a Lab-less host.
        let (readiness, selected) = parsed_command_runner_evidence(
            &cli,
            &input,
            |_| {
                let mut error = crate::core::Error::new(
                    crate::core::ErrorCode::RunnerLabTransportFailure,
                    "No Lab runner completed the bounded admission refresh",
                    serde_json::json!({
                        "runner_failures": [{
                            "code": "validation.invalid_argument",
                            "details": {"recovery_command": "homeboy runner connect homeboy-lab"},
                        }],
                    }),
                );
                error.retryable = Some(true);
                Err(error)
            },
            || Ok(Some("homeboy-lab".to_string())),
        );
        let readiness = readiness.expect("a failed refresh stays typed Lab evidence");
        assert_ne!(
            readiness.state,
            crate::runner::runners::LabRunnerReadinessState::Absent
        );
        assert!(selected.is_none());
        let error = resolve(Some(readiness), selected)
            .expect_err("auto Cook must refuse rather than select the controller");
        assert_eq!(error.code, crate::core::ErrorCode::RunnerLabUnavailable);
        assert_eq!(error.details["reason"], "lab_unavailable");
        assert_eq!(
            error.details["next_action"],
            "homeboy runner connect homeboy-lab"
        );
        assert_eq!(error.details["refused_by"], "readiness");
        assert!(error.details["runner_state"]["connected"].is_null());
    }

    #[test]
    fn auto_cook_on_a_colocated_lab_is_local_before_admission() {
        let cook = |placement: &'static str, runner: Option<&'static str>| {
            let mut args = vec!["homeboy"];
            match runner {
                Some(runner) => args.extend(["--runner", runner]),
                None => args.extend(["--placement", placement]),
            }
            args.extend([
                "agent-task",
                "cook",
                "--prompt",
                "x",
                "--to-worktree",
                "fixture@task",
                "--verify",
                "true",
            ]);
            Cli::parse_from(args)
        };
        let auto_status = Cli::parse_from(["homeboy", "agent-task", "status", "run-1"]);
        for (mut cli, lab_runner, expected) in [
            // The Lab runner is this host: Auto runs locally, so the Cook takes
            // no durable admission that would wait on the busy host daemon.
            (
                cook("auto", None),
                "host-daemon",
                crate::cli_surface::Placement::Local,
            ),
            // A remote Lab keeps Auto routing and its queued admission.
            (
                cook("auto", None),
                "homeboy-lab",
                crate::cli_surface::Placement::Auto,
            ),
            // Explicit placement and runner pins are the caller's choice.
            (
                cook("lab", None),
                "host-daemon",
                crate::cli_surface::Placement::Lab,
            ),
            (
                cook("auto", Some("lab-a")),
                "host-daemon",
                crate::cli_surface::Placement::Auto,
            ),
            (
                auto_status,
                "host-daemon",
                crate::cli_surface::Placement::Auto,
            ),
        ] {
            place_colocated_auto_cook(&mut cli, || Ok(Some(lab_runner.to_string())));
            assert_eq!(cli.placement, expected, "{lab_runner}");
            if expected == crate::cli_surface::Placement::Local {
                assert!(!nonlocal_cook_requires_durable_admission(&cli));
            }
        }
    }

    #[test]
    fn placing_commands_keep_live_runner_admission() {
        let _lock = env_lock().lock().unwrap_or_else(|err| err.into_inner());
        for args in [
            vec!["homeboy", "workload", "run", "--kind", "bench"],
            vec![
                "homeboy",
                "agent-task",
                "cook",
                "--prompt",
                "inspect",
                "--to-worktree",
                "fixture@task",
                "--verify",
                "true",
            ],
            vec!["homeboy", "agent-task", "run", "prompt"],
            vec![
                "homeboy",
                "--runner",
                "lab-a",
                "agent-task",
                "run",
                "prompt",
            ],
        ] {
            let cli = Cli::parse_from(&args);
            let normalized: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            let input = resource_policy::parsed_command_preflight_input(&cli, &normalized);
            let mut refreshed = false;
            let (readiness, selected) = parsed_command_runner_evidence(
                &cli,
                &input,
                |runner| {
                    refreshed = true;
                    assert_eq!(runner, cli.runner.as_deref());
                    Ok(lab_readiness(
                        crate::runner::runners::LabRunnerReadinessState::ConnectedReady,
                    ))
                },
                || Ok(Some("lab-a".to_string())),
            );
            assert!(refreshed);
            assert!(readiness.is_some());
            assert!(selected.is_some());
        }
    }

    #[test]
    fn capability_admission_skips_lookup_only_when_nothing_is_required() {
        assert!(runner_satisfies_admission_capabilities(
            "runner-that-does-not-exist",
            &BTreeSet::new()
        )
        .expect("empty requirements"));
        let error = runner_satisfies_admission_capabilities(
            "runner-that-does-not-exist",
            &BTreeSet::from(["homeboy"]),
        )
        .expect_err("unknown runner must fail admission");

        assert_eq!(error.details["id"], "runner_not_found");
    }

    #[test]
    fn capability_admission_rejects_empty_api_envelopes() {
        let error = capabilities_from_response(RunnerApiCapabilitiesResponse {
            schema: homeboy_runner_contract::RUNNER_API_CAPABILITIES_RESPONSE_SCHEMA.to_string(),
            api_version: RUNNER_API_V1,
            runner_id: "runner-a".to_string(),
            capabilities: None,
            failure: None,
        })
        .expect_err("empty envelope must fail admission");

        assert!(error
            .message
            .contains("omitted both capabilities and failure"));
    }

    fn lab_readiness(
        state: crate::runner::runners::LabRunnerReadinessState,
    ) -> crate::runner::runners::LabRunnerReadiness {
        crate::runner::runners::LabRunnerReadiness {
            state,
            selected_runner_id: (state
                == crate::runner::runners::LabRunnerReadinessState::ConnectedReady)
                .then(|| "lab-a".to_string()),
            available_runner_ids: (state
                == crate::runner::runners::LabRunnerReadinessState::ConnectedReady)
                .then(|| vec!["lab-a".to_string()])
                .unwrap_or_default(),
            reasons: Vec::new(),
            remediation_commands: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn with_new_cook_launch_fixture<T>(test: impl FnOnce(&Path, &Path, &Path) -> T) -> T {
        crate::test_support::with_isolated_home(|home| {
            use crate::core::test_support::{run_git_command, EnvVarGuard};
            let (_fixture, repo) =
                crate::test_support::shared_committed_git_repo_fixture("repository");
            run_git_command(
                &repo,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/fixture/repository.git",
                ],
            );
            run_git_command(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
            run_git_command(
                &repo,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ],
            );
            let _capacity =
                homeboy::core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                    &repo,
                );
            let bin = home.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let gh_trace = home.path().join("gh-trace");
            let estimate_trace = home.path().join("estimate-trace");
            let old_path = std::env::var("PATH").unwrap();
            homeboy_test_support::write_executable(
                &bin.join("gh"),
                r#"#!/bin/sh
case "$*" in
  api*closedByPullRequestsReferences*) lookup=closing ;;
  'pr list'*--search*) lookup=search ;;
  'pr list'*--head*) lookup=history ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 1 ;;
esac
printf '%s\n' "$lookup" >> "$COOK_TEST_GH_TRACE"
printf '[]\n'
"#,
                0o755,
            )
            .unwrap();
            homeboy_test_support::write_executable(
                &bin.join("git"),
                r#"#!/bin/sh
if [ "$*" = 'rev-parse --verify --end-of-options origin/main^{commit}' ]; then
    printf 'estimate\n' >> "$COOK_TEST_ESTIMATE_TRACE"
fi
PATH="$COOK_TEST_REAL_PATH" exec git "$@"
"#,
                0o755,
            )
            .unwrap();
            let _path = EnvVarGuard::set("PATH", format!("{}:{old_path}", bin.display()));
            let _real_path = EnvVarGuard::set("COOK_TEST_REAL_PATH", old_path);
            let _gh_trace = EnvVarGuard::set("COOK_TEST_GH_TRACE", gh_trace.display().to_string());
            let _estimate_trace = EnvVarGuard::set(
                "COOK_TEST_ESTIMATE_TRACE",
                estimate_trace.display().to_string(),
            );
            crate::runner::runners::create(
                &serde_json::json!({
                    "id": "lab-a", "kind": "local", "workspace_root": home.path().join("runner"),
                })
                .to_string(),
                false,
            )
            .unwrap();
            let _preflight =
                crate::core::parsed_command_preflight::isolate_captured_result_for_test();
            homeboy::agents::agent_task_service::with_scheduling_daemon_start(
                // Persist successful launches, but leave them queued instead of starting a daemon.
                || {
                    Err(crate::core::Error::internal_unexpected(
                        "fixture daemon offline",
                    ))
                },
                || test(&repo, &gh_trace, &estimate_trace),
            )
        })
    }

    #[cfg(unix)]
    fn launch_fixture_cook(
        repo: &Path,
        cook_id: &str,
        gate: &str,
        wait: bool,
    ) -> std::process::ExitCode {
        let mut args = argv(&[
            "homeboy",
            "agent-task",
            "cook",
            "--repo",
            repo.to_str().unwrap(),
            "--task-url",
            "https://github.com/fixture/repository/issues/21513",
            "--run-id",
            cook_id,
            "--backend",
            "fixture",
            "--no-finalize",
            "--verify",
            gate,
        ]);
        if wait {
            args.insert(1, "--wait".into());
        }
        CliRuntime::new().run_from_args_inner(args, |_| {
            Ok(lab_readiness(
                crate::runner::runners::LabRunnerReadinessState::ConnectedReady,
            ))
        })
    }

    #[cfg(unix)]
    fn new_cook_launch_trace(wait: bool) -> (Vec<String>, Vec<String>) {
        with_new_cook_launch_fixture(|repo, gh_trace, estimate_trace| {
            assert_eq!(
                launch_fixture_cook(repo, "fixture-launch", "true", wait),
                std::process::ExitCode::SUCCESS,
            );
            let record =
                homeboy::agents::agent_task_lifecycle::exact_record("fixture-launch").unwrap();
            assert!(record.unmaterialized_admission().is_some());
            let trace = |path| {
                std::fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .map(str::to_owned)
                    .collect()
            };
            (trace(gh_trace), trace(estimate_trace))
        })
    }

    #[cfg(unix)]
    #[test]
    fn new_cook_launch_resolves_its_destination_once() {
        for wait in [false, true] {
            assert_eq!(
                new_cook_launch_trace(wait).0,
                ["closing", "search", "history"]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_cook_launch_estimates_its_transfer_once() {
        for wait in [false, true] {
            assert_eq!(new_cook_launch_trace(wait).1, ["estimate"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_cook_launch_reads_the_runner_identity_once() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        with_new_cook_launch_fixture(|repo, gh_trace, _| {
            let root = gh_trace.parent().unwrap();
            let reads = root.join("identity-reads");
            let _trace = crate::test_support::EnvVarGuard::set("COOK_TEST_IDENTITY_READS", &reads);
            let _controller =
                crate::test_support::EnvVarGuard::set("HOMEBOY_CONTROLLER_ID", "cook-identity");
            homeboy_test_support::write_executable(
                &root.join("bin/ssh"),
                r#"#!/bin/sh
case "$*" in
  *'self identity'*)
    echo probe >> "$COOK_TEST_IDENTITY_READS"
    echo '{"version":"1.2.3","display":"homeboy 1.2.3+fixture"}' ;;
  *) exit 1 ;;
esac
"#,
                0o755,
            )
            .unwrap();
            crate::core::server::create(
                r#"{"id":"identity-lab","host":"192.0.2.1","user":"fixture"}"#,
                false,
            )
            .unwrap();
            crate::runner::runners::create(
                &serde_json::json!({
                    "id": "identity-lab", "kind": "ssh", "server_id": "identity-lab",
                    "workspace_root": root.join("runner"), "homeboy_path": "/fixture/homeboy",
                })
                .to_string(),
                false,
            )
            .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let session =
                crate::core::paths::runner_controller_session_file("identity-lab", "cook-identity")
                    .unwrap();
            std::fs::create_dir_all(session.parent().unwrap()).unwrap();
            std::fs::write(
                session,
                serde_json::json!({
                    "runner_id": "identity-lab", "server_id": "identity-lab",
                    "controller_id": "cook-identity", "local_port": addr.port(),
                    "local_url": format!("http://{addr}"), "remote_daemon_lease_id": "fixture-lease",
                    "homeboy_version": "1.2.3", "homeboy_build_identity": "homeboy 1.2.3+fixture",
                    "connected_at": "2026-01-01T00:00:00Z",
                })
                .to_string(),
            )
            .unwrap();
            listener.set_nonblocking(true).unwrap();
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            let daemon = std::thread::spawn(move || {
                let freshness = serde_json::json!({
                    "lease_id": "fixture-lease", "fresh": true, "restartable": false, "active_jobs": 0,
                });
                loop {
                    let (mut stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if !matches!(
                                stopped.recv_timeout(Duration::from_millis(5)),
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                            ) {
                                return;
                            }
                            continue;
                        }
                        Err(error) => panic!("fixture daemon: {error}"),
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut request = String::new();
                    let _ = BufReader::new(&stream).read_line(&mut request);
                    let path = request.split_whitespace().nth(1);
                    let body = match path {
                        Some("/health") => serde_json::json!({"freshness": freshness}),
                        Some("/version") => serde_json::json!({"version": "1.2.3"}),
                        Some(homeboy_runner_contract::RUNNER_API_DESCRIBE_PATH) => {
                            serde_json::json!({"success": true, "data": {"body": {
                                "schema": homeboy_runner_contract::RUNNER_SERVICE_OBSERVATION_SCHEMA,
                                "lease_id": "fixture-lease",
                                "freshness": freshness, "active_runner_job_count": 0,
                                "active_runner_jobs": [], "stale_runner_jobs": [],
                            }}})
                        }
                        _ => continue,
                    }
                    .to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            let exit = CliRuntime::new().run_from_args_inner(
                argv(&[
                    "homeboy",
                    "--runner",
                    "identity-lab",
                    "agent-task",
                    "cook",
                    "--repo",
                    repo.to_str().unwrap(),
                    "--task-url",
                    "https://github.com/fixture/repository/issues/21513",
                    "--run-id",
                    "fixture-identity-launch",
                    "--backend",
                    "fixture",
                    "--no-finalize",
                    "--verify",
                    "true",
                ]),
                |runner| {
                    // Independent readiness observations in the same launch invalidate
                    // status probes, but share the successful binary identity observation.
                    live_lab_readiness(runner)?;
                    live_lab_readiness(runner)
                },
            );
            drop(stop);
            daemon.join().unwrap();
            assert_eq!(exit, std::process::ExitCode::SUCCESS);
            let record =
                homeboy::agents::agent_task_lifecycle::exact_record("fixture-identity-launch")
                    .unwrap();
            assert!(record.unmaterialized_admission().is_some());
            assert_eq!(std::fs::read_to_string(reads).unwrap(), "probe\n");
        });
    }

    #[cfg(unix)]
    #[test]
    fn refused_cook_launch_leaves_no_reservation() {
        use homeboy::agents::{agent_task_lifecycle::exact_record, agent_task_service};

        with_new_cook_launch_fixture(|repo, gh_trace, _| {
            assert_eq!(
                launch_fixture_cook(repo, "fixture-refused", "homeboy nonexistent-gate", false),
                std::process::ExitCode::from(2),
            );
            // Destination resolution follows the precheck. The invalid gate is
            // rejected later, before any Cook record is created.
            assert!(gh_trace.is_file());
            assert!(
                agent_task_service::unrecorded_cook_admission_status("fixture-refused")
                    .unwrap()
                    .is_none()
            );
            assert!(exact_record("fixture-refused").is_err());

            assert_eq!(
                launch_fixture_cook(repo, "fixture-retry", "true", false),
                std::process::ExitCode::SUCCESS,
            );
            assert!(exact_record("fixture-retry")
                .unwrap()
                .unmaterialized_admission()
                .is_some());
            assert!(exact_record("fixture-refused").is_err());
        });
    }

    /// #20460: a Lab daemon self-upgrade restarts it on a new loopback port,
    /// leaving the controller tunnel forwarding to the old one. The next auto
    /// Cook admission (a preview here, the path that refused with
    /// `lab_unavailable`) re-attaches the tunnel to the runner's current
    /// daemon instead of asking the operator for `runner connect`.
    #[test]
    fn auto_cook_admission_follows_a_runner_daemon_that_changed_port() {
        use crate::runner::auto_placement_reconnect::AutoPlacementReconnect;
        use crate::runner::runners::LabRunnerReadinessState;
        use std::cell::Cell;

        crate::test_support::with_isolated_home(|_| {
            // The runner's live daemon port and the port the controller's
            // tunnel forwards to.
            let daemon_port = Cell::new(40089_u16);
            let tunnel_port = Cell::new(40089_u16);
            let connects = Cell::new(0);
            let observe = |runner: Option<&str>| {
                assert_eq!(runner, None, "auto placement pins no runner");
                Ok(if tunnel_port.get() == daemon_port.get() {
                    lab_readiness(LabRunnerReadinessState::ConnectedReady)
                } else {
                    crate::runner::runners::LabRunnerReadiness {
                        reasons: vec![
                            "not_connected".to_string(),
                            "active_jobs_unavailable".to_string(),
                        ],
                        remediation_commands: vec!["homeboy runner connect lab-a".to_string()],
                        ..lab_readiness(LabRunnerReadinessState::Disconnected)
                    }
                })
            };
            let reconnect = |observed: &crate::runner::runners::LabRunnerReadiness| {
                assert_eq!(observed.state, LabRunnerReadinessState::Disconnected);
                // The existing connect path adopts the runner's live daemon.
                connects.set(connects.get() + 1);
                tunnel_port.set(daemon_port.get());
                (
                    observe(None).expect("refreshed readiness"),
                    AutoPlacementReconnect {
                        attempted: true,
                        succeeded: true,
                        runner_id: Some("lab-a".to_string()),
                        reason: None,
                    },
                )
            };
            let cli = Cli::parse_from([
                "homeboy",
                "--placement",
                "auto",
                "agent-task",
                "cook",
                "--prompt",
                "implement the fix",
                "--to-worktree",
                "homeboy@cook-routing",
                "--verify",
                "cargo test --locked",
            ]);
            let admit = || {
                let normalized = vec!["homeboy".to_string()];
                let input = resource_policy::parsed_command_preflight_input(&cli, &normalized);
                resolve_live_parsed_command_preflight_with(
                    &cli, normalized, input, observe, reconnect,
                )
            };

            let first = admit().expect("first admission reaches the connected Lab");
            assert_eq!(first.selected_runner_id.as_deref(), Some("lab-a"));
            assert_eq!(connects.get(), 0, "a connected Lab needs no reconnect");

            // The runner daemon self-upgrades and binds a new port.
            daemon_port.set(46053);

            let second =
                admit().expect("second admission re-attaches instead of refusing lab_unavailable");
            assert_eq!(second.selected_runner_id.as_deref(), Some("lab-a"));
            assert_eq!(
                second.placement.selected,
                homeboy_lab_contract::EffectiveExecutionPlacement::Lab
            );
            assert_eq!(connects.get(), 1);
            assert_eq!(tunnel_port.get(), 46053);
        });
    }

    #[test]
    fn explicit_lab_placement_resolves_only_a_ready_policy_runner() {
        use crate::runner::runners::LabRunnerReadinessState;

        let cli = Cli::parse_from([
            "homeboy",
            "--placement",
            "lab",
            "agent-task",
            "cook",
            "--prompt",
            "route the provider attempt",
            "--to-worktree",
            "fixture@lab-placement",
            "--verify",
            "true",
        ]);
        let command = resource_policy::hot_command(&cli.command).expect("verified Cook is hot");
        assert!(required_lab_placement(&cli, command));
        assert_eq!(cli.runner, None);

        for (state, expected) in [
            (LabRunnerReadinessState::ConnectedReady, Some("lab-a")),
            (LabRunnerReadinessState::Stale, None),
            (LabRunnerReadinessState::Disconnected, None),
            (LabRunnerReadinessState::CapacityBlocked, None),
        ] {
            let readiness = lab_readiness(state);
            let selected =
                resource_policy_runner_hint(&cli, readiness.selected_runner_id.as_deref());
            assert_eq!(selected, expected, "{state:?}");
        }
    }

    fn hot_resources() -> crate::commands::resources::DoctorOutput {
        use crate::commands::resources::{
            DoctorOutput, LoadSummary, ProcessSummary, ResourceRecommendation, RigLeaseSummary,
        };

        DoctorOutput {
            command: "self.resources",
            recommendation: ResourceRecommendation::Warm,
            load: LoadSummary {
                one: Some(4.0),
                five: Some(4.0),
                fifteen: Some(4.0),
                cpu_count: 2,
                recommendation: ResourceRecommendation::Warm,
            },
            memory: None,
            processes: ProcessSummary {
                relevant_count: 0,
                top_cpu: Vec::new(),
                top_rss: Vec::new(),
                recommendation: ResourceRecommendation::Ok,
            },
            rig_leases: RigLeaseSummary {
                active_count: 0,
                concurrency_limit: None,
                leases: Vec::new(),
                recommendation: ResourceRecommendation::Ok,
            },
            notes: Vec::new(),
        }
    }

    fn cook_hot_command() -> resource_policy::HotCommand {
        resource_policy::HotCommand {
            label: "agent-task cook/run-plan/retry --run",
            lab_offload_supported: true,
            lab_offload_unsupported_reason: None,
            allows_warm_runner_coordination: true,
            offload_only_when_hot: false,
        }
    }

    #[test]
    fn cook_preview_never_consults_resource_preflight() {
        for placement in [
            vec!["--placement", "lab"],
            vec!["--placement", "auto"],
            vec!["--runner", "homeboy-lab"],
        ] {
            let mut args = vec!["homeboy"];
            args.extend(placement.iter().copied());
            args.extend([
                "agent-task",
                "cook",
                "--preview",
                "--prompt",
                "inspect the task",
                "--to-worktree",
                "fixture@preview",
                "--verify",
                "true",
            ]);
            let cli = Cli::parse_from(args);

            assert_eq!(
                preflight_hot_command_with(
                    &cli,
                    None,
                    &output::CommandIdentity::with_operation("agent-task", "cook"),
                    || -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput> {
                        panic!("Cook preview must not run resource preflight")
                    },
                ),
                None,
                "{placement:?}"
            );
        }
    }

    #[test]
    fn metadata_extension_show_bypasses_hot_admission_without_lab_inventory() {
        use crate::core::parsed_command_preflight::{
            resolve_parsed_command_preflight, LabReadinessSnapshot, ParsedCommandPolicySnapshot,
            ResourceAdmissionDecision, ResourceAdmissionEvidence, ResourceHeat,
        };

        let cli = Cli::parse_from(["homeboy", "extension", "show", "fixture"]);
        let normalized_args = vec!["homeboy".to_string()];
        let input = resource_policy::parsed_command_preflight_input(&cli, &normalized_args);

        assert_eq!(
            input.resource_admission,
            crate::core::parsed_command_preflight::ResourceAdmissionRequirement::Exempt
        );
        assert_eq!(
            input.lab_route,
            crate::core::parsed_command_preflight::LabRouteIntent::Unsupported
        );

        for state in ["stale", "absent"] {
            let result = resolve_parsed_command_preflight(
                normalized_args.clone(),
                input.clone(),
                ParsedCommandPolicySnapshot {
                    resource_admission_evidence: ResourceAdmissionEvidence::Observed {
                        pressure: ResourceHeat::Hot,
                    },
                    resource_policy: None,
                    lab_readiness: Some(LabReadinessSnapshot {
                        state: state.to_string(),
                        selected_runner_id: None,
                        available_runner_ids: Vec::new(),
                        reasons: vec!["inventory is unavailable".to_string()],
                        remediation_commands: Vec::new(),
                        repair_admitted_runner_ids: Vec::new(),
                    }),
                    selected_runner_id: None,
                    generic_route: generic_route_policy_snapshot(&cli, None),
                    deferred_pressure_refusal: false,
                    runner_admitted: false,
                    auto_local_capacity_fallback: false,
                },
            )
            .expect("metadata inspection must remain admitted locally");

            assert_eq!(
                result.resource_admission,
                ResourceAdmissionDecision::NotRequired
            );
        }
    }

    #[test]
    fn extension_update_is_host_maintenance_when_local_placement_is_denied() {
        use crate::core::parsed_command_preflight::ResourceAdmissionDecision;
        use crate::runner::runners::LabRunnerReadinessState;

        crate::test_support::with_isolated_home(|home| {
            let policy = home.path().join("policy.json");
            std::fs::write(&policy, r#"{"placement":{"local":"denied"}}"#).unwrap();
            let _policy = crate::test_support::EnvVarGuard::set(
                crate::core::placement_policy::HOST_POLICY_PATH_ENV,
                policy.to_str().unwrap(),
            );
            crate::core::server::create(
                r#"{"id":"lab-a","host":"192.0.2.1","user":"user"}"#,
                false,
            )
            .unwrap();
            crate::runner::runners::create(
                r#"{"id":"lab-a","kind":"ssh","server_id":"lab-a"}"#,
                false,
            )
            .unwrap();
            let mut config = crate::core::defaults::load_config();
            config.lab.preferred_runner = Some("lab-a".to_string());
            crate::core::defaults::save_config(&config).unwrap();

            for placement in [&[][..], &["--placement", "local"]] {
                for command in [
                    &["update", "fixture"][..],
                    &["update", "--all"],
                    &["converge"],
                    &["refresh", "https://example.test/extensions.git"],
                ] {
                    let args = argv(&[&["homeboy"], placement, &["extension"], command].concat());
                    let cli = Cli::parse_from(&args);
                    assert!(
                        resource_policy::lab_contract_for_cli(&cli).is_none(),
                        "{args:?}"
                    );
                    enforce_host_placement_policy(&cli).unwrap();
                    let input = resource_policy::parsed_command_preflight_input(&cli, &args);
                    let result = resolve_live_parsed_command_preflight_with(
                        &cli,
                        args,
                        input,
                        |_| panic!("must not probe the configured Lab runner"),
                        |_| panic!("must not reconnect to Lab"),
                    )
                    .unwrap();
                    assert_eq!(
                        result.resource_admission,
                        ResourceAdmissionDecision::NotRequired
                    );
                    assert!(result.selected_runner_id.is_none());
                    assert!(result.generic_route_runner_id.is_none());
                }
            }

            let args = argv(&["homeboy", "review", "test", "fixture"]);
            let cli = Cli::parse_from(&args);
            let input = resource_policy::parsed_command_preflight_input(&cli, &args);
            let error = resolve_live_parsed_command_preflight_with(
                &cli,
                args,
                input,
                |_| Ok(lab_readiness(LabRunnerReadinessState::Stale)),
                |_| panic!("stale inventory must not trigger reconnect"),
            )
            .expect_err("a workload cannot run locally under the denying policy");
            assert_eq!(error.code.as_str(), "placement.local_denied_by_host");
        });
    }

    #[test]
    fn explicit_runner_requests_are_not_host_maintenance() {
        use crate::command_contract::LabWorkspaceModePolicy;

        let source = tempfile::tempdir().unwrap();
        let source = source.path().to_str().unwrap();
        for flags in [&["--runner", "lab-a"][..], &["--placement", "lab"]] {
            for (command, resident) in [
                (&["worktree", "cleanup", "--dry-run"][..], true),
                (&["extension", "update", "fixture"][..], true),
                (&["extension", "update", "--all"][..], true),
                (&["extension", "converge"][..], true),
                (
                    &[
                        "extension",
                        "refresh",
                        "https://example.test/extensions.git",
                    ][..],
                    true,
                ),
                (&["extension", "refresh", source][..], false),
            ] {
                let args = [&["homeboy"], flags, command].concat();
                let cli = Cli::parse_from(&args);
                assert!(!resource_policy::is_host_maintenance(&cli), "{args:?}");
                let contract = resource_policy::lab_contract_for_cli(&cli).unwrap();
                assert_eq!(
                    contract.workspace_mode_policy == LabWorkspaceModePolicy::RunnerResident,
                    resident,
                    "{args:?}"
                );
                if resident && command[0] == "extension" {
                    let error = validate_extension_maintenance_placement(&cli).unwrap_err();
                    assert!(error.message.contains("homeboy runner exec <runner-id> -- homeboy extension refresh <installed-id>"));
                    let waiting =
                        Cli::parse_from([&["homeboy", "--wait"], flags, command].concat());
                    validate_extension_maintenance_placement(&waiting).unwrap();
                } else {
                    validate_extension_maintenance_placement(&cli).unwrap();
                }
            }
        }

        let dev_run = Cli::parse_from([
            "homeboy",
            "extension",
            "dev-run",
            "fixture",
            "--source",
            source,
            "--runner",
            "lab-a",
            "--",
            "true",
        ]);
        assert!(!resource_policy::is_host_maintenance(&dev_run));
        assert!(
            matches!(&dev_run.command, Commands::Extension(args) if args.owns_runner_execution())
        );
        validate_extension_maintenance_placement(&dev_run).unwrap();
    }

    #[test]
    fn local_extension_refresh_completes_without_hot_lab_admission() {
        use crate::core::parsed_command_preflight::{
            resolve_parsed_command_preflight, LabReadinessSnapshot, ParsedCommandPolicySnapshot,
            ResourceAdmissionDecision, ResourceAdmissionEvidence, ResourceHeat,
        };

        crate::test_support::with_isolated_home(|home| {
            let source = home.path().join("portable-extension");
            std::fs::create_dir_all(&source).expect("local extension source");
            std::fs::write(
                source.join("fixture.json"),
                r#"{"name":"fixture extension","version":"1.0.0"}"#,
            )
            .expect("extension manifest");
            let args = vec![
                "homeboy".to_string(),
                "extension".to_string(),
                "refresh".to_string(),
                source.to_string_lossy().to_string(),
                "--id".to_string(),
                "fixture".to_string(),
            ];
            let cli = Cli::parse_from(&args);
            let input = resource_policy::parsed_command_preflight_input(&cli, &args);

            assert_eq!(
                input.resource_admission,
                crate::core::parsed_command_preflight::ResourceAdmissionRequirement::Exempt
            );
            let result = resolve_parsed_command_preflight(
                args.clone(),
                input,
                ParsedCommandPolicySnapshot {
                    resource_admission_evidence: ResourceAdmissionEvidence::Observed {
                        pressure: ResourceHeat::Hot,
                    },
                    resource_policy: None,
                    lab_readiness: Some(LabReadinessSnapshot {
                        state: "stale".to_string(),
                        selected_runner_id: None,
                        available_runner_ids: Vec::new(),
                        reasons: vec!["stale Lab inventory".to_string()],
                        remediation_commands: Vec::new(),
                        repair_admitted_runner_ids: Vec::new(),
                    }),
                    selected_runner_id: None,
                    generic_route: generic_route_policy_snapshot(&cli, None),
                    deferred_pressure_refusal: false,
                    runner_admitted: false,
                    auto_local_capacity_fallback: false,
                },
            )
            .expect("local refresh remains admitted with stale Lab inventory");
            assert_eq!(
                result.resource_admission,
                ResourceAdmissionDecision::NotRequired
            );
            assert_eq!(
                preflight_hot_command_with(
                    &cli,
                    None,
                    &output::CommandIdentity::with_operation("extension", "refresh"),
                    || -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput> {
                        panic!("local refresh must not probe controller resources or Lab")
                    },
                ),
                None
            );

            let Commands::Extension(extension) = cli.command else {
                unreachable!("extension refresh parses as an extension command")
            };
            let (output, exit_code) = crate::commands::extension::run(extension)
                .expect("local extension refresh completes after admission");
            assert_eq!(exit_code, 0);
            let crate::commands::extension::Output::Extension(output) = output else {
                panic!("expected extension output");
            };
            assert!(matches!(
                *output,
                crate::commands::extension::ExtensionOutput::Refresh {
                    extension_id,
                    ..
                } if extension_id == "fixture"
            ));
        });
    }

    #[test]
    fn nonlocal_cook_persists_before_hot_resource_admission() {
        let cli = Cli::parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "implement the fix",
            "--to-worktree",
            "fixture@durable-admission",
            "--verify",
            "true",
        ]);

        assert!(nonlocal_cook_requires_durable_admission(&cli));
        crate::test_support::with_isolated_home(|_| {
            let args = argv(&["homeboy"]);
            assert_eq!(
                preflight_hot_command_with_input(
                    &cli,
                    &args,
                    resource_policy::parsed_command_preflight_input(&cli, &args),
                    None,
                    &output::CommandIdentity::with_operation("agent-task", "cook"),
                    None,
                    || Ok((hot_resources(), 0)),
                    |_| Ok(lab_readiness(
                        crate::runner::runners::LabRunnerReadinessState::Absent
                    )),
                ),
                None,
                "Cook must reach its durable admission lifecycle before resource placement"
            );
        });
    }

    #[test]
    fn unmaterialized_runner_selection_fails_fast_on_an_unready_fleet_with_reason() {
        crate::test_support::with_isolated_home(|_| {
            // A configured SSH runner with no daemon observation. Automatic
            // admission must not name it as an eligible runner; it reports the
            // unready fleet state and a reason instead of stalling on a
            // dispatch that would never be accepted (#14710).
            homeboy::core::server::create(
                r#"{"id":"lab-offline","host":"192.168.86.63","user":"user"}"#,
                false,
            )
            .expect("create server");
            homeboy::runner::runners::create(
                r#"{"id":"lab-offline","kind":"ssh","server_id":"lab-offline"}"#,
                false,
            )
            .expect("create runner");

            match select_unmaterialized_cook_runner(None, &BTreeSet::new()) {
                Ok(selection) => assert!(selection.is_err(), "{selection:?}"),
                Err(error) => {
                    // A hard refresh failure is also a fast rejection: the
                    // runners' own reasons ride with it and no runner id is
                    // offered for dispatch.
                    assert!(
                        error.details["runner_failures"]
                            .as_array()
                            .is_some_and(|failures| !failures.is_empty()),
                        "{error}"
                    );
                }
            }
        });
    }

    #[test]
    fn unmaterialized_resume_bypasses_hot_noninteractive_resource_refusal() {
        crate::test_support::with_isolated_home(|_| {
            let run_id = "hot-unmaterialized-resume";
            crate::agents::agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &test_lifecycle_store(),
                run_id,
                serde_json::json!({
                    "request_ref": "sha256:resume",
                    "placement": { "local_fallback": false },
                }),
                "blocked_runner_unavailable",
                "waiting",
            )
            .expect("admitted");
            let cli = Cli::parse_from(["homeboy", "agent-task", "recover", run_id]);

            assert_eq!(
                preflight_hot_command_with(
                    &cli,
                    None,
                    &output::CommandIdentity::with_operation("agent-task", "recover"),
                    || -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput> {
                        panic!("controller lifecycle resume must bypass resource preflight")
                    },
                ),
                None
            );
            let record = crate::agents::agent_task_lifecycle::exact_record(run_id)
                .expect("controller-owned admission");
            assert_eq!(
                serde_json::to_value(record.unmaterialized_admission()).unwrap()["binding"]
                    ["placement"]["local_fallback"],
                false
            );
        });
    }

    #[test]
    fn full_review_auto_dispatches_to_a_ready_runner_on_a_cool_controller() {
        use crate::core::parsed_command_preflight;
        use crate::runner::runners::{LabRunnerReadiness, LabRunnerReadinessState};
        use homeboy_lab_contract::EffectiveExecutionPlacement;

        crate::test_support::with_isolated_home(|_| {
            let fixture = tempfile::tempdir().unwrap();
            std::fs::write(
                fixture.path().join("homeboy.json"),
                r#"{"id":"review-ready-fixture","scripts":{"test":["./test.sh"]}}"#,
            )
            .unwrap();
            for action in ["test", "lint"] {
                let _scope = parsed_command_preflight::isolate_captured_result_for_test();
                let argv = [
                    "homeboy",
                    "--placement",
                    "auto",
                    "review",
                    action,
                    "--path",
                    fixture.path().to_str().unwrap(),
                ];
                let cli = Cli::parse_from(argv);
                let argv = argv.map(str::to_owned);
                let input = resource_policy::parsed_command_preflight_input(&cli, &argv);
                let mut resources = hot_resources();
                resources.recommendation = crate::commands::resources::ResourceRecommendation::Ok;
                resources.load.recommendation = resources.recommendation;
                assert_eq!(
                    preflight_hot_command_with_input(
                        &cli,
                        &argv,
                        input,
                        None,
                        &output::CommandIdentity::with_operation("review", action),
                        None,
                        || Ok((resources, 0)),
                        |_| Ok(LabRunnerReadiness {
                            state: LabRunnerReadinessState::ConnectedReady,
                            selected_runner_id: Some("ready-lab".into()),
                            available_runner_ids: vec!["ready-lab".into()],
                            reasons: vec![],
                            remediation_commands: vec![],
                        }),
                    ),
                    None
                );
                let result = parsed_command_preflight::captured_result().unwrap();
                assert_eq!(result.placement.selected, EffectiveExecutionPlacement::Lab);
                assert_eq!(result.generic_route_runner_id.as_deref(), Some("ready-lab"));
            }
        });
    }

    #[test]
    fn review_test_missing_capability_fails_before_resource_admission_for_all_placements() {
        crate::test_support::with_isolated_home(|_| {
            let component = tempfile::tempdir().expect("component directory");
            std::fs::write(
                component.path().join("homeboy.json"),
                r#"{"id":"unconfigured-review-test"}"#,
            )
            .expect("write component config");
            let path = component.path().to_str().expect("component path");

            for placement in [
                vec!["--placement", "local"],
                vec!["--placement", "auto"],
                vec!["--placement", "lab"],
                vec!["--runner", "homeboy-lab"],
            ] {
                let mut argv = vec!["homeboy"];
                argv.extend(placement.iter().copied());
                argv.extend(["review", "test", "--path", path]);
                let cli = Cli::parse_from(argv);

                assert_eq!(
                    preflight_hot_command_with(
                        &cli,
                        None,
                        &output::CommandIdentity::with_operation("review", "test"),
                        || -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput> {
                            panic!("capability preflight must run before resource admission")
                        },
                    ),
                    Some(2),
                    "{placement:?}"
                );

                let error = preflight_review_test_capability(&cli)
                    .expect_err("unconfigured review test must fail capability preflight");
                assert!(error.message.contains("No extension provider configured"));
                assert_eq!(
                    error.details["review_capability_preflight"]["effective_component"]["id"],
                    "unconfigured-review-test"
                );
                assert!(
                    error.details["review_capability_preflight"]["effective_component"]
                        ["config_provenance"]
                        .as_str()
                        .expect("config provenance")
                        .contains("homeboy.json")
                );
                assert!(error.hints.iter().any(|hint| hint
                    .message
                    .contains("component set unconfigured-review-test --extension")));
            }
        });
    }

    #[test]
    fn review_test_capability_preflight_only_accepts_eligible_component_scripts() {
        crate::test_support::with_isolated_home(|home| {
            let script_component = tempfile::tempdir().expect("script component directory");
            std::fs::write(
                script_component.path().join("homeboy.json"),
                r#"{"id":"script-review-test","scripts":{"test":["./test.sh"]}}"#,
            )
            .expect("write script component config");
            let script_path = script_component
                .path()
                .to_str()
                .expect("script component path");
            let script_cli = Cli::parse_from(["homeboy", "review", "test", "--path", script_path]);
            preflight_review_test_capability(&script_cli)
                .expect("component-owned test script remains supported");

            for test_mode in [vec!["--skip-lint"], vec!["--", "--testsuite=imports"]] {
                for placement in [
                    vec!["--placement", "local"],
                    vec!["--placement", "auto"],
                    vec!["--placement", "lab"],
                    vec!["--runner", "homeboy-lab"],
                ] {
                    let mut argv = vec!["homeboy"];
                    argv.extend(placement.iter().copied());
                    argv.extend(["review", "test"]);
                    if test_mode.first().copied() != Some("--") {
                        argv.extend(test_mode.iter().copied());
                    }
                    argv.extend(["--path", script_path]);
                    if test_mode.first().copied() == Some("--") {
                        argv.extend(test_mode.iter().copied());
                    }
                    let cli = Cli::parse_from(argv);

                    let result = preflight_review_test_capability(&cli);
                    assert!(
						result.is_err(),
						"modified test mode requires an extension test provider: {test_mode:?}, {placement:?}"
					);
                    let error = result.expect_err("error checked above");
                    assert!(
                        error.message.contains("No extension provider configured"),
                        "{test_mode:?}, {placement:?}: {}",
                        error.message
                    );

                    assert_eq!(
                        preflight_hot_command_with(
                            &cli,
                            None,
                            &output::CommandIdentity::with_operation("review", "test"),
                            || -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput> {
                                panic!("unsupported scripted test mode must fail before resource admission")
                            },
                        ),
                        Some(2),
                        "{test_mode:?}, {placement:?}"
                    );
                }
            }

            let extension_component = tempfile::tempdir().expect("extension component directory");
            std::fs::write(
                extension_component.path().join("homeboy.json"),
                r#"{"id":"extension-review-test","extensions":{"fixture-test":{}}}"#,
            )
            .expect("write extension component config");
            let extension_dir = home.path().join(".config/homeboy/extensions/fixture-test");
            std::fs::create_dir_all(&extension_dir).expect("extension directory");
            std::fs::write(
                extension_dir.join("fixture-test.json"),
                r#"{"name":"fixture-test","version":"1.0.0","test":{"extension_script":"test.sh"}}"#,
            )
            .expect("write extension manifest");
            let extension_path = extension_component
                .path()
                .to_str()
                .expect("extension component path");
            let extension_cli =
                Cli::parse_from(["homeboy", "review", "test", "--path", extension_path]);
            preflight_review_test_capability(&extension_cli)
                .expect("configured extension test support remains valid");
        });
    }

    #[test]
    fn review_test_capability_preflight_preserves_extension_override_diagnostics() {
        crate::test_support::with_isolated_home(|home| {
            let component = tempfile::tempdir().expect("component directory");
            std::fs::write(
                component.path().join("homeboy.json"),
                r#"{"id":"override-review-test","extensions":{"fixture-without-test":{}}}"#,
            )
            .expect("write component config");
            let extension_dir = home
                .path()
                .join(".config/homeboy/extensions/fixture-without-test");
            std::fs::create_dir_all(&extension_dir).expect("extension directory");
            std::fs::write(
                extension_dir.join("fixture-without-test.json"),
                r#"{"name":"fixture-without-test","version":"1.0.0"}"#,
            )
            .expect("write extension manifest");
            let path = component.path().to_str().expect("component path");

            for placement in [
                vec!["--placement", "local"],
                vec!["--placement", "auto"],
                vec!["--placement", "lab"],
                vec!["--runner", "homeboy-lab"],
            ] {
                let mut argv = vec!["homeboy"];
                argv.extend(placement.iter().copied());
                argv.extend([
                    "review",
                    "test",
                    "--path",
                    path,
                    "--extension",
                    "fixture-without-test",
                ]);
                let cli = Cli::parse_from(argv);

                assert_eq!(
                    preflight_hot_command_with(
                        &cli,
                        None,
                        &output::CommandIdentity::with_operation("review", "test"),
                        || -> crate::commands::CmdResult<crate::commands::resources::DoctorOutput> {
                            panic!("invalid extension override must fail before resource admission")
                        },
                    ),
                    Some(2),
                    "{placement:?}"
                );
                let error = preflight_review_test_capability(&cli)
                    .expect_err("override without test support must fail capability preflight");
                assert!(error
                    .message
                    .contains("explicit extension override 'fixture-without-test'"));
                assert!(error.hints.iter().any(|hint| hint
                    .message
                    .contains("Upgrade or refresh the runner extension")));
            }
        });
    }

    #[test]
    fn cook_startup_admission_projects_existing_checkout_before_supervision() {
        crate::test_support::with_isolated_home(|home| {
            let repository = home.path().join("repository");
            let checkout = home.path().join("repository@candidate");
            std::fs::create_dir_all(&repository).unwrap();
            let git = |args: &[&str]| {
                let result = homeboy_test_support::git::GitFixture::new(&repository)
                    .try_execute(args)
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
            };
            git(&["init", "-b", "main"]);
            git(&[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.org",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ]);
            git(&[
                "remote",
                "add",
                "origin",
                "https://github.com/fixture/repository.git",
            ]);
            git(&[
                "worktree",
                "add",
                "-b",
                "candidate",
                checkout.to_str().unwrap(),
            ]);
            std::env::set_var("HOMEBOY_CALLER_CONTEXT", "existing-checkout-caller");
            std::env::remove_var(COOK_STARTUP_LAUNCHER_ID_ENV);
            std::env::remove_var(homeboy::core::daemon::step_job::STEP_JOB_ID_ENV);
            let normalized = vec![
                "homeboy",
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--repo",
                "fixture/repository",
                "--to-worktree",
                checkout.to_str().unwrap(),
                "--run-id",
                "existing-checkout-admission",
                "--prompt",
                "fixture",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
            let cli = Cli::parse_from(&normalized);
            let mut primary_argv = normalized.clone();
            let destination = primary_argv
                .iter()
                .position(|arg| arg == "--to-worktree")
                .unwrap()
                + 1;
            primary_argv[destination] = repository.to_str().unwrap().to_string();
            let primary_cli = Cli::parse_from(&primary_argv);
            // The shared Cook admission validation rejects a primary checkout
            // before startup admission can project it as a caller workspace.
            let Commands::AgentTask(primary) = &primary_cli.command else {
                unreachable!("agent-task command");
            };
            let crate::commands::agent_task::AgentTaskCommand::Cook(primary) = &primary.command
            else {
                unreachable!("Cook command");
            };
            assert!(crate::commands::agent_task::run::validate_cook_admission(
                &mut primary.as_ref().clone(),
                None
            )
            .is_err());
            assert!(
                !homeboy::core::paths::observation_db().unwrap().exists(),
                "unverified checkout must not create a caller owner"
            );
            let admission = CookStartupAdmission::establish(&cli, None)
                .unwrap()
                .expect("durable admission");
            let observation = homeboy::core::observation::ObservationStore::open_readonly_at(
                homeboy::core::paths::observation_db().unwrap(),
            )
            .unwrap();
            let scope = observation
                .active_task_scope("existing-checkout-caller")
                .unwrap();
            assert_eq!(scope["pending_run_ids"], serde_json::json!([]));
            assert_eq!(
                scope["workspaces"][0]["working_directory"],
                serde_json::json!(checkout.canonicalize().unwrap())
            );
            assert_eq!(
                scope["workspaces"][0]["run_ids"][0],
                "existing-checkout-admission"
            );
            let record = admission
                .store
                .read_record_bounded(&admission.cook_id)
                .unwrap();
            assert_eq!(record.cook_progress_phase(), Some("pre_supervisor"));
            assert!(record.provider_handles().is_empty());
            drop(admission);
            assert_eq!(
                observation
                    .active_task_scope("existing-checkout-caller")
                    .unwrap()["workspaces"],
                serde_json::json!([])
            );
            std::env::remove_var("HOMEBOY_CALLER_CONTEXT");
            std::env::remove_var(COOK_STARTUP_LAUNCHER_ID_ENV);
        });
    }

    #[test]
    fn cook_startup_unmaterialized_destination_retains_pending_ownership() {
        crate::test_support::with_isolated_home(|home| {
            std::env::set_var("HOMEBOY_CALLER_CONTEXT", "unmaterialized-checkout-caller");
            std::env::remove_var(COOK_STARTUP_LAUNCHER_ID_ENV);
            std::env::remove_var(homeboy::core::daemon::step_job::STEP_JOB_ID_ENV);
            let destination = home.path().join("repository@unmaterialized");
            let normalized = vec![
                "homeboy",
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--repo",
                "repository",
                "--to-worktree",
                destination.to_str().unwrap(),
                "--run-id",
                "unmaterialized-checkout-admission",
                "--prompt",
                "fixture",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
            let cli = Cli::parse_from(&normalized);
            let admission = CookStartupAdmission::establish(&cli, None)
                .unwrap()
                .unwrap();
            let observation = homeboy::core::observation::ObservationStore::open_readonly_at(
                homeboy::core::paths::observation_db().unwrap(),
            )
            .unwrap();
            let scope = observation
                .active_task_scope("unmaterialized-checkout-caller")
                .unwrap();
            assert_eq!(scope["workspaces"], serde_json::json!([]));
            assert_eq!(
                scope["pending_run_ids"],
                serde_json::json!(["unmaterialized-checkout-admission"])
            );
            assert!(!destination.exists());
            drop(admission);
            std::env::remove_var("HOMEBOY_CALLER_CONTEXT");
            std::env::remove_var(COOK_STARTUP_LAUNCHER_ID_ENV);
        });
    }

    #[test]
    fn terminal_lab_inventory_refreshes_stale_inventory_once_and_reports_the_outcome() {
        use crate::runner::runners::LabRunnerReadinessState as State;
        let timeout = || {
            Err(crate::core::Error::new(
                crate::core::ErrorCode::RemoteCommandTimeout,
                "runner stopped answering",
                serde_json::Value::Null,
            ))
        };

        let (ready, diagnostic) =
            resolve_terminal_lab_inventory(lab_readiness(State::Stale), 100, || {
                Ok((lab_readiness(State::ConnectedReady), 200))
            });
        assert_eq!(ready.state, State::ConnectedReady);
        assert_eq!(ready.selected_runner_id.as_deref(), Some("lab-a"));
        assert!(diagnostic.refresh_attempted);
        assert_eq!(diagnostic.observed_at_ms, 100);
        assert_eq!(diagnostic.source_freshness.as_deref(), Some("stale"));
        assert_eq!(diagnostic.refreshed_at_ms, Some(200));
        assert_eq!(diagnostic.terminal_reason, "ready_after_refresh");

        let (blocked, diagnostic) =
            resolve_terminal_lab_inventory(lab_readiness(State::Stale), 100, || {
                Ok((lab_readiness(State::CapacityBlocked), 200))
            });
        assert_eq!(blocked.state, State::CapacityBlocked);
        assert_eq!(
            diagnostic.refreshed_state.as_deref(),
            Some(homeboy::runner::runners::LabRunnerReadinessState::CapacityBlocked.as_str())
        );
        assert_eq!(diagnostic.terminal_reason, "no_ready_capacity");

        let (timed_out, diagnostic) =
            resolve_terminal_lab_inventory(lab_readiness(State::Stale), 100, timeout);
        assert_eq!(timed_out.state, State::Stale);
        assert!(diagnostic.refresh_attempted);
        assert_eq!(diagnostic.terminal_reason, "refresh_timeout");
        assert_eq!(
            diagnostic.refresh_error_code.as_deref(),
            Some("remote.command_timeout")
        );
        assert!(diagnostic.refresh_error.is_some());

        let (fresh_empty, diagnostic) = resolve_terminal_lab_inventory(
            lab_readiness(State::Absent),
            100,
            || -> crate::core::Result<_> { panic!("fresh inventory must not refresh") },
        );
        assert_eq!(fresh_empty.state, State::Absent);
        assert!(!diagnostic.refresh_attempted);
        assert_eq!(diagnostic.terminal_reason, "no_ready_capacity");
    }

    #[test]
    fn auto_cook_refreshes_stale_disconnected_inventory_then_fails_closed() {
        use crate::core::parsed_command_preflight::ParsedCommandPolicySnapshot;

        let auto = Cli::parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "route after runner refresh",
            "--to-worktree",
            "fixture@stale-disconnected",
            "--verify",
            "true",
        ]);
        let explicit_runner = Cli::parse_from([
            "homeboy",
            "--runner",
            "homeboy-lab",
            "agent-task",
            "cook",
            "--prompt",
            "do not substitute local execution",
            "--to-worktree",
            "fixture@explicit-disconnected",
            "--verify",
            "true",
        ]);
        let mut resources = hot_resources();
        resources.load.one = Some(0.5);
        resources.load.five = Some(0.5);
        resources.load.cpu_count = 2;
        let command = cook_hot_command();

        // Fresh inventory is authoritative, while stale auto placement gets one
        // bounded refresh before the durable placement decision is captured.
        assert!(should_refresh_terminal_lab_inventory(
            &auto,
            command,
            &resources,
            Some(&lab_readiness(
                crate::runner::runners::LabRunnerReadinessState::Stale
            )),
        ));
        for state in [
            crate::runner::runners::LabRunnerReadinessState::ConnectedReady,
            crate::runner::runners::LabRunnerReadinessState::Disconnected,
        ] {
            assert!(!should_refresh_terminal_lab_inventory(
                &auto,
                command,
                &resources,
                Some(&lab_readiness(state)),
            ));
        }
        assert!(!should_refresh_terminal_lab_inventory(
            &explicit_runner,
            command,
            &resources,
            Some(&lab_readiness(
                crate::runner::runners::LabRunnerReadinessState::Stale
            )),
        ));

        let (disconnected, diagnostic) = resolve_terminal_lab_inventory(
            lab_readiness(crate::runner::runners::LabRunnerReadinessState::Stale),
            100,
            || {
                Ok((
                    lab_readiness(crate::runner::runners::LabRunnerReadinessState::Disconnected),
                    200,
                ))
            },
        );
        assert!(diagnostic.refresh_attempted);
        assert_eq!(diagnostic.refreshed_state.as_deref(), Some("disconnected"));
        assert!(disconnected.selected_runner_id.is_none());
        assert!(resource_policy::admits_auto_local_capacity_fallback(
            command,
            &resources,
            Some(&disconnected),
            auto.placement,
        ));

        let context = resource_policy::resource_policy_context_from_evaluation(
            command,
            &resources,
            None,
            false,
            true,
            Some(&disconnected),
            false,
        );
        let input = resource_policy::parsed_command_preflight_input(&auto, &[]);
        let result = crate::core::parsed_command_preflight::resolve_parsed_command_preflight(
            Vec::new(),
            input,
            ParsedCommandPolicySnapshot {
                resource_admission_evidence: resource_policy::resource_admission_evidence(
                    &resources,
                ),
                resource_policy: Some(context),
                lab_readiness: Some(parsed_lab_readiness_snapshot(&auto, &disconnected)),
                selected_runner_id: None,
                generic_route: generic_route_policy_snapshot(&auto, None),
                deferred_pressure_refusal: false,
                runner_admitted: false,
                auto_local_capacity_fallback: true,
            },
        )
        .expect_err("auto Cook never substitutes local for a disconnected Lab");
        assert_eq!(result.code, crate::core::ErrorCode::RunnerLabUnavailable);
        assert_eq!(result.details["readiness_state"], "disconnected");

        let input = resource_policy::parsed_command_preflight_input(&explicit_runner, &[]);
        let error = crate::core::parsed_command_preflight::resolve_parsed_command_preflight(
            Vec::new(),
            input,
            ParsedCommandPolicySnapshot {
                resource_admission_evidence: resource_policy::resource_admission_evidence(
                    &resources,
                ),
                resource_policy: None,
                lab_readiness: Some(parsed_lab_readiness_snapshot(
                    &explicit_runner,
                    &disconnected,
                )),
                selected_runner_id: Some("homeboy-lab".to_string()),
                generic_route: generic_route_policy_snapshot(
                    &explicit_runner,
                    Some("homeboy-lab".to_string()),
                ),
                deferred_pressure_refusal: false,
                runner_admitted: false,
                auto_local_capacity_fallback: false,
            },
        )
        .expect_err("an explicit disconnected runner must fail closed");
        assert_eq!(error.details["field"], "selected_runner_id");
    }

    #[test]
    fn preflight_resource_policy_routes_stale_inventory_to_refreshed_lab_capacity() {
        let resources = hot_resources();
        let (readiness, diagnostic) = resolve_terminal_lab_inventory(
            lab_readiness(crate::runner::runners::LabRunnerReadinessState::Stale),
            100,
            || {
                Ok((
                    lab_readiness(crate::runner::runners::LabRunnerReadinessState::ConnectedReady),
                    200,
                ))
            },
        );

        assert_eq!(diagnostic.terminal_reason, "ready_after_refresh");
        assert!(resource_policy::admits_warm_runner_coordination(
            cook_hot_command(),
            &resources,
            readiness.selected_runner_id.as_deref(),
            Some(&readiness),
        ));

        // This is the exact routing capture boundary used by
        // `preflight_hot_command`: the refreshed selection must survive beyond
        // admission and become the auto-placement input consumed by dispatch.
        resource_policy::reset_captured_context_for_test();
        let warning = resource_policy::evaluate_with_runner_hint(
            cook_hot_command(),
            &resources,
            Some(&readiness),
        );
        resource_policy::capture_context(resource_policy::resource_policy_context_from_evaluation(
            cook_hot_command(),
            &resources,
            warning.as_ref(),
            false,
            false,
            Some(&readiness),
            false,
        ));
        let captured = resource_policy::captured_context().expect("preflight routing capture");
        assert_eq!(
            captured.runner_selection.runner_id.as_deref(),
            Some("lab-a")
        );
        assert_eq!(captured.runner_selection.reason, "default_lab_runner");
        resource_policy::reset_captured_context_for_test();
    }

    #[test]
    fn preflight_resource_policy_keeps_timeout_and_fresh_empty_local_fallback_closed() {
        let resources = hot_resources();
        let (timed_out, timeout_diagnostic) = resolve_terminal_lab_inventory(
            lab_readiness(crate::runner::runners::LabRunnerReadinessState::Stale),
            100,
            || {
                Err(crate::core::Error::new(
                    crate::core::ErrorCode::RemoteCommandTimeout,
                    "runner stopped answering",
                    serde_json::Value::Null,
                ))
            },
        );
        let (fresh_empty, fresh_diagnostic) = resolve_terminal_lab_inventory(
            lab_readiness(crate::runner::runners::LabRunnerReadinessState::Absent),
            300,
            || -> crate::core::Result<_> { panic!("fresh inventory must not refresh") },
        );

        assert_eq!(timeout_diagnostic.terminal_reason, "refresh_timeout");
        assert_eq!(fresh_diagnostic.terminal_reason, "no_ready_capacity");
        for readiness in [&timed_out, &fresh_empty] {
            assert!(!resource_policy::admits_warm_runner_coordination(
                cook_hot_command(),
                &resources,
                readiness.selected_runner_id.as_deref(),
                Some(readiness),
            ));
            assert!(!resource_policy::admits_auto_local_capacity_fallback(
                cook_hot_command(),
                &resources,
                Some(readiness),
                crate::cli_surface::Placement::Auto,
            ));
        }
    }

    #[test]
    fn command_identity_uses_the_resolved_top_level_and_nested_path() {
        let matches = Cli::command_with_scoped_lab_args()
            .try_get_matches_from(["homeboy", "agent-task", "cook", "--to-worktree", "fixture"])
            .expect("parse nested command");
        assert_eq!(
            command_identity_from_matches(&matches),
            output::CommandIdentity::with_operation("agent-task", "cook")
        );

        let matches = Cli::command_with_scoped_lab_args()
            .try_get_matches_from(["homeboy", "runner", "status", "local"])
            .expect("parse another nested command");
        assert_eq!(
            command_identity_from_matches(&matches),
            output::CommandIdentity::with_operation("runner", "status")
        );
    }

    #[test]
    fn every_clap_self_subcommand_uses_canonical_command_identity() {
        let command = Cli::command_with_scoped_lab_args();
        let self_command = command
            .get_subcommands()
            .find(|subcommand| subcommand.get_name() == "self")
            .expect("self command");

        for subcommand in self_command.get_subcommands() {
            let argv: Vec<&str> = match subcommand.get_name() {
                "status" | "identity" | "doctor" | "cleanup-runtime-tmp" => {
                    vec!["homeboy", "self", subcommand.get_name()]
                }
                "service-supervisor-worker" | "postprocess-worker" => vec![
                    "homeboy",
                    "self",
                    subcommand.get_name(),
                    "--request",
                    "request.json",
                ],
                // A topic is intentionally supplied so this covers the direct
                // markdown `self docs <topic>` surface, not only `docs map`.
                "docs" => vec!["homeboy", "self", "docs", "commands/self"],
                name => panic!("self subcommand `{name}` needs an identity fixture"),
            };
            let matches = Cli::command_with_scoped_lab_args()
                .try_get_matches_from(&argv)
                .expect("parse self subcommand");
            assert_eq!(
                command_identity_from_matches(&matches),
                output::CommandIdentity::with_operation("self", subcommand.get_name()),
                "argv: {argv:?}"
            );
        }
    }

    struct EnvGuard {
        name: &'static str,
        previous: Option<String>,
        _guard: MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn remove(name: &'static str) -> Self {
            let guard = env_lock().lock().unwrap_or_else(|err| err.into_inner());
            let previous = std::env::var(name).ok();
            std::env::remove_var(name);
            Self {
                name,
                previous,
                _guard: guard,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(value) = &self.previous {
                std::env::set_var(self.name, value);
            } else {
                std::env::remove_var(self.name);
            }
        }
    }

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn argv(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn write_cli_extension(home: &std::path::Path, id: &str, tool: &str) {
        let extension_dir = home.join(".config/homeboy/extensions").join(id);
        std::fs::create_dir_all(&extension_dir).expect("extension dir");
        std::fs::write(
            extension_dir.join(format!("{id}.json")),
            serde_json::json!({
                "name": "Sample Runtime Extension",
                "version": "0.0.0",
                "cli": {
                    "tool": tool,
                    "display_name": "Sample CLI",
                    "command_template": "{{cliPath}} {{args}}"
                }
            })
            .to_string(),
        )
        .expect("extension manifest");
    }

    #[cfg(unix)]
    fn write_notification_resolver(home: &std::path::Path, sentinel: &std::path::Path) {
        let extension_dir = home.join(".config/homeboy/extensions/resolver-test");
        std::fs::create_dir_all(&extension_dir).expect("resolver extension dir");
        std::fs::write(
            extension_dir.join("resolver-test.json"),
            serde_json::json!({
                "name": "Resolver test",
                "version": "0.0.0",
                "notification_transports": [{
                    "id": "test.completed",
                    "command": homeboy_core::test_support::confirming_transport_command(),
                    "route_resolver": {
                        "command": ["sh", "-c", format!("touch '{}'", sentinel.display())]
                    }
                }]
            })
            .to_string(),
        )
        .expect("resolver extension manifest");
    }

    /// A CLI extension whose `ready_check` leaves a durable trace when it runs.
    ///
    /// "no probe happened" is only provable if the probe would have been
    /// observable, so the sentinel file is the control: a test that asserts the
    /// sentinel is absent is worthless unless another assertion shows the same
    /// fixture creates it under [`ExtensionReadinessMode::Probe`].
    fn write_cli_extension_with_ready_check(
        home: &std::path::Path,
        id: &str,
        tool: &str,
        sentinel: &std::path::Path,
    ) {
        let extension_dir = home.join(".config/homeboy/extensions").join(id);
        std::fs::create_dir_all(&extension_dir).expect("extension dir");
        std::fs::write(
            extension_dir.join(format!("{id}.json")),
            serde_json::json!({
                "name": "Probe Trace Extension",
                "version": "0.0.0",
                "cli": {
                    "tool": tool,
                    "display_name": "Probe CLI",
                    "command_template": "{{cliPath}} {{args}}"
                },
                "executable": {
                    "runtime": {
                        "ready_check": format!("touch '{}'", sentinel.display())
                    }
                }
            })
            .to_string(),
        )
        .expect("extension manifest");
    }

    #[test]
    fn global_output_path_rejects_format_names_but_allows_file_paths() {
        let err = output_runtime::validate_output_file_path("json")
            .expect("format-like path should be rejected");
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("--output json"));
        assert!(output_runtime::validate_output_file_path("./homeboy-output.json").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ambient_notification_discovery_is_gated_to_valid_cook_execution() {
        crate::test_support::with_isolated_home(|home| {
            let sentinel = home.path().join("resolver-invoked");
            write_notification_resolver(home.path(), &sentinel);

            let status = CliRuntime::new().run_from_args(argv(&["homeboy", "project", "status"]));
            assert_eq!(status, std::process::ExitCode::SUCCESS);
            assert!(
                !sentinel.exists(),
                "non-Cook commands must not invoke resolvers"
            );

            let cook = CliRuntime::new().run_from_args(argv(&[
                "homeboy",
                "agent-task",
                "cook",
                "--to-worktree",
                "fixture",
            ]));
            assert_eq!(cook, std::process::ExitCode::from(2));
            assert!(
                !sentinel.exists(),
                "Cook validation failures must precede ambient discovery"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn explicit_notification_transport_is_validated_at_entry() {
        crate::test_support::with_isolated_home(|home| {
            let sentinel = home.path().join("resolver-invoked");
            write_notification_resolver(home.path(), &sentinel);
            for transport in ["unknown", "test.completed"] {
                let exit = CliRuntime::new().run_from_args(argv(&[
                    "homeboy",
                    "--notification-transport",
                    transport,
                    "--notification-route",
                    "opaque",
                    "project",
                    "status",
                ]));
                assert_eq!(
                    exit,
                    if transport == "unknown" {
                        std::process::ExitCode::from(2)
                    } else {
                        std::process::ExitCode::SUCCESS
                    }
                );
                assert!(!sentinel.exists());
            }
        });
    }

    #[test]
    fn cook_preview_reaches_backend_resolution_before_runtime_validation() {
        std::thread::Builder::new()
            .name("cook-preview-runtime-routing".to_string())
            .stack_size(32 * 1024 * 1024)
            .spawn(|| {
                crate::test_support::with_isolated_home(|_| {
                    let (repository, primary) =
                        crate::test_support::shared_committed_git_repo_fixture("primary");
                    let workspace = repository.path().join("task-worktree");
                    crate::test_support::run_git_command(
                        &primary,
                        &["worktree", "add", "--quiet", "-b", "task", workspace.to_str().unwrap()],
                    );
                    let fake = crate::commands::agent_task::fake_pi_test::FakePi::with_probes(
                        "exit 99", "printf 'test model\\n'",
                    );
                    fake.install_catalog_config();
                    let mut config = homeboy::core::defaults::load_config();
                    config.retention.reconstructable_artifact_reserve_bytes = 0;
                    homeboy::core::defaults::save_config(&config).expect("capacity policy");
                    let _capacity = homeboy::core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(repository.path());
                    let preview = CliRuntime::new().run_from_args(argv(&[
                        "homeboy",
                        "agent-task",
                        "cook",
                        "--preview",
                        "--prompt",
                        "Check built-in Pi backend resolution",
                        "--base",
                        "main",
                        "--no-finalize",
                        "--repo",
                        "preview-fixture",
                        "--to-worktree",
                        workspace.to_str().unwrap(),
                        "--backend",
                        "pi",
                    ]));

                    assert_eq!(preview, std::process::ExitCode::SUCCESS);
                });
            })
            .expect("spawn Cook preview runtime-routing test")
            .join()
            .expect("Cook preview runtime-routing test");
    }

    #[test]
    fn runner_exec_rejects_inherited_options_before_runtime_initialization() {
        for option in [
            "--output",
            "--notification-transport",
            "--notification-route",
        ] {
            let exit = CliRuntime::new().run_from_args(vec![
                "homeboy".to_string(),
                "runner".to_string(),
                "exec".to_string(),
                "lab".to_string(),
                "cp".to_string(),
                "source".to_string(),
                "destination".to_string(),
                option.to_string(),
                "value".to_string(),
            ]);

            assert_eq!(exit, std::process::ExitCode::from(2));
        }
    }

    /// Explicit help is rendered before runtime registration, config loading,
    /// or controller consultation. Clap still decides
    /// whether the flag is actually help rather than an option value.
    #[test]
    fn explicit_subcommand_help_uses_the_startup_fast_path() {
        for values in [
            &["homeboy", "project", "status", "--help"][..],
            &["homeboy", "project", "status", "-h"][..],
            &["homeboy", "extension", "list", "--help"][..],
            &["homeboy", "agent-task", "cook", "--help"][..],
        ] {
            assert!(
                matches!(
                    startup_fast_path_output(&CliRuntime::new(), &argv(values)),
                    Some(StartupFastPathOutput::Help(_))
                ),
                "{values:?} should render before runtime initialization"
            );
        }

        assert!(startup_fast_path_output(
            &CliRuntime::new(),
            &argv(&["homeboy", "help", "project", "status"])
        )
        .is_none());
    }

    #[test]
    fn version_fast_path_reports_the_build_version_without_extension_discovery() {
        for flag in ["--version", "-V"] {
            match startup_fast_path_output(&CliRuntime::new(), &argv(&["homeboy", flag])) {
                Some(StartupFastPathOutput::Version(version)) => {
                    assert_eq!(version, upgrade::current_build_version());
                }
                _ => panic!("`homeboy {flag}` should resolve to the version fast path"),
            }
        }
    }

    /// Renders the help the binary actually prints for `argv`, by driving the
    /// real startup entry point. Asserting through `startup_fast_path_output`
    /// (instead of calling `build_augmented_command` directly) is what makes
    /// these tests fail if root help ever regresses to the static command.
    fn root_help_for(argv_values: &[&str]) -> String {
        match startup_fast_path_output(&CliRuntime::new(), &argv(argv_values)) {
            Some(StartupFastPathOutput::Help(help)) => help,
            _ => panic!("{argv_values:?} should resolve to the root-help startup fast path"),
        }
    }

    #[test]
    fn root_help_lists_extension_provided_commands() {
        crate::test_support::with_isolated_home(|home| {
            write_cli_extension(home.path(), "sample-runtime", "sample-cli");

            for flag in ["--help", "-h"] {
                let help = root_help_for(&["homeboy", flag]);

                assert!(
                    help.contains("Extension-provided commands: sample-cli"),
                    "`homeboy {flag}` should advertise extension-provided commands: {help}"
                );
                assert!(
                    help.contains("sample-cli"),
                    "`homeboy {flag}` should list the extension subcommand: {help}"
                );
            }
        });
    }

    #[test]
    fn doctor_uses_the_same_composed_registry_as_root_help() {
        crate::test_support::with_isolated_home(|home| {
            write_cli_extension(home.path(), "sample-runtime", "sample-cli");
            let runtime = CliRuntime::new();
            let registry = runtime.composed_command_registry();

            let help = registry
                .command
                .clone()
                .try_get_matches_from(["homeboy", "--help"])
                .expect_err("root help should terminate Clap parsing")
                .to_string();
            let report = crate::cli_surface::command_surface_doctor_report_from_composed(
                registry.command,
                registry.provenance,
            );

            assert!(report.agrees, "{:?}", report.drift_notes);
            assert!(
                help.contains("sample-cli"),
                "root help omitted extension command: {help}"
            );
            for (command, registry) in [
                ("project", CommandSurfaceRegistry::Core),
                ("sample-cli", CommandSurfaceRegistry::Extension),
            ] {
                assert!(
                    report
                        .command_provenance
                        .iter()
                        .any(|entry| { entry.command == command && entry.registry == registry }),
                    "missing {registry:?} provenance for {command}"
                );
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn root_help_warns_about_broken_extension_links_without_paths() {
        crate::test_support::with_isolated_home(|home| {
            write_cli_extension(home.path(), "sample-runtime", "sample-cli");
            let extensions_dir = home.path().join(".config/homeboy/extensions");
            let link = extensions_dir.join("stale-runtime");
            let target = extensions_dir.join("missing-stale-runtime");
            std::os::unix::fs::symlink(&target, &link).expect("broken extension link");

            let help = root_help_for(&["homeboy", "--help"]);

            assert!(
                help.contains(
                    "Extension health warning: 1 broken extension link(s): stale-runtime"
                ),
                "root help should warn about broken extension links: {help}"
            );
            assert!(help.contains("homeboy extension list"));
            assert!(help.contains("homeboy extension relink stale-runtime <path>"));
            assert!(help.contains("homeboy extension uninstall stale-runtime"));
            assert!(!help.contains(extensions_dir.to_string_lossy().as_ref()));
            assert!(!help.contains("/missing-stale-runtime"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn invalid_dynamic_command_points_to_extension_health_when_links_are_broken() {
        let command = build_augmented_command(&[], &ExtensionCliHealth::default());
        let err = command
            .try_get_matches_from(["homeboy", "sample-cli"])
            .expect_err("sample-cli should not parse without extension command metadata");
        let health = ExtensionCliHealth {
            load_error: None,
            broken_link_ids: vec!["sample-runtime".to_string()],
        };

        let output = try_augment_clap_error(&err, &health).expect("extension health hint");

        assert!(output.contains("extension-provided commands may be unavailable"));
        assert!(output.contains("broken extension link `sample-runtime`"));
        assert!(output.contains("homeboy extension relink sample-runtime <path>"));
        assert!(output.contains("homeboy extension uninstall sample-runtime"));
        assert!(output.contains("homeboy extension list"));
    }

    #[test]
    fn top_level_lab_prefers_generic_runner_guidance_over_component_matching() {
        crate::test_support::with_isolated_home(|home| {
            entity_suggest::reset_entity_suggestion_cache_for_test();
            homeboy::core::component::write_standalone_registration(
                &homeboy::core::component::Component {
                    id: "chat".to_string(),
                    local_path: home.path().display().to_string(),
                    ..Default::default()
                },
            )
            .expect("register component matching lab typo distance");

            let err = build_augmented_command(&[], &ExtensionCliHealth::default())
                .try_get_matches_from(["homeboy", "lab"])
                .expect_err("lab is not a top-level command");
            let output = try_augment_clap_error(&err, &ExtensionCliHealth::default())
                .expect("Lab should have a control-plane hint");

            assert!(output.contains("homeboy runner list"));
            assert!(output.contains("homeboy runner status <runner-id>"));
            assert!(!output.contains("component 'chat'"));
        });
    }

    #[test]
    fn top_level_runner_misspellings_prefer_runner_guidance() {
        for command in ["runer", "runnr"] {
            let err = build_augmented_command(&[], &ExtensionCliHealth::default())
                .try_get_matches_from(["homeboy", command])
                .expect_err("misspelled runner command should not parse");
            let output = try_augment_clap_error(&err, &ExtensionCliHealth::default())
                .expect("runner typo should have a control-plane hint");

            assert!(
                output.contains("homeboy runner list"),
                "{command}: {output}"
            );
            assert!(
                output.contains("homeboy runner status <runner-id>"),
                "{command}: {output}"
            );
        }
    }

    #[test]
    fn runner_jobs_typo_points_to_job_list() {
        let err = build_augmented_command(&[], &ExtensionCliHealth::default())
            .try_get_matches_from(["homeboy", "runner", "jobs"])
            .expect_err("jobs is not a runner subcommand");
        let output = try_augment_clap_error(&err, &ExtensionCliHealth::default())
            .expect("runner jobs should have a replacement hint");
        assert!(output.contains("homeboy runner job list <runner-id>"));

        let err = build_augmented_command(&[], &ExtensionCliHealth::default())
            .try_get_matches_from(["homeboy", "runner", "broker", "jobs"])
            .expect_err("jobs is not a broker subcommand");
        assert!(try_augment_clap_error(&err, &ExtensionCliHealth::default()).is_none());
    }

    #[test]
    fn unrelated_top_level_tokens_still_suggest_matching_components() {
        crate::test_support::with_isolated_home(|home| {
            entity_suggest::reset_entity_suggestion_cache_for_test();
            homeboy::core::component::write_standalone_registration(
                &homeboy::core::component::Component {
                    id: "catalog".to_string(),
                    local_path: home.path().display().to_string(),
                    ..Default::default()
                },
            )
            .expect("register component");

            let err = build_augmented_command(&[], &ExtensionCliHealth::default())
                .try_get_matches_from(["homeboy", "catlog"])
                .expect_err("component typo is not a top-level command");
            let output = try_augment_clap_error(&err, &ExtensionCliHealth::default())
                .expect("component typo should have an entity hint");

            assert!(output.contains("component 'catalog'"));
            assert!(output.contains("homeboy component catalog"));
        });
    }

    #[test]
    fn nested_unrecognized_subcommand_does_not_trigger_entity_matching() {
        crate::test_support::with_isolated_home(|home| {
            entity_suggest::reset_entity_suggestion_cache_for_test();
            // A component whose id exactly matches the unrecognized token.
            // If a nested unrecognized subcommand (e.g. `agent-task auth
            // list`) ran the expensive entity-suggestion scan the way a
            // bare top-level typo does, this registration would produce a
            // "did you mean component 'list'" hint and force full
            // component/project inventory resolution (including per-
            // component git remote detection) just to reject a malformed
            // command line (#13630).
            homeboy::core::component::write_standalone_registration(
                &homeboy::core::component::Component {
                    id: "list".to_string(),
                    local_path: home.path().display().to_string(),
                    ..Default::default()
                },
            )
            .expect("register component");

            let err = Cli::command_with_scoped_lab_args()
                .try_get_matches_from(["homeboy", "agent-task", "auth", "list"])
                .expect_err("`list` is not a valid `agent-task auth` subcommand");

            let output = try_augment_clap_error(&err, &ExtensionCliHealth::default());

            // No augmentation for a nested unrecognized subcommand: the
            // caller falls straight through to clap's own immediate usage
            // error (`err.exit()`) instead of first waiting on a
            // component/project inventory scan.
            assert!(
                output.is_none(),
                "nested unrecognized subcommand must not trigger entity matching, got: {output:?}"
            );
        });
    }

    /// `--help` is the hottest command in the CLI and needs zero readiness
    /// information to render. Discovery on that path must spawn nothing. (#10616)
    #[test]
    fn runtime_discovery_never_spawns_a_ready_check() {
        crate::test_support::with_isolated_home(|home| {
            let sentinel = home.path().join("ready-check-ran");
            write_cli_extension_with_ready_check(
                home.path(),
                "probe-runtime",
                "probe-cli",
                &sentinel,
            );

            let discovery = collect_extension_cli_info_metadata_only();

            assert!(
                !sentinel.exists(),
                "metadata-only discovery must not spawn an extension ready_check"
            );
            // The extension command surface is still fully discovered.
            assert_eq!(discovery.info.len(), 1);
            assert_eq!(discovery.info[0].tool, "probe-cli");

            // Control: the same fixture under Probe *does* run the check, so
            // the assertion above measures a real suppression rather than a
            // ready_check that never worked.
            let _probed = collect_extension_cli_info();
            assert!(
                sentinel.exists(),
                "control: probe mode must actually run the ready_check"
            );
        });
    }

    /// The rendered `--help` surface is a wire protocol: leaseless-recovery
    /// negotiation parses it and a docs gate pins it. Skipping the probe must
    /// therefore change no rendered byte. (#10616)
    #[test]
    fn metadata_only_discovery_renders_identical_help_to_probed_discovery() {
        crate::test_support::with_isolated_home(|home| {
            let sentinel = home.path().join("ready-check-ran");
            write_cli_extension_with_ready_check(
                home.path(),
                "probe-runtime",
                "probe-cli",
                &sentinel,
            );

            let skipped = collect_extension_cli_info_metadata_only();
            let probed = collect_extension_cli_info();

            let skipped_help = build_augmented_command(&skipped.info, &skipped.health)
                .render_long_help()
                .to_string();
            let probed_help = build_augmented_command(&probed.info, &probed.health)
                .render_long_help()
                .to_string();

            assert_eq!(
                skipped_help, probed_help,
                "readiness must not affect the rendered help surface"
            );
            assert!(
                skipped_help.contains("probe-cli"),
                "control: the extension command must appear in help at all"
            );
        });
    }

    /// An extension whose `ready_check` was never run is `unknown`, not `ready`.
    /// Reporting an unmeasured probe as success is the fail-open defect class
    /// tracked in #10685.
    #[test]
    fn unprobed_extension_command_health_is_unknown_rather_than_ready() {
        crate::test_support::with_isolated_home(|home| {
            let sentinel = home.path().join("ready-check-ran");
            write_cli_extension_with_ready_check(
                home.path(),
                "probe-runtime",
                "probe-cli",
                &sentinel,
            );

            let discovery = collect_extension_cli_info_metadata_only();
            let health = &discovery.info[0]
                .descriptor
                .extension
                .as_ref()
                .expect("extension manifest")
                .health;

            assert_eq!(health.status, "unknown");
            assert!(
                !health.ready,
                "an unprobed ready_check must not be reported as ready"
            );
            assert_eq!(health.reason.as_deref(), Some(READY_CHECK_SKIPPED_REASON));
        });
    }

    #[test]
    fn global_runner_for_runs_show_is_preserved_for_guidance_error() {
        let _env = EnvGuard::remove(crate::core::observation::LAB_OFFLOAD_METADATA_ENV);
        let mut cli = Cli::parse_from([
            "homeboy",
            "--runner",
            "homeboy-lab",
            "runs",
            "show",
            "run-123",
        ]);

        normalize_runs_runner_options(
            &mut cli,
            &[
                "homeboy".into(),
                "--runner".into(),
                "homeboy-lab".into(),
                "runs".into(),
                "show".into(),
                "run-123".into(),
            ],
        );

        assert_eq!(cli.runner.as_deref(), Some("homeboy-lab"));
        let err = crate::commands::route::route_after_parse_with_provenance(
            &cli,
            &[
                "homeboy".into(),
                "--runner".into(),
                "homeboy-lab".into(),
                "runs".into(),
                "show".into(),
                "run-123".into(),
            ],
            None,
            None,
            None,
        )
        .expect_err("runs show still rejects global runner");

        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("without --runner"));
    }

    #[test]
    fn wrapper_global_runner_preserves_trailing_output_request() {
        let matches = Cli::command_with_scoped_lab_args()
            .try_get_matches_from([
                "homeboy",
                "--runner",
                "homeboy-lab",
                "agent-task",
                "run-plan",
                "--plan",
                "{}",
                "--output",
                "/tmp/run-plan-result.json",
            ])
            .expect("parse wrapper-style lab offload command");

        assert_eq!(
            matches
                .try_get_one::<std::path::PathBuf>("output")
                .expect("output arg")
                .map(|path| path.to_string_lossy().to_string())
                .as_deref(),
            Some("/tmp/run-plan-result.json")
        );

        let (cli, _) = Cli::from_registered_arg_matches(&matches).expect("typed cli");
        assert_eq!(cli.runner.as_deref(), Some("homeboy-lab"));
    }

    #[test]
    fn json_summary_sets_the_field_without_leaking_into_passthrough() {
        for spelling in ["--json-summary"] {
            let cli = Cli::try_parse_from(["homeboy", "review", "test", "homeboy", spelling])
                .expect("parse review test summary flag");
            let Commands::Review(review) = cli.command else {
                panic!("expected a review command");
            };
            let Some(crate::commands::review::ReviewCommand::Test(args)) = review.command else {
                panic!("expected a review test subcommand");
            };
            assert!(args.json_summary, "{spelling} must set json_summary");
            assert!(
                args.args.is_empty(),
                "{spelling} must not leak into runner passthrough args"
            );
        }
    }

    #[test]
    fn explicit_runner_preserves_lab_routing_for_hot_cook_and_review_commands() {
        let cases: &[(&[&str], &str)] = &[
            (
                &[
                    "homeboy",
                    "--runner",
                    "homeboy-lab",
                    "agent-task",
                    "cook",
                    "--to-worktree",
                    "homeboy@fix-explicit-runner",
                    "--prompt",
                    "fix the issue",
                    "--verify",
                    "true",
                ],
                "agent-task cook/run-plan/retry --run",
            ),
            (
                &[
                    "homeboy",
                    "--runner",
                    "homeboy-lab",
                    "review",
                    "lint",
                    "homeboy",
                ],
                "review lint",
            ),
            (
                &[
                    "homeboy",
                    "--runner",
                    "homeboy-lab",
                    "review",
                    "test",
                    "homeboy",
                ],
                "review test",
            ),
        ];

        for (args, label) in cases {
            let cli = Cli::try_parse_from(*args).expect("parse explicit Lab runner command");
            let hot_command = resource_policy::hot_command(&cli.command)
                .expect("command has a resource policy contract");

            assert_eq!(cli.runner.as_deref(), Some("homeboy-lab"));
            assert!(hot_command.lab_offload_supported);
            assert_eq!(hot_command.label, *label);
        }
    }

    #[test]
    fn worktree_cleanup_routes_only_to_the_runner_the_operator_targets() {
        use crate::core::parsed_command_preflight::resolve_generic_route_runner;

        for mode in ["--dry-run", "--apply"] {
            for (target, routed) in [
                (&["--runner", "homeboy-lab"][..], true),
                (&["--placement", "lab"], true),
                (&[], false),
                (&["--placement", "local"], false),
                (&["--placement", "lab-or-local"], false),
            ] {
                let argv = [&["homeboy"], target, &["worktree", "cleanup", mode]]
                    .concat()
                    .into_iter()
                    .map(str::to_string)
                    .collect::<Vec<_>>();
                let cli = Cli::try_parse_from(&argv).expect("parse cleanup command");
                let hot = resource_policy::hot_command_for_cli(&cli);
                assert_eq!(
                    hot.is_some_and(
                        |hot| hot.lab_offload_supported && required_lab_placement(&cli, hot)
                    ),
                    routed,
                    "{argv:?}"
                );
                // A ready default Lab is offered to every invocation.
                let input = resource_policy::parsed_command_preflight_input(&cli, &argv);
                let snapshot = generic_route_policy_snapshot(&cli, Some("homeboy-lab".to_string()));
                assert_eq!(
                    resolve_generic_route_runner(&input, &snapshot).as_deref(),
                    routed.then_some("homeboy-lab"),
                    "{argv:?}"
                );
            }
        }
    }

    #[test]
    fn scoped_cook_runner_is_preserved_for_pinned_reexecution() {
        let matches = Cli::command_with_scoped_lab_args()
            .try_get_matches_from([
                "homeboy",
                "agent-task",
                "cook",
                "--to-worktree",
                "homeboy@fix-explicit-runner",
                "--prompt",
                "fix the issue",
                "--verify",
                "true",
                "--runner",
                "selected-lab",
            ])
            .expect("scoped cook accepts an explicit runner");
        let (cli, _) = Cli::from_registered_arg_matches(&matches).expect("typed cli");

        assert_eq!(cli.runner.as_deref(), Some("selected-lab"));
        assert_eq!(
            resource_policy_runner_hint(&cli, Some("default-lab")),
            Some("selected-lab")
        );
    }

    /// Resolve `review test --runner <runner>` through the runner-intent entry
    /// point, optionally as a runner-hosted exec on `homeboy-lab`.
    fn resolve_review_test_runner_pin(
        hosted: bool,
        runner: &str,
    ) -> crate::core::Result<homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult>
    {
        let hosted_env = crate::runner::RUNNER_HOSTED_EXEC_ENV;
        let lab_env = crate::core::observation::LAB_OFFLOAD_METADATA_ENV;
        if hosted {
            std::env::set_var(hosted_env, "1");
            std::env::set_var(
                lab_env,
                r#"{"schema":"homeboy/lab-offload-subprocess/v1","runner_id":"homeboy-lab"}"#,
            );
        } else {
            std::env::remove_var(hosted_env);
            std::env::remove_var(lab_env);
        }
        let mut normalized = argv(&[
            "homeboy",
            "review",
            "test",
            "--path",
            "/tmp/fixture",
            "--runner",
            runner,
        ]);
        let mut cli = Cli::parse_from(&normalized);
        let normalized_result = normalize_runner_hosted_pin(&mut cli, &mut normalized);
        std::env::remove_var(hosted_env);
        std::env::remove_var(lab_env);
        normalized_result?;
        let input = resource_policy::parsed_command_preflight_input(&cli, &normalized);
        homeboy::core::parsed_command_preflight::resolve_with_local_execution_policy(
            normalized,
            input,
            homeboy::core::parsed_command_preflight::ParsedCommandPolicySnapshot {
                resource_admission_evidence:
                    homeboy::core::parsed_command_preflight::ResourceAdmissionEvidence::Unavailable,
                resource_policy: None,
                lab_readiness: None,
                selected_runner_id: cli.runner.clone(),
                generic_route: generic_route_policy_snapshot(&cli, cli.runner.clone()),
                deferred_pressure_refusal: false,
                runner_admitted: false,
                auto_local_capacity_fallback: false,
            },
            None,
        )
    }

    #[test]
    fn runner_hosted_pin_of_hosting_runner_resolves_in_place() {
        let _lock = env_lock().lock().unwrap_or_else(|err| err.into_inner());

        let result = resolve_review_test_runner_pin(true, "homeboy-lab")
            .expect("a pin naming the hosting runner executes in place without admission");

        assert_eq!(result.input.runner, RunnerIntent::Default);
        assert_eq!(result.selected_runner_id, None);
        assert!(result.placement.runner.is_none());
        assert!(!result.normalized_args.iter().any(|arg| arg == "--runner"));
    }

    #[test]
    fn runner_hosted_pin_of_other_runner_names_both_runners() {
        let _lock = env_lock().lock().unwrap_or_else(|err| err.into_inner());

        let error = resolve_review_test_runner_pin(true, "other")
            .expect_err("a different runner cannot be pinned from inside a runner");

        assert_eq!(error.details["field"], "runner");
        assert!(error.message.contains("other"), "{}", error.message);
        assert!(error.message.contains("homeboy-lab"), "{}", error.message);
    }

    #[test]
    fn runner_pin_outside_runner_hosted_exec_still_requires_admission() {
        let _lock = env_lock().lock().unwrap_or_else(|err| err.into_inner());

        let error = resolve_review_test_runner_pin(false, "homeboy-lab")
            .expect_err("an unhosted pin still requires readiness evidence");

        assert_eq!(error.details["field"], "selected_runner_id");
    }

    #[test]
    fn provider_readiness_accepts_a_runner_in_both_documented_positions() {
        for argv in [
            vec![
                "homeboy".to_string(),
                "--runner".to_string(),
                "homeboy-lab".to_string(),
                "agent-task".to_string(),
                "providers".to_string(),
                "--backend".to_string(),
                "pi".to_string(),
                "--validate-readiness".to_string(),
            ],
            vec![
                "homeboy".to_string(),
                "agent-task".to_string(),
                "providers".to_string(),
                "--runner".to_string(),
                "homeboy-lab".to_string(),
                "--backend".to_string(),
                "pi".to_string(),
                "--validate-readiness".to_string(),
            ],
        ] {
            let matches = Cli::command_with_scoped_lab_args()
                .try_get_matches_from(&argv)
                .expect("parse provider readiness command");
            let (cli, _) = Cli::from_registered_arg_matches(&matches).expect("typed cli");

            assert_eq!(cli.runner.as_deref(), Some("homeboy-lab"));
            assert_eq!(resource_policy_runner_hint(&cli, None), Some("homeboy-lab"));
            let input = resource_policy::parsed_command_preflight_input(&cli, &argv);
            let route = generic_route_policy_snapshot(&cli, Some("homeboy-lab".to_string()));
            assert!(route.command_supports_lab);
            assert_eq!(
                input.runner,
                RunnerIntent::Explicit("homeboy-lab".to_string())
            );
            assert_eq!(
                homeboy::core::parsed_command_preflight::resolve_generic_route_runner(
                    &input, &route
                ),
                Some("homeboy-lab".to_string())
            );
        }
    }

    #[test]
    fn local_provider_readiness_stays_controller_owned_without_runner_pin() {
        for (args, expected) in [
            (
                vec!["homeboy", "--placement", "local", "agent-task", "providers"],
                homeboy::core::parsed_command_preflight::ControllerExecution::ControllerOnly,
            ),
            (
                vec![
                    "homeboy",
                    "--placement",
                    "lab-or-local",
                    "agent-task",
                    "providers",
                ],
                homeboy::core::parsed_command_preflight::ControllerExecution::ControllerOnly,
            ),
            (
                vec!["homeboy", "--placement", "lab", "agent-task", "providers"],
                homeboy::core::parsed_command_preflight::ControllerExecution::Ordinary,
            ),
        ] {
            let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
            let cli = Cli::parse_from(args.clone());
            let input = resource_policy::parsed_command_preflight_input(&cli, &args);

            assert_eq!(input.controller_execution, expected);
        }
    }

    #[test]
    fn managed_runner_context_clears_before_production_run_command() {
        // Other runtime tests clear process-wide placement markers. Keep this
        // provenance assertion in its own process rather than racing them.
        let name = homeboy::core::test_support::harness_test_name(
            module_path!(),
            "managed_runner_context_clears_before_production_run_command_child",
        );
        let output = homeboy::core::test_support::run_child_test(
            std::process::Command::new(std::env::current_exe().expect("test executable"))
                .arg("--exact")
                .arg(&name)
                .arg("--ignored"),
            &name,
        );
        assert!(
            output.status.success(),
            "runner context assertion: {output:?}"
        );
    }

    #[test]
    #[ignore = "process-wide placement markers; invoked by parent test"]
    fn managed_runner_context_clears_before_production_run_command_child() {
        let _lock = env_lock().lock().unwrap_or_else(|err| err.into_inner());
        let previous = [
            crate::runner::RUNNER_HOSTED_EXEC_ENV,
            crate::runner::RUNNER_PLACEMENT_RESOLVED_ENV,
            crate::runner::RUNNER_ID_ENV,
            homeboy::core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV,
        ]
        .map(|name| (name, std::env::var(name).ok()));
        std::env::set_var(crate::runner::RUNNER_HOSTED_EXEC_ENV, "1");
        std::env::set_var(crate::runner::RUNNER_PLACEMENT_RESOLVED_ENV, "1");
        std::env::set_var(crate::runner::RUNNER_ID_ENV, "homeboy-lab");
        std::env::set_var(
            homeboy::core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV,
            "homeboy-lab",
        );

        *marker_context_before_run_command()
            .lock()
            .expect("marker test state") = None;
        let runtime = CliRuntime::new();
        let exit = runtime.run_from_args(argv(&["homeboy", "project", "status"]));

        assert_eq!(exit, std::process::ExitCode::SUCCESS);
        assert_eq!(
            *marker_context_before_run_command()
                .lock()
                .expect("marker test state"),
            Some(false),
            "run_command must not inherit managed placement markers"
        );
        assert!(!resource_policy::is_managed_runner_placement_context());
        assert_eq!(
            std::env::var_os(homeboy::core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV),
            Some("homeboy-lab".into()),
            "runner execution provenance survives without exposing controller transport intent"
        );

        for (name, value) in previous {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn exact_internal_adapters_emit_the_shared_command_envelope() {
        // The child owns a closed stdin, so `promotion-provider` reads an empty
        // request instead of the parent harness stream.
        let name = homeboy::core::test_support::harness_test_name(
            module_path!(),
            "exact_internal_adapters_emit_the_shared_command_envelope_child",
        );
        let output = homeboy::core::test_support::run_child_test(
            std::process::Command::new(std::env::current_exe().expect("test executable"))
                .arg("--exact")
                .arg(&name)
                .arg("--ignored"),
            &name,
        );
        assert!(output.status.success(), "adapter envelope: {output:?}");
    }

    #[test]
    #[ignore = "reads process stdin; invoked by parent test"]
    fn exact_internal_adapters_emit_the_shared_command_envelope_child() {
        crate::test_support::with_isolated_home(|home| {
            for (operation, args) in [
                (
                    "promotion-provider",
                    vec!["--workspace", "missing-workspace"],
                ),
                (
                    "execution-step",
                    vec!["--intent-id", "agent-task-exec:missing:1:0"],
                ),
            ] {
                let path = home.path().join(format!("{operation}.json"));
                let mut command = vec![
                    "homeboy",
                    "--output",
                    path.to_str().unwrap(),
                    "agent-task",
                    operation,
                ];
                command.extend(args);
                let exit = CliRuntime::new().run_from_args(argv(&command));

                let envelope: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                let exit_code = envelope["exit_code"].as_i64().unwrap();
                assert_ne!(exit_code, 0, "{operation}: {envelope}");
                assert_eq!(
                    exit,
                    std::process::ExitCode::from(exit_code as u8),
                    "{operation}"
                );
                assert_eq!(envelope["success"], false, "{operation}: {envelope}");
                assert_eq!(envelope["command"], "agent-task", "{operation}: {envelope}");
                assert_eq!(envelope["operation"], operation, "{operation}: {envelope}");
            }
        });
    }
}
