use super::*;
use crate as runner;
use crate::Runner;
use crate::RunnerExecOptions;
use crate::RunnerStatusReport;
use crate::{RunnerBinaryConvergence, RunnerBinaryConvergenceStatus};
use homeboy_core::Result;
use homeboy_product_identity::BuildIdentity;
use homeboy_runner_contract::RunnerKind;
use homeboy_upgrade::upgrade::ExtensionUpgradeEntry;
use homeboy_upgrade::upgrade::RunnerUpgradeEntry;

pub fn preflight_configured_runners_for_upgrade(
    runner_targets: &[String],
    candidate_version: &str,
) -> Result<Vec<RunnerUpgradeEntry>> {
    let runners = runner_upgrade_targets(runner_targets)?;
    let mut failures = Vec::new();
    for runner in &runners {
        if runner.kind != RunnerKind::Ssh {
            continue;
        }

        let Some(homeboy_path) = configured_binary_pin(runner) else {
            continue;
        };
        // A runner already executing the candidate can read its own manifests.
        // Do not wait on a separate extension inventory before promotion.
        if runner_binary_is_current(runner, homeboy_path, candidate_version) {
            continue;
        }
        if let Some(detail) = runner_manifest_preflight(runner, homeboy_path, candidate_version) {
            failures.push(runner_upgrade_failure_entry(
                &runner.id,
                homeboy_path.to_string(),
                None,
                1,
                detail,
            ));
        }
    }

    Ok(failures)
}

pub(super) fn runner_binary_is_current(runner: &Runner, homeboy_path: &str, target: &str) -> bool {
    crate::connection::probe_runner_binary_version(runner, homeboy_path)
        .ok()
        .flatten()
        .as_deref()
        .and_then(parse_cli_version_output)
        .as_deref()
        == Some(target.trim_start_matches('v'))
}

/// Query only the runner's manifest summary. This admission does not install,
/// refresh, or materialize extensions; those operations remain after promotion.
fn runner_manifest_preflight(
    runner: &Runner,
    homeboy_path: &str,
    candidate_version: &str,
) -> Option<String> {
    runner_manifest_preflight_with_executor(
        runner,
        homeboy_path,
        candidate_version,
        &mut exec_upgrade_command,
    )
}

fn runner_manifest_preflight_with_executor(
    runner: &Runner,
    homeboy_path: &str,
    candidate_version: &str,
    exec: &mut impl FnMut(&str, RunnerExecOptions) -> Result<(runner::RunnerExecOutput, i32)>,
) -> Option<String> {
    let inventory_command = crate::execution::runner_extension_inventory_command(homeboy_path);
    let inventory_options = RunnerExecOptions::raw_command(inventory_command);
    let (inventory_output, inventory_exit_code) = match exec(&runner.id, inventory_options) {
        Ok(result) => result,
        Err(error) => {
            return Some(format!(
                "runner manifest preflight could not query installed extension inventory: {}",
                error.message
            ));
        }
    };
    if inventory_exit_code != 0 {
        return Some(format!(
            "runner manifest preflight could not query installed extension inventory; recover with: {homeboy_path} extension list"
        ));
    }
    let inventory = match runner_extension_inventory(&inventory_output.stdout) {
        Ok(inventory) => inventory,
        Err(detail) => return Some(detail),
    };
    for extension_id in inventory.candidate_owned {
        homeboy_core::log_status!(
            "upgrade",
            "  {} extension `{}` compatibility deferred to selected candidate",
            runner.id,
            extension_id
        );
    }

    for (extension_id, requires_homeboy) in inventory.readable {
        let Some(requires_homeboy) = requires_homeboy else {
            continue;
        };
        match homeboy_extension_contract::evaluate_core_compatibility_for_version(
            Some(&requires_homeboy),
            None,
            candidate_version,
        ) {
            Ok(report) if report.status != "incompatible" => {}
            Ok(_) => return Some(format!("runner extension `{extension_id}` requires homeboy {requires_homeboy}, incompatible with selected controller {candidate_version}; recover with: {homeboy_path} extension update {extension_id}")),
            Err(error) => return Some(format!("runner extension `{extension_id}` has invalid homeboy compatibility declaration: {}; recover with: {homeboy_path} extension show {extension_id}", error.message)),
        }
    }
    None
}

fn exec_upgrade_command(
    runner_id: &str,
    options: RunnerExecOptions,
) -> Result<(runner::RunnerExecOutput, i32)> {
    let runner = runner::load(runner_id)?;
    if runner.kind == RunnerKind::Ssh {
        let timeout = options
            .diagnostic_ssh_timeout
            .unwrap_or(crate::homeboy_refresh::SSH_REFRESH_TIMEOUT);
        crate::execution::exec_runner_maintenance(&runner, options, timeout)
    } else {
        runner::exec(runner_id, options)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RunnerExtensionInventory {
    /// Readable extensions with their declared `requires.homeboy`, if any.
    readable: Vec<(String, Option<String>)>,
    candidate_owned: Vec<String>,
}

/// Interpret the runner inventory for manifest admission: candidate-owned
/// schema errors are deferred, every other entry must be readable and declare
/// its core compatibility.
fn runner_extension_inventory(
    stdout: &str,
) -> std::result::Result<RunnerExtensionInventory, String> {
    use crate::execution::{
        RunnerExtensionInventoryCompatibility as Compatibility,
        RunnerExtensionInventoryManifest as Manifest,
    };

    let mut inventory = RunnerExtensionInventory {
        readable: Vec::new(),
        candidate_owned: Vec::new(),
    };
    for entry in crate::execution::parse_runner_extension_inventory(stdout)? {
        let id = entry.id;
        match entry.manifest {
            // The selected runner refresh installs the binary and
            // synchronizes extensions only after the new binary is active. A
            // schema the legacy binary cannot deserialize therefore belongs to
            // candidate validation; requiring the legacy reader here creates a
            // permanent bootstrap cycle. Other invalid-manifest categories stay
            // fail-closed because a new binary cannot make malformed or missing
            // input trustworthy.
            Manifest::Invalid { error, .. } if error == "manifest_deserialize_incompatible" => {
                inventory.candidate_owned.push(id);
            }
            Manifest::Invalid { error, diagnostic } => {
                let diagnostic = diagnostic
                    .map(|diagnostic| format!(": {diagnostic}"))
                    .unwrap_or_default();
                return Err(format!(
                    "runner extension `{id}` manifest is invalid ({error}){diagnostic}"
                ));
            }
            Manifest::Readable { core_compatibility } => {
                let requires_homeboy = match core_compatibility {
                    Compatibility::Omitted => {
                        return Err(format!(
                            "runner extension `{id}` inventory omitted core_compatibility"
                        ))
                    }
                    Compatibility::Malformed => {
                        return Err(format!(
                            "runner extension `{id}` compatibility requirement was not a string"
                        ))
                    }
                    Compatibility::Undeclared => None,
                    Compatibility::RequiresHomeboy(requirement) => Some(requirement),
                };
                inventory.readable.push((id, requires_homeboy));
            }
        }
    }
    Ok(inventory)
}

#[cfg(test)]
mod manifest_preflight_tests {
    use super::*;
    use crate::{RunnerExecOutput, RunnerTransport};
    use homeboy_core::server::RunnerSettings;
    use std::collections::HashMap;

    fn ssh_runner() -> Runner {
        Runner {
            id: "lab-a".to_string(),
            kind: RunnerKind::Ssh,
            server_id: Some("lab-a-server".to_string()),
            workspace_root: Some("/home/user/workspace".to_string()),
            settings: RunnerSettings::default(),
            env: HashMap::new(),
            secret_env: HashMap::new(),
            resources: HashMap::new(),
            policy: Default::default(),
        }
    }

    fn successful_output(
        runner_id: &str,
        command: Vec<String>,
        stdout: &str,
    ) -> (RunnerExecOutput, i32) {
        (
            RunnerExecOutput {
                variant: "exec",
                command: "runner.exec",
                runner_id: runner_id.to_string(),
                dry_run: false,
                mode: RunnerTransport::DiagnosticSsh,
                argv: command,
                remote_cwd: "/home/user/workspace".to_string(),
                exit_code: 0,
                stdout: stdout.to_string(),
                stderr: String::new(),
                source_snapshot: None,
                job: None,
                runner_job: None,
                job_id: None,
                job_events: None,
                mirror_run_id: None,
                patch: None,
                mutation_artifacts: None,
                artifacts: Vec::new(),
                promoted_outputs: Vec::new(),
                structured_summaries: Vec::new(),
                metrics: None,
                capture: None,
                execution_record: None,
                runner_result: None,
                handoff: None,
                diagnostics: None,
            },
            0,
        )
    }

    #[test]
    fn reads_runner_manifest_compatibility_from_the_extension_inventory() {
        let stdout = r#"{"success":true,"data":{"entities":[{"id":"rust","core_compatibility":{"requires_homeboy":">=2.0.0, <3.0.0"}},{"id":"example","core_compatibility":{"status":"undeclared"}}]}}"#;
        assert_eq!(
            runner_extension_inventory(stdout)
                .expect("valid inventory")
                .readable,
            vec![
                ("rust".to_string(), Some(">=2.0.0, <3.0.0".to_string())),
                ("example".to_string(), None),
            ]
        );
        let missing = r#"{"success":true,"data":{"entities":[{"id":"rust"}]}}"#;
        assert!(runner_extension_inventory(missing)
            .expect_err("an entry without core_compatibility fails closed")
            .contains("omitted core_compatibility"));
    }

    #[test]
    fn controller_only_extension_absent_from_runner_inventory_is_not_queried() {
        let runner = ssh_runner();
        let mut call_count = 0;
        let mut exec = |runner_id: &str, options: RunnerExecOptions| {
            call_count += 1;
            assert_eq!(runner_id, "lab-a");
            assert_eq!(options.command, ["homeboy", "extension", "list"]);
            assert!(!options.read_only_artifact_access);
            Ok(successful_output(
                runner_id,
                options.command,
                r#"{"success":true,"data":{"entities":[]}}"#,
            ))
        };

        assert!(
            runner_manifest_preflight_with_executor(&runner, "homeboy", "2.1.0", &mut exec,)
                .is_none()
        );
        assert_eq!(call_count, 1, "one inventory query answers the preflight");
    }

    #[test]
    fn invalid_runner_inventory_manifest_fails_closed() {
        let runner = ssh_runner();
        let mut exec = |runner_id: &str, options: RunnerExecOptions| {
            Ok(successful_output(
                runner_id,
                options.command,
                r#"{"success":true,"data":{"entities":[{"id":"broken","error":"manifest_invalid","diagnostic":"invalid requires.homeboy"}]}}"#,
            ))
        };

        let rejection =
            runner_manifest_preflight_with_executor(&runner, "homeboy", "2.1.0", &mut exec)
                .expect("invalid installed manifest blocks promotion");
        assert!(rejection.contains("runner extension `broken` manifest is invalid"));
        assert!(rejection.contains("invalid requires.homeboy"));
    }

    #[test]
    fn legacy_incompatible_manifest_is_deferred_to_the_selected_candidate() {
        let runner = ssh_runner();
        let mut call_count = 0;
        let mut exec = |runner_id: &str, options: RunnerExecOptions| {
            let stdout = match call_count {
                0 => {
                    assert_eq!(options.command, ["homeboy", "extension", "list"]);
                    r#"{"success":true,"data":{"entities":[{"id":"sample","error":"manifest_deserialize_incompatible","diagnostic":"The extension manifest does not match the supported schema."},{"id":"rust","core_compatibility":{"requires_homeboy":">=2.0.0"}}]}}"#
                }
                _ => {
                    panic!("legacy-incompatible extension must not be queried by the legacy binary")
                }
            };
            call_count += 1;
            Ok(successful_output(runner_id, options.command, stdout))
        };

        assert!(
            runner_manifest_preflight_with_executor(&runner, "homeboy", "2.1.0", &mut exec)
                .is_none(),
            "the selected candidate owns compatibility for an unreadable legacy schema"
        );
        assert_eq!(call_count, 1);
    }

    #[test]
    fn changed_runner_manifest_is_rejected_by_revalidation_without_source_sync() {
        let runner = ssh_runner();
        let inventories = [
            r#"{"success":true,"data":{"entities":[{"id":"rust","core_compatibility":{"requires_homeboy":">=2.0.0"}}]}}"#,
            r#"{"success":true,"data":{"entities":[{"id":"rust","core_compatibility":{"requires_homeboy":">=3.0.0"}}]}}"#,
        ];
        let mut call_count = 0;
        let mut exec = |runner_id: &str, options: RunnerExecOptions| {
            assert_eq!(runner_id, "lab-a");
            assert_eq!(options.command, ["homeboy", "extension", "list"]);
            let stdout = inventories[call_count];
            assert!(!options.read_only_artifact_access);
            call_count += 1;
            Ok(successful_output(runner_id, options.command, stdout))
        };

        assert!(
            runner_manifest_preflight_with_executor(&runner, "homeboy", "2.1.0", &mut exec,)
                .is_none()
        );
        let rejection =
            runner_manifest_preflight_with_executor(&runner, "homeboy", "2.1.0", &mut exec)
                .expect("an incompatible runner extension blocks promotion on revalidation");
        assert!(rejection.contains("incompatible with selected controller 2.1.0"));
        assert_eq!(call_count, 2);
    }
}

pub fn upgrade_configured_runners(
    expected_controller_identity: Option<&str>,
    runner_targets: &[String],
    extension_updates: &[ExtensionUpgradeEntry],
    refresh_release_extensions: bool,
    promotion_lease: Option<&homeboy_core::runtime_promotion::RuntimePromotionLease>,
) -> Result<(Vec<RunnerUpgradeEntry>, Vec<RunnerUpgradeEntry>)> {
    let runners = if runner_targets.is_empty() {
        implicit_runner_upgrade_targets()?
    } else {
        runner_upgrade_targets(runner_targets)?
    };
    if runners.is_empty() {
        return Ok((vec![], vec![]));
    }

    homeboy_core::log_status!(
        "upgrade",
        "Updating {} configured runner(s)...",
        runners.len()
    );
    // The installed controller identity, not this (possibly pre-upgrade)
    // process's own build, is what configured runners converge to — and what
    // their compatibility is judged against, or a runner that converged to the
    // installed controller reads as skewed from the old one (#15552).
    let upgrade = || {
        let run = || {
            let (updated, skipped) = upgrade_runners(
                &runners,
                extension_updates,
                refresh_release_extensions,
                exec_upgrade_command,
                runner::status,
                expected_controller_identity,
            );
            // A runner is converged only when its runner-service units
            // run the converged binary too (#15733).
            let converged = converge_service_binaries_for_entries(&runners, updated, skipped);
            progress::finish();
            converged
        };
        Ok(crate::controller_identity::with_converging_controller(
            expected_controller_identity,
            run,
        ))
    };
    match promotion_lease {
        Some(lease) => lease.with_local_targets(
            &runners
                .iter()
                .map(|runner| runner.id.clone())
                .collect::<Vec<_>>(),
            upgrade,
        ),
        None => upgrade(),
    }
}

pub(super) fn implicit_runner_upgrade_targets() -> Result<Vec<Runner>> {
    Ok(runner::list()?
        .into_iter()
        .filter(|runner| configured_binary_pin(runner).is_some())
        .filter(|runner| match runner.kind {
            RunnerKind::Local => true,
            RunnerKind::Ssh => crate::connection::persisted_status(&runner.id)
                .is_ok_and(|status| status.is_connected()),
        })
        .collect())
}

pub(crate) fn runner_upgrade_targets(runner_targets: &[String]) -> Result<Vec<Runner>> {
    runner_targets
        .iter()
        .map(|runner_id| runner::load(runner_id))
        .collect()
}

pub(crate) fn upgrade_runners(
    runners: &[Runner],
    extension_updates: &[ExtensionUpgradeEntry],
    refresh_release_extensions: bool,
    mut exec: impl FnMut(&str, RunnerExecOptions) -> Result<(runner::RunnerExecOutput, i32)>,
    status: impl Fn(&str) -> Result<RunnerStatusReport>,
    expected_controller_identity: Option<&str>,
) -> (Vec<RunnerUpgradeEntry>, Vec<RunnerUpgradeEntry>) {
    let target = runner_upgrade_target(expected_controller_identity);
    let mut updated = Vec::new();
    let mut skipped = Vec::new();
    let deadline = std::time::Instant::now() + RUNNER_EXTENSION_SYNC_BUDGET;
    let mut exec = within_deadline(deadline, &mut exec);

    for runner in runners {
        let Some(pin) = configured_binary_pin(runner) else {
            continue;
        };
        if runner.kind == RunnerKind::Local {
            match converge_local_runner_binary(runner, pin, &target) {
                Ok(Some(entry)) => updated.push(entry),
                Ok(None) => (),
                Err(error) => homeboy_core::log_status!(
                    "upgrade",
                    "  {} local binary convergence skipped: {}",
                    runner.id,
                    error.message
                ),
            }
            continue;
        }
        let entry = upgrade_runner_with_executor(
            runner,
            extension_updates,
            refresh_release_extensions,
            &target,
            &mut exec,
            &status,
            &mut converge_configured_runner_binary,
        );
        if entry.success {
            updated.push(entry);
        } else {
            skipped.push(entry);
        }
    }

    (updated, skipped)
}

pub(super) fn configured_binary_pin(runner: &Runner) -> Option<&str> {
    runner
        .settings
        .homeboy_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
}

/// Repoint a persisted local pin without touching the old binary or a daemon.
/// A discovered host-daemon pin belongs to its live lease, not runner config;
/// the controller's resident-daemon convergence owns that executable.
fn converge_local_runner_binary(
    runner: &Runner,
    pin: &str,
    target: &BuildIdentity,
) -> Result<Option<RunnerUpgradeEntry>> {
    use homeboy_core::{config, paths::PathRoots};
    let roots = PathRoots::from_environment()?;
    if !config::exists_in_root::<Runner>(roots.config(), &runner.id) {
        return Ok(None);
    }
    let Some(binary) = homeboy_upgrade::upgrade::verified_controller_binary(target)? else {
        homeboy_core::log_status!(
            "upgrade",
            "  {} local binary convergence skipped: could not locate {} on disk",
            runner.id,
            target.display
        );
        return Ok(None);
    };
    let homeboy_path = binary.into_os_string().into_string().map_err(|_| {
        homeboy_core::Error::internal_unexpected("controller executable path is not UTF-8")
    })?;
    let upgraded = pin != homeboy_path;
    if upgraded {
        config::merge_from_json_in_root::<Runner>(
            roots.config(),
            Some(&runner.id),
            &serde_json::json!({"homeboy_path": homeboy_path}).to_string(),
            &[],
        )?;
    }
    Ok(Some(RunnerUpgradeEntry {
        runner_id: runner.id.clone(),
        homeboy_path,
        success: true,
        upgraded,
        previous_version: None,
        new_version: Some(target.version.trim_start_matches('v').to_string()),
        bare_homeboy_version: None,
        path_drift: None,
        recovery_commands: Vec::new(),
        extensions_synced: Vec::new(),
        extensions_skipped: Vec::new(),
        extensions_failed: Vec::new(),
        stale_daemon: None,
        daemon_previous_version: None,
        daemon_new_version: None,
        service_binaries: Vec::new(),
        path_binaries: Vec::new(),
        readopted_jobs: 0,
        exit_code: 0,
        detail: format!("local runner pin selects {}", target.display),
    }))
}

/// The controller release configured runners converge to: the controller
/// this upgrade installed when its identity is known, else this process's
/// build.
///
/// `homeboy upgrade` runs its runner phase in the pre-upgrade process, so
/// this process's own build is the version being replaced (#15552, #16845).
pub(crate) fn runner_upgrade_target(expected_controller_identity: Option<&str>) -> BuildIdentity {
    expected_controller_identity
        .and_then(homeboy_core::build_identity::parse)
        .unwrap_or_else(homeboy_product_identity::build_identity)
}

/// The runner-binary step's outcome and the binary configured after it.
pub(crate) struct RunnerBinaryStep {
    pub(crate) convergence: RunnerBinaryConvergence,
    pub(crate) homeboy_path: String,
}

/// Production runner-binary step: the same convergence `runner connect`
/// runs, aimed at `target`, then the binary the runner is configured with
/// afterwards (an install repoints it at the new release slot).
fn converge_configured_runner_binary(runner: &Runner, target: &BuildIdentity) -> RunnerBinaryStep {
    let convergence =
        crate::connection::binary_convergence::converge_ssh_runner_binary(runner, target);
    let homeboy_path = runner::load(&runner.id)
        .map(|runner| configured_homeboy_path(&runner))
        .unwrap_or_else(|_| configured_homeboy_path(runner));
    RunnerBinaryStep {
        convergence,
        homeboy_path,
    }
}

fn configured_homeboy_path(runner: &Runner) -> String {
    runner
        .settings
        .homeboy_path
        .clone()
        .unwrap_or_else(|| "homeboy".to_string())
}

/// Upgrade one runner: converge its binary on `target`, sync extensions if the
/// binary changed, and report any remaining daemon drift. Service-unit
/// binaries are checked afterwards by [`converge_service_binaries_for_entries`].
pub fn upgrade_runner_with_executor(
    runner: &Runner,
    extension_updates: &[ExtensionUpgradeEntry],
    refresh_release_extensions: bool,
    target: &BuildIdentity,
    exec: &mut impl FnMut(&str, RunnerExecOptions) -> Result<(runner::RunnerExecOutput, i32)>,
    status: &impl Fn(&str) -> Result<RunnerStatusReport>,
    converge: &mut impl FnMut(&Runner, &BuildIdentity) -> RunnerBinaryStep,
) -> RunnerUpgradeEntry {
    progress::begin_step(&runner.id, progress::ConvergenceStep::Binary);
    let RunnerBinaryStep {
        mut convergence,
        homeboy_path,
    } = converge(runner, target);
    let path_binaries = std::mem::take(&mut convergence.path_binaries);
    let previous_version = convergence
        .from
        .as_deref()
        .and_then(parse_cli_version_output);
    let target_identity = convergence
        .to
        .clone()
        .unwrap_or_else(|| target.display.clone());
    let reason = convergence.detail.clone().unwrap_or_default();
    let not_converged = |exit_code: i32, detail: String, recovery_commands: Vec<String>| {
        let mut entry = runner_upgrade_failure_entry(
            &runner.id,
            homeboy_path.clone(),
            previous_version.clone(),
            exit_code,
            detail,
        );
        entry.recovery_commands = recovery_commands;
        entry
    };
    let upgraded = match convergence.status {
        RunnerBinaryConvergenceStatus::Converged => true,
        RunnerBinaryConvergenceStatus::AlreadyCurrent => false,
        RunnerBinaryConvergenceStatus::Failed => {
            let mut entry = not_converged(
                1,
                format!("runner binary convergence to {target_identity} failed: {reason}"),
                runner_binary_refresh_recovery_commands(&runner.id, target),
            );
            entry.path_drift = Some(BINARY_NOT_CONVERGED.to_string());
            return entry;
        }
        RunnerBinaryConvergenceStatus::Deferred => {
            let mut entry = not_converged(
                1,
                format!("runner binary convergence to {target_identity} is pending: {reason}"),
                runner_binary_refresh_recovery_commands(&runner.id, target),
            );
            entry.path_drift = Some(BINARY_NOT_CONVERGED.to_string());
            return entry;
        }
        RunnerBinaryConvergenceStatus::SkippedUnverifiable => {
            let mut entry = not_converged(
                1,
                format!("runner binary could not be verified against {target_identity}: {reason}"),
                runner_binary_refresh_recovery_commands(&runner.id, target),
            );
            entry.path_drift = Some(BINARY_NOT_CONVERGED.to_string());
            return entry;
        }
        RunnerBinaryConvergenceStatus::SkippedRemoteNewer
        | RunnerBinaryConvergenceStatus::SkippedDevBuild => {
            let mut entry = not_converged(
                1,
                format!("runner binary not converged on {target_identity}: {reason}"),
                Vec::new(),
            );
            entry.path_drift = Some(BINARY_NOT_CONVERGED.to_string());
            return entry;
        }
    };

    let converge_release =
        refresh_release_extensions && homeboy_product_identity::is_release_build();
    let (extensions_synced, extensions_skipped, extensions_failed) = if upgraded || converge_release
    {
        progress::begin_step(&runner.id, progress::ConvergenceStep::ExtensionSync);
        if converge_release {
            let external: Vec<_> = extension_updates
                .iter()
                .filter(|entry| {
                    !entry.source_url.as_deref().is_some_and(
                        homeboy_core::extension::lifecycle::is_product_extension_source,
                    )
                })
                .cloned()
                .collect();
            let (mut synced, mut skipped, mut failed) =
                sync_runner_extensions(runner, &homeboy_path, &external, exec);
            let (release_synced, release_skipped, release_failed) =
                refresh_runner_release_extensions(runner, &homeboy_path, exec);
            synced.extend(release_synced);
            skipped.extend(release_skipped);
            failed.extend(release_failed);
            (synced, skipped, failed)
        } else {
            sync_runner_extensions(runner, &homeboy_path, extension_updates, exec)
        }
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    let stale_daemon = status(&runner.id)
        .ok()
        .and_then(|report| report.stale_daemon)
        .map(runner_daemon_drift_entry);
    let success = stale_daemon.is_none() && extensions_failed.is_empty();
    let binary = if upgraded {
        format!(
            "runner binary converged from {} to {target_identity}",
            convergence.from.as_deref().unwrap_or("an unknown build")
        )
    } else {
        format!("runner binary already runs {target_identity}")
    };
    RunnerUpgradeEntry {
        runner_id: runner.id.clone(),
        homeboy_path,
        success,
        upgraded,
        previous_version,
        new_version: Some(target.version.trim_start_matches('v').to_string()),
        bare_homeboy_version: None,
        path_drift: stale_daemon
            .is_some()
            .then(|| "runner daemon still runs another homeboy build".to_string()),
        recovery_commands: (!success)
            .then(|| vec![runner_upgrade_recovery_command(&runner.id)])
            .unwrap_or_default(),
        extensions_synced,
        extensions_skipped,
        extensions_failed,
        stale_daemon,
        daemon_previous_version: None,
        daemon_new_version: None,
        readopted_jobs: convergence.readopted_jobs,
        service_binaries: Vec::new(),
        path_binaries,
        exit_code: i32::from(!success),
        detail: binary,
    }
}

const BINARY_NOT_CONVERGED: &str =
    "runner binary did not converge on the target controller release";

#[cfg(test)]
mod upgrade_runner_tests {
    use super::super::tests::{runner_status, ssh_runner};
    use super::*;
    use crate::connection::binary_convergence::{
        converge_runner_binary_with, ObservedRemoteBinary,
    };
    use crate::homeboy_refresh::{install_controller_release_with, ControllerReleaseInstall};

    const INSTALLED: &str = "homeboy 0.401.0+bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn target() -> BuildIdentity {
        runner_upgrade_target(Some(INSTALLED))
    }

    fn remote(version: &str) -> std::result::Result<ObservedRemoteBinary, String> {
        Ok(ObservedRemoteBinary {
            version: version.to_string(),
            build_identity: Some(format!("homeboy {version}+def5678")),
        })
    }

    fn no_exec(_: &str, _: RunnerExecOptions) -> Result<(runner::RunnerExecOutput, i32)> {
        panic!("a runner with no extension updates and no converged binary executes nothing")
    }

    fn upgrade(
        converge: impl FnOnce(&BuildIdentity) -> RunnerBinaryConvergence,
    ) -> RunnerUpgradeEntry {
        let runner = ssh_runner("lab", Some("/homeboy"));
        let mut converge = Some(converge);
        upgrade_runner_with_executor(
            &runner,
            &[],
            false,
            &target(),
            &mut no_exec,
            &runner_status,
            &mut |_, target| RunnerBinaryStep {
                convergence: converge.take().expect("converged once")(target),
                homeboy_path: "/slot/homeboy".to_string(),
            },
        )
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_runners_local_pinned_binary_converges_without_partial_failure() {
        use homeboy_core::{config, paths::PathRoots};
        use std::os::unix::fs::PermissionsExt;

        crate::test_support::with_isolated_home(|home| {
            let controller = home.path().join("homeboy");
            std::fs::write(
                &controller,
                format!("#!/bin/sh\nprintf '%s\\n' '{INSTALLED}'\n"),
            )
            .expect("write controller fixture");
            std::fs::set_permissions(&controller, std::fs::Permissions::from_mode(0o755))
                .expect("make fixture executable");
            // The test harness is not an installed controller, so discovery uses PATH.
            std::env::set_var("PATH", home.path());

            let mut local = crate::builtin_local_runner();
            local.id = "local-pinned".to_string();
            local.settings.homeboy_path = Some("~/old-slot/homeboy".to_string());
            let roots = PathRoots::from_environment().expect("test roots");
            config::save_in_root(roots.config(), &local).expect("save configured runner");

            let (updated, skipped) = upgrade_configured_runners(
                Some(INSTALLED),
                &[local.id.clone(), "local".to_string()],
                &[],
                false,
                None,
            )
            .expect("upgrade local runner");
            assert!(
                skipped.is_empty(),
                "local runner made upgrade partial: {skipped:?}"
            );
            let [entry] = updated.as_slice() else {
                panic!("expected one converged local runner: {updated:?}");
            };
            assert!(entry.success && entry.upgraded);
            assert_eq!(entry.new_version.as_deref(), Some("0.401.0"));
            assert!(entry.recovery_commands.is_empty());
            assert_eq!(
                runner::load(&local.id)
                    .expect("reload pin")
                    .settings
                    .homeboy_path
                    .as_deref(),
                controller.to_str()
            );
        });
    }

    #[test]
    fn the_target_is_the_installed_controller_not_the_running_build() {
        assert_ne!(
            homeboy_product_identity::build_identity().display,
            INSTALLED
        );
        let mut refs = Vec::new();
        let entry = upgrade(|target| {
            assert_eq!(target.display, INSTALLED);
            converge_runner_binary_with(
                target,
                || remote("0.400.0"),
                || {
                    install_controller_release_with("lab", target, |options| {
                        refs.push(options.git_ref.clone());
                        Err(homeboy_core::Error::internal_unexpected("stop"))
                    })
                },
            )
        });
        assert_eq!(refs, [Some("v0.401.0".to_string())]);
        assert_eq!(
            entry.recovery_commands,
            ["homeboy runner refresh-homeboy lab --ref v0.401.0"]
        );
        assert_eq!(
            runner_upgrade_target(None),
            homeboy_product_identity::build_identity()
        );
    }

    #[test]
    fn extensions_are_not_synced_onto_an_unconverged_binary() {
        let runner = ssh_runner("lab", Some("/homeboy"));
        let updates = [super::super::tests::extension_update("rust", "abcdef1")];
        let entry = upgrade_runner_with_executor(
            &runner,
            &updates,
            false,
            &target(),
            &mut no_exec,
            &runner_status,
            &mut |_, target| RunnerBinaryStep {
                convergence: converge_runner_binary_with(
                    target,
                    || remote("0.400.0"),
                    || ControllerReleaseInstall::Failed("refresh failed".to_string()),
                ),
                homeboy_path: "/homeboy".to_string(),
            },
        );
        assert!(!entry.success);
        assert!(entry.extensions_synced.is_empty());
    }

    #[test]
    fn a_converged_binary_reports_the_installed_release() {
        let entry = upgrade(|target| {
            converge_runner_binary_with(
                target,
                || remote("0.400.0"),
                || ControllerReleaseInstall::Installed {
                    readopted_jobs: 0,
                    identity: Some(INSTALLED.to_string()),
                    path_binaries: vec![crate::HomeboyPathBinarySync {
                        path: "/home/lab/.local/bin/homeboy".to_string(),
                        action: "replaced".to_string(),
                        detail: "0.400.0 -> 0.401.0".to_string(),
                        version_before: Some("0.400.0".to_string()),
                        version_after: Some("0.401.0".to_string()),
                    }],
                },
            )
        });
        assert!(entry.success && entry.upgraded, "{entry:?}");
        assert_eq!(entry.path_binaries.len(), 1, "{entry:?}");
        assert_eq!(entry.path_binaries[0].action, "replaced");
        assert_eq!(entry.previous_version.as_deref(), Some("0.400.0"));
        assert_eq!(entry.new_version.as_deref(), Some("0.401.0"));
        assert_eq!(entry.homeboy_path, "/slot/homeboy");
        assert!(entry.recovery_commands.is_empty());
        assert!(entry.detail.contains(INSTALLED), "{}", entry.detail);
    }

    #[test]
    fn an_already_current_binary_skips_the_install() {
        let entry = upgrade(|target| {
            converge_runner_binary_with(
                target,
                || remote("0.401.0"),
                || panic!("a current binary must not be reinstalled"),
            )
        });
        assert!(entry.success && !entry.upgraded, "{entry:?}");
        assert_eq!(entry.new_version.as_deref(), Some("0.401.0"));
        assert!(entry.detail.contains("already runs"), "{}", entry.detail);
    }

    #[test]
    fn upgrade_runners_refresh_failure_keeps_attributed_cause() {
        let entry = upgrade(|target| {
            converge_runner_binary_with(
                target,
                || remote("0.400.0"),
                || {
                    install_controller_release_with("lab", target, |_| {
                        let mut error = homeboy_core::Error::internal_unexpected("IO error");
                        error.details = serde_json::json!({
                            "context": "publish slot",
                            "error": "permission denied"
                        });
                        Err(error)
                    })
                },
            )
        });
        assert!(!entry.success);
        assert_eq!(entry.exit_code, 1);
        assert!(
            entry
                .detail
                .contains("IO error: publish slot: permission denied"),
            "{}",
            entry.detail
        );
    }

    #[test]
    fn a_newer_runner_is_never_downgraded_and_not_reported_converged() {
        let entry = upgrade(|target| {
            converge_runner_binary_with(target, || remote("0.402.0"), || panic!("never downgraded"))
        });
        assert!(!entry.success, "{entry:?}");
        assert!(entry.recovery_commands.is_empty());
    }
}
