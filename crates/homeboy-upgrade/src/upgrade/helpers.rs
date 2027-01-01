use homeboy_core::defaults;
use homeboy_core::error::{Error, Result};
use homeboy_core::extension::catalog::{
    discover_extensions, discover_extensions_for_version, DiscoveredExtension,
};
use homeboy_core::extension::lifecycle;
use homeboy_core::extension::lifecycle::is_git_url;
use homeboy_core::{build_identity, git};
use homeboy_engine_primitives::text::short_sha;
use homeboy_extension_contract::update_output::{UpdateEntry, UpdateSkippedEntry};
use semver::Version;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::execution::{
    active_binary_path, bounded_upgrade_cause, command_output_with_timeout, execute_upgrade,
    installed_target_build_identity, installed_target_build_identity_from_disk,
    prepare_source_workspace_for_upgrade, resolve_source_workspace, source_rebuild_notice,
};
use super::operation::{
    persist_extension_progress, persist_runner_progress, persist_upgrade_heartbeat,
    run_with_upgrade_heartbeats, UpgradeOperation, UPGRADE_PROGRESS_HEARTBEAT_INTERVAL,
};
use super::release_catalog::{self, InstallableSelection, ReleaseEntry, SelectedRelease};
use super::services;
use super::types::*;
use super::validation::{check_for_updates, installable_check, selects_an_installable_release};

pub(super) const CONTROLLER_UPGRADE_PROMOTION_WAIT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

pub fn current_version() -> &'static str {
    homeboy_product_identity::product_version()
}

pub fn current_build_version() -> String {
    build_identity::current().display
}

/// The newest published stable release, read from the one release catalog.
pub fn fetch_latest_version() -> Result<String> {
    release_catalog::newest_stable_version(&release_catalog::fetch_release_catalog()?)
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_INSTALL_METHOD: std::cell::Cell<Option<InstallMethod>> = const { std::cell::Cell::new(None) };
    /// Fake installed controllers cannot start a resident daemon.
    pub(super) static TEST_SKIP_DAEMON_CONVERGENCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn detect_install_method() -> InstallMethod {
    #[cfg(test)]
    if let Some(method) = TEST_INSTALL_METHOD.get() {
        return method;
    }
    let exe_path = match std::env::current_exe() {
        Ok(path) => path.to_string_lossy().to_string(),
        Err(_) => return InstallMethod::Unknown,
    };

    detect_install_method_from_exe_path(
        &exe_path,
        &current_build_version(),
        option_env!("HOMEBOY_RELEASE_ARTIFACT") == Some("1"),
        |cmd, args| {
            Command::new(cmd)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        },
    )
}

pub(crate) fn detect_install_method_from_exe_path<F>(
    exe_path: &str,
    build_version: &str,
    release_artifact: bool,
    mut list_command_succeeds: F,
) -> InstallMethod
where
    F: FnMut(&str, &[&str]) -> bool,
{
    let defaults = defaults::load_defaults();

    // Prefer the active executable path over unrelated installed copies.
    for pattern in &defaults.install_methods.homebrew.path_patterns {
        if exe_path.contains(pattern) {
            return InstallMethod::Homebrew;
        }
    }

    // Official release artifacts also retain commit provenance. Their build
    // marker disambiguates it from the SHA on an ad hoc source build.
    let normalized_path = exe_path.replace('\\', "/");
    let cargo_bin = normalized_path
        .rsplit_once('/')
        .is_some_and(|(parent, _)| parent.ends_with("/.cargo/bin"));
    let source_sha = build_version.split_once('+').is_some_and(|(_, suffix)| {
        let sha = suffix.strip_suffix("-dirty").unwrap_or(suffix);
        !sha.is_empty() && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    if cargo_bin || (source_sha && !release_artifact) {
        return InstallMethod::Source;
    }

    for pattern in &defaults.install_methods.source.path_patterns {
        if exe_path.contains(pattern) {
            return InstallMethod::Source;
        }
    }
    for pattern in &defaults.install_methods.binary.path_patterns {
        if exe_path.contains(pattern) {
            return InstallMethod::Binary;
        }
    }

    // Fall back to Homebrew presence only when the active path is not recognized.
    if let Some(list_cmd) = &defaults.install_methods.homebrew.list_command {
        let parts: Vec<&str> = list_cmd.split_whitespace().collect();
        if let Some((cmd, args)) = parts.split_first() {
            if list_command_succeeds(cmd, args) {
                return InstallMethod::Homebrew;
            }
        }
    }

    InstallMethod::Unknown
}

#[allow(clippy::too_many_arguments)]
pub fn run_upgrade_with_operation(
    force: bool,
    method_override: Option<InstallMethod>,
    skip_extensions: bool,
    skip_services: bool,
    runner_only: bool,
    runner_targets: &[String],
    source_path: Option<&Path>,
    pinned_version: Option<&str>,
) -> Result<UpgradeResult> {
    if runner_only {
        if pinned_version.is_some() {
            return Err(pinned_version_scope_error(
                "--runner-only refreshes runners without promoting the controller, so there is no controller release to pin",
            ));
        }
        return run_targeted_runner_upgrade(method_override, runner_targets, skip_extensions);
    }

    if let Some(warning) = std::env::var_os("PATH")
        .as_deref()
        .and_then(super::planning::path_shadowing_warning)
    {
        eprintln!("[upgrade] {warning}");
    }

    let mut operation = UpgradeOperation::start_durable("homeboy upgrade")?;
    let upgrade_result = run_controller_upgrade_with_operation(
        force,
        method_override,
        skip_extensions,
        skip_services,
        runner_targets,
        source_path,
        pinned_version,
        &mut operation,
    );
    match upgrade_result {
        Ok(result) => complete_upgrade_operation(operation, result),
        Err(mut error) => {
            let operation_id = operation.id().map(str::to_string);
            let terminal_result = operation.finish_failed_durable(&error);
            if let Some(operation_id) = operation_id {
                error.details["operation_id"] = serde_json::Value::String(operation_id.clone());
                if let Err(mut terminal_error) = terminal_result {
                    terminal_error.details["operation_id"] =
                        serde_json::Value::String(operation_id);
                    terminal_error.details["upgrade_error"] = serde_json::json!({
                        "code": format!("{:?}", error.code),
                        "message": error.message,
                    });
                    return Err(terminal_error);
                }
            }
            Err(error)
        }
    }
}

/// Return the installed target identity when a non-deliberate release upgrade's
/// selected release is already installed (equal or newer) at the PATH-active
/// controller. `validate_binary_replacement_eligibility` remains the final fence.
fn installed_controller_meets_selected_release(
    deliberate: bool,
    install_method: InstallMethod,
    selected_release: Option<&SelectedRelease>,
) -> Result<Option<build_identity::BuildIdentity>> {
    let Some(selected) = selected_release else {
        return Ok(None);
    };
    if deliberate || install_method != InstallMethod::Binary {
        return Ok(None);
    }
    Ok(
        installed_target_build_identity_from_disk(&active_binary_path()?)?.filter(|installed| {
            installed.version == selected.version
                || build_identity::is_newer(&installed.version, &selected.version)
        }),
    )
}

/// Complete an upgrade whose controller needs no replacement: extensions and
/// explicitly selected runners can still refresh, and the controller reports
/// as already current. Shared by update discovery and the post-lease recheck
/// that finds an earlier owner already installed the selected release (#18474).
fn complete_without_controller_replacement(
    operation: &mut UpgradeOperation,
    install_method: InstallMethod,
    skip_extensions: bool,
    runner_targets: &[String],
    previous_version: String,
    previous_build_identity: Option<String>,
) -> Result<UpgradeResult> {
    // Even when no binary update is needed, still run extension updates.
    let selection_guard =
        acquire_controller_selection_guard_fast(operation, "controller extension refresh")?;
    // Acquiring shared admission proves every prior installer mutation
    // fence has drained. Freeze its pending byte evidence before this
    // operation can return the same-version/no-update result.
    super::operation::freeze_prior_replacements(
        operation
            .id()
            .expect("controller upgrades require a durable operation"),
    )?;
    let initial_completion = reconcile_controller_identity(
        observed_installed_controller_identity()?,
        previous_build_identity.as_deref(),
        Some(previous_version.as_str()),
    )?;
    let (mut extensions_updated, mut extension_skips) =
        if !controller_allows_extension_refresh(false, &initial_completion) {
            operation.mark_extensions_durable(
                "not_run",
                "controller changed before extension refresh admission",
            )?;
            (vec![], vec![])
        } else if skip_extensions {
            operation.mark_extensions_durable("skipped", "extension refresh skipped")?;
            (vec![], vec![])
        } else {
            operation.set_phase_durable("refreshing installed extensions")?;
            let (updated, skipped) = refresh_installed_extensions(operation.id(), None)?;
            let status = extension_component_status(true, false, &updated, &skipped);
            operation.mark_extensions_durable(&status.status, &status.summary)?;
            (updated, skipped)
        };
    drop(selection_guard);
    let (mut runners_updated, mut runners_skipped) = {
        let completion = reconcile_controller_identity(
            observed_installed_controller_identity()?,
            previous_build_identity.as_deref(),
            Some(previous_version.as_str()),
        )?;
        if completion.superseded {
            (vec![], vec![])
        } else {
            operation.set_phase_durable("refreshing configured runners")?;
            // Runner refresh already acquires its own generation-checked
            // publication lease after materialization. Delegating a
            // controller lease here would hold Cook admission during Git
            // acquisition and builds as well as publication.
            refresh_configured_runners_with_progress(operation, || {
                super::with_runner_upgrade(|p| {
                    p.upgrade_configured_runners(
                        completion.build_identity.as_deref(),
                        runner_targets,
                        &extensions_updated,
                        !skip_extensions,
                        None,
                    )
                })
            })?
        }
    };
    let final_selection_guard =
        acquire_controller_selection_guard(operation, "controller upgrade result")?;
    let completion = reconcile_controller_identity(
        observed_installed_controller_identity()?,
        previous_build_identity.as_deref(),
        Some(previous_version.as_str()),
    )?;
    if completion.superseded {
        extensions_updated.clear();
        extension_skips.clear();
        runners_updated.clear();
        runners_skipped.clear();
    }
    let partial = runner_convergence_failed(
        &runners_updated,
        &runners_skipped,
        completion.version.as_deref(),
    );
    let runner_disposition = runner_convergence_disposition(
        completion.superseded,
        &runners_updated,
        &runners_skipped,
        completion.version.as_deref(),
    );
    let extensions_status = if completion.superseded {
        superseded_extension_status()
    } else {
        extension_component_status(
            !skip_extensions,
            skip_extensions,
            &extensions_updated,
            &extension_skips,
        )
    };
    let mut result = UpgradeResult {
        command: "upgrade".to_string(),
        token_source: crate::upgrade::github_api::token_source(),
        install_method,
        previous_version: previous_version.clone(),
        new_version: completion.version.clone(),
        previous_build_identity,
        new_build_identity: completion.build_identity.clone(),
        source_revision: None,
        upgraded: false,
        outcome: Some(
            if completion.superseded {
                "controller_superseded"
            } else {
                "controller_unchanged"
            }
            .to_string(),
        ),
        preflight: None,
        controller: Some(component_status(
            if completion.superseded {
                "superseded"
            } else {
                "unchanged"
            },
            if completion.superseded {
                "controller changed while optional extension refresh was running"
            } else {
                "controller already current"
            },
        )),
        extensions: Some(extensions_status.clone()),
        runners: Some(if completion.superseded {
            superseded_runner_status()
        } else {
            runner_component_status(
                runner_disposition,
                &runners_updated,
                &runners_skipped,
                false,
            )
        }),
        partial,
        runner_convergence: Some(runner_disposition),
        message: if completion.superseded {
            superseded_completion_message(completion.build_identity.as_deref())
        } else {
            format!(
                "{}{}",
                match runner_disposition {
                    RunnerConvergenceDisposition::Partial => {
                        "PARTIAL: controller is already current, but configured runners did not converge"
                        .to_string()
                    }
                    RunnerConvergenceDisposition::Skipped =>
                        "Already at latest version; runner convergence skipped".to_string(),
                    RunnerConvergenceDisposition::Converged => {
                        "Already at latest version; configured runners converged".to_string()
                    }
                },
                extension_partial_clause(Some(&extensions_status)),
            )
        },
        restart_required: false,
        extensions_unrefreshed: warn_unrefreshed_symlinked_extensions(&extensions_updated),
        extensions_updated,
        extensions_skipped: extension_skips
            .iter()
            .map(|skip| skip.extension_id.clone())
            .collect(),
        extension_skips,
        runners_updated,
        runners_skipped,
        // No binary swap happened, so resident services already run the
        // current binary and need no restart.
        services_restarted: Vec::new(),
        services_pending_restart: Vec::new(),
        operation_id: None,
        release_prefetch: None,
    };
    let served_by_managed_peer =
        converge_resident_daemon_after_controller_reconciliation(&completion)?;
    if !completion.superseded {
        result.extension_skips.extend(orphan_extension_warnings());
        report_host_runner_service(&mut result, served_by_managed_peer);
    }
    if completion.superseded {
        invalidate_superseded_evidence(&mut result);
    }
    finish_completed_under_selection(operation, &result, final_selection_guard)?;
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn run_controller_upgrade_with_operation(
    force: bool,
    method_override: Option<InstallMethod>,
    skip_extensions: bool,
    skip_services: bool,
    runner_targets: &[String],
    source_path: Option<&Path>,
    pinned_version: Option<&str>,
    operation: &mut UpgradeOperation,
) -> Result<UpgradeResult> {
    let skip_runners = runner_targets.is_empty();
    let (install_method, inferred_from_pin) =
        resolve_install_method(method_override, pinned_version, detect_install_method);

    if inferred_from_pin {
        upgrade_phase("install method: binary (inferred from --version)");
    }

    if install_method == InstallMethod::Unknown {
        return Err(Error::validation_invalid_argument(
            "install_method",
            "Could not detect installation method",
            None,
            None,
        )
        .with_hint("Try: homeboy upgrade --method binary")
        .with_hint("Or reinstall using: brew install homeboy"));
    }
    validate_pinned_version(pinned_version, install_method)?;
    // Pinning is as deliberate as `--force`: it names one release, possibly an
    // older one, and must not be silently discarded by the "already at the
    // latest release" gate (#11750).
    let deliberate = controller_replacement_is_deliberate(force, pinned_version);
    let source_upgrade_path = source_upgrade_path_for_method(install_method, source_path)?;
    if install_method == InstallMethod::Source && source_path.is_none() {
        if let Some(workspace) = source_upgrade_path.as_deref() {
            upgrade_phase(&source_rebuild_notice(workspace));
        }
    }

    // Source upgrades converge on the requested build, not merely the latest
    // released semver. A distinct, verifiable source build at the same semver
    // must therefore bypass the release-version no-op path.
    //
    // The decision compares the source against the *installed target* binary,
    // not the invoking candidate's in-process identity. A source-built candidate
    // invoking itself would otherwise always match its own identity and no-op,
    // leaving the older installed controller in place — the promotion-policy
    // bootstrap catch-22 in #9371. When the invoking binary *is* the installed
    // target (the normal path) the target identity is the current identity, so
    // this is a no-op for ordinary upgrades.
    let (target_version, target_identity) = resolve_source_upgrade_target(
        install_method == InstallMethod::Source && !force && source_path.is_some(),
        current_version(),
    );
    // Report the *replaced* controller as the previous identity, so a candidate
    // that bootstraps over an older installed target surfaces the target it
    // superseded rather than its own build.
    let previous_version = target_version.clone();
    let previous_build_identity = Some(target_identity.display.clone());
    let source_upgrade_decision =
        (install_method == InstallMethod::Source && !force && source_path.is_some())
            .then(|| {
                let source_path = source_upgrade_path
                    .as_deref()
                    .expect("explicit source path");
                // Validate before the release gate and any extension or runner
                // work. A dirty source tree is never an acceptable controller.
                prepare_source_workspace_for_upgrade(source_path, true)?;
                Ok::<_, Error>(source_upgrade_decision(
                    &target_version,
                    &target_identity,
                    source_path,
                ))
            })
            .transpose()?;

    let source_noop = source_upgrade_decision.is_some_and(|decision| !decision.upgrades());

    // An approved explicit source build is the controller target, regardless of
    // whether the latest published release has the same semantic version.
    let replacement_approved =
        controller_replacement_proceeds(deliberate, source_upgrade_decision, false);

    // Resolve the candidate; compatibility is checked under the mutation lease
    // only when the controller needs replacement.
    let releases = selects_an_installable_release(install_method)
        .then(release_catalog::fetch_release_catalog)
        .transpose()?;
    let selected_release = releases
        .as_deref()
        .map(|releases| resolve_binary_release(releases, pinned_version))
        .transpose()?;
    let candidate_version = if source_noop {
        target_version.clone()
    } else if let Some(release) = selected_release.as_ref() {
        release.version.clone()
    } else if install_method == InstallMethod::Source {
        source_upgrade_path
            .as_deref()
            .and_then(source_build_identity)
            .map(|identity| identity.version)
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "source_path",
                    "Selected source checkout has no readable package version for extension compatibility preflight",
                    source_upgrade_path
                        .as_ref()
                        .map(|path| path.display().to_string()),
                    None,
                )
            })?
    } else {
        current_version().to_string()
    };

    // Check if a release update is available unless an explicit source target
    // has already been approved for controller replacement.
    if source_noop || !replacement_approved {
        let replacement_now_required = if source_noop {
            controller_replacement_required_after_discovery(
                true,
                deliberate,
                source_upgrade_decision,
                false,
            )
        } else {
            let check = match releases.as_deref() {
                Some(releases) => installable_check(install_method, current_version(), releases),
                None => check_for_updates()?,
            };
            controller_replacement_required_after_discovery(
                false,
                deliberate,
                source_upgrade_decision,
                check.update_available,
            )
        };
        if !replacement_now_required {
            return complete_without_controller_replacement(
                operation,
                install_method,
                skip_extensions,
                runner_targets,
                previous_version,
                previous_build_identity,
            );
        }
    }

    // Keep the same promotion authority from compatibility revalidation through
    // the controller swap. Source builds retain their isolated build target, but
    // their final install shares this lease rather than opening a TOCTOU window.
    let controller_mutation_lease =
        acquire_controller_upgrade_lease(operation, "controller upgrade")?;
    super::operation::freeze_prior_replacements(
        operation
            .id()
            .expect("controller upgrades require a durable operation"),
    )?;
    controller_mutation_lease.assert_generation()?;
    // Discovery compared against the running (possibly stale) binary. An earlier
    // queued owner may have installed the selected release while this operation
    // waited for the lease; that intent is already met (#18474).
    if let Some(installed) = installed_controller_meets_selected_release(
        deliberate,
        install_method,
        selected_release.as_ref(),
    )? {
        drop(controller_mutation_lease);
        return complete_without_controller_replacement(
            operation,
            install_method,
            skip_extensions,
            runner_targets,
            installed.version,
            Some(installed.display),
        );
    }
    let extension_revalidation = if skip_extensions {
        Vec::new()
    } else {
        preflight_extensions_for_upgrade(&candidate_version)
    };
    if !extension_revalidation.is_empty() {
        let result = extension_preflight_failure_result(
            install_method,
            previous_version,
            previous_build_identity,
            &candidate_version,
            extension_revalidation,
        );
        return Ok(result);
    }
    controller_mutation_lease.assert_generation()?;
    let runner_revalidation = if skip_runners {
        Vec::new()
    } else {
        super::with_runner_upgrade(|provider| {
            provider.preflight_configured_runners_for_upgrade(runner_targets, &candidate_version)
        })?
    };
    if !runner_revalidation.is_empty() {
        return Ok(runner_preflight_failure_result(
            install_method,
            previous_version,
            previous_build_identity,
            runner_revalidation,
        ));
    }
    operation.set_phase_durable("mutating controller")?;
    let runner_release = selected_release
        .as_ref()
        .filter(|_| !skip_runners)
        .map(|release| release.tag.as_str());
    // A background-prefetched slot turns controller installation into a
    // hash check plus promotion; report whether this upgrade downloaded.
    let controller_prefetched = selected_release
        .as_ref()
        .filter(|_| install_method == InstallMethod::Binary)
        .map(|release| {
            let prefetched = super::release_slot::binaries_dir()
                .is_ok_and(|dir| super::release_slot::is_release_staged(&release.tag, &dir));
            eprintln!(
                "[upgrade] controller release {} prefetched={prefetched}",
                release.tag
            );
            prefetched
        });
    let runner_prefetch = std::cell::RefCell::new(super::RunnerReleasePrefetch::new());
    std::thread::scope(|scope| {
        let mut runner_acquisition =
            overlap_runner_release_acquisition(scope, runner_release, |tag| {
                super::with_runner_upgrade(|provider| {
                    provider.acquire_runner_release(tag, runner_targets)
                })
            });
        let mut join_acquisition = |operation: &mut UpgradeOperation| {
            if let Some(job) = runner_acquisition.take() {
                let (started_at, duration_ms, error, prefetched) =
                    job.join().expect("runner release acquisition panicked");
                for (runner, prefetched) in &prefetched {
                    eprintln!("[upgrade] runner {runner} release prefetched={prefetched}");
                }
                runner_prefetch.borrow_mut().extend(prefetched);
                operation.record_concurrent_phase(
                    "acquiring runner release",
                    started_at,
                    duration_ms,
                    error,
                );
            }
        };
        let result = (|| {
            let controller_upgrade = (|| {
                if matches!(install_method, InstallMethod::Homebrew) && !deliberate {
                    let completion = reconcile_controller_identity(
                        observed_installed_controller_identity()?,
                        previous_build_identity.as_deref(),
                        Some(previous_version.as_str()),
                    )?;
                    if completion.superseded {
                        return Ok((
                            false,
                            completion.version,
                            completion.build_identity,
                            None,
                            true,
                        ));
                    }
                }
                let operation_id = operation
                    .id()
                    .expect("controller upgrades require a durable operation")
                    .to_string();
                let lease_heartbeat_failure = std::sync::Mutex::new(None);
                let progress_heartbeat_failure = std::sync::Mutex::new(None);
                let phase_sync = std::sync::Mutex::new(());
                let execution_started = std::time::Instant::now();
                let result = run_with_upgrade_heartbeats(
                    UPGRADE_PROGRESS_HEARTBEAT_INTERVAL,
                    |elapsed| {
                        let _phase = phase_sync.lock().expect("serialize upgrade progress");
                        if let Err(error) = controller_mutation_lease.heartbeat() {
                            let mut failure = lease_heartbeat_failure
                                .lock()
                                .expect("record lease heartbeat failure");
                            if failure.is_none() {
                                *failure = Some(error);
                            }
                        }
                        if let Err(error) = persist_upgrade_heartbeat(&operation_id, elapsed) {
                            let mut failure = progress_heartbeat_failure
                                .lock()
                                .expect("record progress heartbeat failure");
                            if failure.is_none() {
                                *failure = Some(error);
                            }
                        }
                    },
                    || {
                        let operation = std::cell::RefCell::new(&mut *operation);
                        let mut report_phase = |phase: &str| {
                            let _phase = phase_sync.lock().expect("serialize upgrade progress");
                            let result = operation.borrow_mut().set_phase_durable(phase);
                            if result.is_ok() {
                                *progress_heartbeat_failure
                                    .lock()
                                    .expect("clear recovered progress heartbeat failure") = None;
                            }
                            result
                        };
                        let mut replacement_evidence =
                            |checkpoint: &super::execution::ReplacementEvidence| {
                                let _phase = phase_sync.lock().expect("serialize upgrade progress");
                                operation
                                    .borrow_mut()
                                    .record_replacement_evidence_durable(checkpoint)
                            };
                        if install_method == InstallMethod::Source {
                            operation.borrow_mut().mark_controller_durable(
                            "candidate_building",
                            "source candidate build started; controller promotion not attempted",
                        )?;
                        }
                        execute_upgrade(
                            install_method,
                            source_upgrade_path.as_deref(),
                            source_path.is_some(),
                            force,
                            deliberate,
                            previous_build_identity.as_deref(),
                            selected_release.as_ref(),
                            Some(&controller_mutation_lease),
                            &mut report_phase,
                            &mut replacement_evidence,
                        )
                    },
                );
                controller_mutation_lease.assert_generation()?;
                *lease_heartbeat_failure
                    .lock()
                    .expect("clear recovered lease heartbeat failure") = None;
                persist_upgrade_heartbeat(&operation_id, execution_started.elapsed())?;
                *progress_heartbeat_failure
                    .lock()
                    .expect("clear recovered progress heartbeat failure") = None;
                if let Some(error) = lease_heartbeat_failure
                    .into_inner()
                    .expect("lease heartbeat failures are not poisoned")
                {
                    return Err(error);
                }
                if let Some(error) = progress_heartbeat_failure
                    .into_inner()
                    .expect("progress heartbeat failures are not poisoned")
                {
                    return Err(error);
                }
                result
            })();
            let controller_upgrade = match controller_upgrade {
                Ok(result) => result,
                Err(error) => {
                    operation.mark_controller_durable(
                "failed",
                if error
                    .details
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    == Some("source_build_deadline_exceeded")
                {
                    "source candidate build timed out; controller promotion was not attempted"
                } else {
                    "controller candidate execution failed before promotion"
                },
            )?;
                    return Err(error);
                }
            };
            let (success, new_version, new_build_identity, source_revision, superseded) =
                controller_upgrade;
            controller_mutation_lease.assert_generation()?;
            let upgrade_completed =
                !superseded && should_sync_after_upgrade(new_version.as_deref());
            if upgrade_completed {
                if success {
                    operation
                        .mark_controller_promoted_durable("controller installation completed")?;
                }
            } else if superseded {
                operation.mark_controller_durable(
                    "superseded",
                    "controller promotion was superseded by the active build",
                )?;
            } else {
                operation.mark_controller_durable(
                    "failed",
                    "controller installation did not complete",
                )?;
            }
            drop(controller_mutation_lease);

            let selection_guard =
                acquire_controller_selection_guard(operation, "controller extension refresh")?;
            let initial_completion = reconcile_controller_identity(
                observed_installed_controller_identity()?,
                new_build_identity.as_deref(),
                new_version.as_deref(),
            )?;

            // Auto-update all installed extensions after the upgrade command completes.
            // This prevents CI/local extension version drift that causes baseline
            // mismatches and inconsistent audit findings.
            let (mut extensions_updated, mut extension_skips) =
                if !controller_allows_extension_refresh(superseded, &initial_completion) {
                    operation.mark_extensions_durable(
                        "not_run",
                        "controller changed before extension refresh admission",
                    )?;
                    (vec![], vec![])
                } else if upgrade_completed && !skip_extensions {
                    operation.set_phase_durable("refreshing installed extensions")?;
                    let (updated, skipped) = refresh_installed_extensions(
                        operation.id(),
                        initial_completion.build_identity.as_deref(),
                    )?;
                    let status = extension_component_status(true, false, &updated, &skipped);
                    operation.mark_extensions_durable(&status.status, &status.summary)?;
                    (updated, skipped)
                } else if skip_extensions {
                    operation.mark_extensions_durable("skipped", "extension refresh skipped")?;
                    (vec![], vec![])
                } else {
                    operation.mark_extensions_durable(
                        "not_run",
                        "extension refresh was not attempted",
                    )?;
                    (vec![], vec![])
                };

            drop(selection_guard);
            join_acquisition(operation);

            let (mut runners_updated, mut runners_skipped) = if upgrade_completed {
                let completion = reconcile_controller_identity(
                    observed_installed_controller_identity()?,
                    new_build_identity.as_deref(),
                    new_version.as_deref(),
                )?;
                let runner_completion_superseded = superseded || completion.superseded;
                if runner_completion_superseded {
                    operation.mark_controller_durable(
                        "superseded",
                        "controller changed before configured runner convergence",
                    )?;
                    (vec![], vec![])
                } else {
                    operation.set_phase_durable("refreshing configured runners")?;
                    refresh_configured_runners_with_progress(operation, || {
                        upgrade_configured_runners_as_installed_controller(
                            new_build_identity.as_deref(),
                            runner_targets,
                            &extensions_updated,
                            skip_extensions,
                        )
                    })?
                }
            } else {
                (vec![], vec![])
            };

            let final_selection_guard =
                acquire_controller_selection_guard(operation, "controller upgrade result")?;
            let completion = reconcile_controller_identity(
                observed_installed_controller_identity()?,
                new_build_identity.as_deref(),
                new_version.as_deref(),
            )?;
            let completion_superseded = superseded || completion.superseded;
            if completion_superseded {
                operation.mark_controller_durable(
                    "superseded",
                    "controller changed before upgrade completion was recorded",
                )?;
                extensions_updated.clear();
                extension_skips.clear();
                runners_updated.clear();
                runners_skipped.clear();
            }

            // Protect the reconciled controller identity while resident services are
            // restarted so their evidence cannot describe a later contender's binary.
            let (services_restarted, services_pending_restart) =
                restart_resident_services_after_reconciliation(completion_superseded, || {
                    restart_resident_services_after_swap(success, skip_services)
                });
            let served_by_managed_peer =
                converge_resident_daemon_after_controller_reconciliation(&completion)?;

            let runner_disposition = runner_convergence_disposition(
                runner_completion_is_skipped(upgrade_completed, completion_superseded),
                &runners_updated,
                &runners_skipped,
                completion.version.as_deref(),
            );

            let extensions_status = if completion_superseded {
                superseded_extension_status()
            } else {
                extension_component_status(
                    upgrade_completed,
                    skip_extensions,
                    &extensions_updated,
                    &extension_skips,
                )
            };

            let mut result = UpgradeResult {
                command: "upgrade".to_string(),
                token_source: crate::upgrade::github_api::token_source(),
                install_method,
                previous_version,
                new_version: completion.version.clone(),
                previous_build_identity,
                new_build_identity: completion.build_identity.clone(),
                source_revision,
                upgraded: success,
                outcome: Some(if completion_superseded {
                    "controller_superseded".to_string()
                } else {
                    upgrade_outcome(success, runner_disposition).to_string()
                }),
                preflight: None,
                controller: Some(component_status(
                    if completion_superseded {
                        "superseded"
                    } else if success {
                        "updated"
                    } else {
                        "failed"
                    },
                    if completion_superseded {
                        "controller promotion was superseded by the active build"
                    } else if success {
                        "controller installation completed"
                    } else {
                        "controller installation did not complete"
                    },
                )),
                extensions: Some(extensions_status.clone()),
                runners: Some(if completion_superseded {
                    superseded_runner_status()
                } else {
                    runner_component_status(
                        runner_disposition,
                        &runners_updated,
                        &runners_skipped,
                        !upgrade_completed,
                    )
                }),
                partial: runner_convergence_failed(
                    &runners_updated,
                    &runners_skipped,
                    completion.version.as_deref(),
                ),
                runner_convergence: Some(runner_disposition),
                message: if completion_superseded {
                    superseded_completion_message(completion.build_identity.as_deref())
                } else {
                    upgrade_message(
                        success,
                        completion.version.as_deref(),
                        completion.build_identity.as_deref(),
                        runner_disposition,
                        &runners_updated,
                        &runners_skipped,
                        Some(&extensions_status),
                    )
                },
                // Source replacement updates the on-disk executable, but this command
                // exits immediately afterwards. Re-execing only `--version` skips the
                // normal completion path and provides no lifecycle benefit.
                restart_required: false,
                extensions_unrefreshed: warn_unrefreshed_symlinked_extensions(&extensions_updated),
                extensions_updated,
                extensions_skipped: extension_skips
                    .iter()
                    .map(|skip| skip.extension_id.clone())
                    .collect(),
                extension_skips,
                runners_updated,
                runners_skipped,
                services_restarted,
                services_pending_restart,
                operation_id: None,
                release_prefetch: Some(ReleasePrefetch {
                    controller: controller_prefetched,
                    runners: runner_prefetch.borrow().clone(),
                })
                .filter(|prefetch| prefetch.controller.is_some() || !prefetch.runners.is_empty()),
            };
            if !completion_superseded {
                result.extension_skips.extend(orphan_extension_warnings());
                report_host_runner_service(&mut result, served_by_managed_peer);
            }
            if completion_superseded {
                invalidate_superseded_evidence(&mut result);
            }
            finish_completed_under_selection(operation, &result, final_selection_guard)?;
            Ok(result)
        })();
        join_acquisition(operation);
        result
    })
}

#[cfg(test)]
fn source_upgrade_noop_result(
    install_method: InstallMethod,
    previous_version: String,
    previous_build_identity: Option<String>,
    decision: SourceUpgradeDecision,
) -> UpgradeResult {
    UpgradeResult {
        command: "upgrade".to_string(),
        token_source: crate::upgrade::github_api::token_source(),
        install_method,
        new_version: Some(previous_version.clone()),
        previous_version,
        previous_build_identity,
        new_build_identity: None,
        source_revision: None,
        upgraded: false,
        outcome: Some("controller_unchanged".to_string()),
        preflight: None,
        controller: Some(component_status("unchanged", "controller was not promoted")),
        extensions: Some(component_status("skipped", "extensions were not refreshed")),
        runners: Some(component_status(
            "not_run",
            "runner convergence was not attempted",
        )),
        partial: false,
        // No upgrade occurred, so there is no runner-convergence claim to make.
        runner_convergence: None,
        message: decision.no_op_message(),
        restart_required: false,
        extensions_updated: Vec::new(),
        extensions_skipped: Vec::new(),
        extension_skips: Vec::new(),
        runners_updated: Vec::new(),
        runners_skipped: Vec::new(),
        extensions_unrefreshed: Vec::new(),
        services_restarted: Vec::new(),
        services_pending_restart: Vec::new(),
        operation_id: None,
        release_prefetch: None,
    }
}

type RunnerAcquisitionOutcome = (u64, u64, Option<String>, super::RunnerReleasePrefetch);

/// Stage immutable runner slots through controller installation and extension refresh.
/// The caller joins before runner convergence (or on an early return), recording
/// `(started_at, duration_ms, error, prefetched)` even when acquisition fails.
fn overlap_runner_release_acquisition<'scope, 'env>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    tag: Option<&'scope str>,
    acquire: impl FnOnce(&str) -> Result<super::RunnerReleasePrefetch> + Send + 'scope,
) -> Option<std::thread::ScopedJoinHandle<'scope, RunnerAcquisitionOutcome>> {
    tag.map(|tag| {
        scope.spawn(move || {
            let started_at = homeboy_core::daemon::workflow_cadence::now_ms();
            let clock = std::time::Instant::now();
            let (error, prefetched) = match acquire(tag) {
                Ok(prefetched) => (None, prefetched),
                Err(error) => (Some(error.message), Default::default()),
            };
            (
                started_at,
                clock.elapsed().as_millis() as u64,
                error,
                prefetched,
            )
        })
    })
}

fn runner_preflight_failure_result(
    install_method: InstallMethod,
    previous_version: String,
    previous_build_identity: Option<String>,
    mut runners_skipped: Vec<RunnerUpgradeEntry>,
) -> UpgradeResult {
    const RETRY_COMMAND: &str = "homeboy upgrade";
    let summary = bounded_upgrade_cause(
        &runners_skipped
            .iter_mut()
            .map(|runner| {
                runner.recovery_commands = vec![RETRY_COMMAND.to_string()];
                runner.failure_cause("preflight failed")
            })
            .collect::<Vec<_>>()
            .join("; "),
    );
    let message = format!(
        "Runner preflight failed: {summary}. The controller was left unchanged. Fix the reported problem on the runner, then run `{RETRY_COMMAND}` again."
    );
    UpgradeResult {
        command: "upgrade".to_string(),
        token_source: crate::upgrade::github_api::token_source(),
        install_method,
        new_version: Some(previous_version.clone()),
        previous_version,
        previous_build_identity,
        new_build_identity: None,
        source_revision: None,
        upgraded: false,
        outcome: Some(RUNNER_PREFLIGHT_FAILED.to_string()),
        preflight: None,
        controller: Some(component_status(
            RUNNER_PREFLIGHT_FAILED,
            "controller was left unchanged because selected runner preflight failed",
        )),
        extensions: Some(component_status(
            "not_run",
            "extensions were not refreshed because runner preflight failed",
        )),
        runners: Some(component_status(RUNNER_PREFLIGHT_FAILED, &summary)),
        partial: true,
        runner_convergence: Some(RunnerConvergenceDisposition::Partial),
        message,
        restart_required: false,
        extensions_updated: Vec::new(),
        extensions_skipped: Vec::new(),
        extension_skips: Vec::new(),
        runners_updated: Vec::new(),
        runners_skipped,
        extensions_unrefreshed: Vec::new(),
        services_restarted: Vec::new(),
        services_pending_restart: Vec::new(),
        operation_id: None,
        release_prefetch: None,
    }
}

fn extension_preflight_failure_result(
    install_method: InstallMethod,
    previous_version: String,
    previous_build_identity: Option<String>,
    candidate_version: &str,
    extension_blockers: Vec<ExtensionPreflightBlocker>,
) -> UpgradeResult {
    let message = format!(
        "extension_preflight_failed: {} extension(s) cannot be safely refreshed ({}); controller was not updated",
        extension_blockers.len(),
        extension_blockers
            .iter()
            .map(|blocker| format!("{}: {}", blocker.extension_id, blocker.classification))
            .collect::<Vec<_>>()
            .join(", ")
    );
    UpgradeResult {
        command: "upgrade".to_string(),
        token_source: crate::upgrade::github_api::token_source(),
        install_method,
        new_version: Some(previous_version.clone()),
        previous_version,
        previous_build_identity,
        new_build_identity: None,
        source_revision: None,
        upgraded: false,
        outcome: Some("extension_preflight_failed".to_string()),
        preflight: Some(UpgradePreflight {
            candidate_version: candidate_version.to_string(),
            extension_blockers,
        }),
        controller: Some(component_status(
            "extension_preflight_failed",
            "controller was not updated because extension preflight failed",
        )),
        extensions: Some(component_status(
            "extension_preflight_failed",
            "one or more installed extensions cannot be safely refreshed",
        )),
        runners: Some(component_status(
            "not_run",
            "runner convergence was not attempted because extension preflight failed",
        )),
        partial: true,
        runner_convergence: None,
        message,
        restart_required: false,
        extensions_updated: Vec::new(),
        extensions_skipped: Vec::new(),
        extension_skips: Vec::new(),
        runners_updated: Vec::new(),
        runners_skipped: Vec::new(),
        extensions_unrefreshed: Vec::new(),
        services_restarted: Vec::new(),
        services_pending_restart: Vec::new(),
        operation_id: None,
        release_prefetch: None,
    }
}

/// Check deterministic local extension conditions before the controller swap.
/// Network refresh, setup, and runner convergence remain in their established
/// phases; this gate only rejects failures that cannot be repaired by a retry.
fn preflight_extensions_for_upgrade(candidate_version: &str) -> Vec<ExtensionPreflightBlocker> {
    discover_extensions_for_version(candidate_version)
        .into_iter()
        .filter_map(|discovered| {
            let (extension_id, source_path) = match discovered {
                DiscoveredExtension::Valid(manifest) => {
                    (manifest.id, PathBuf::from(manifest.extension_path?))
                }
                // The candidate satisfies the manifest's requirement. Defer
                // schema judgment, but still check the linked source below.
                DiscoveredExtension::Invalid(failure)
                    if failure.category == "manifest_schema_deferred" =>
                {
                    (failure.id, failure.path)
                }
                DiscoveredExtension::Invalid(failure) => {
                    // Missing manifests and dangling links are reported as
                    // warnings after the swap instead of blocking it (#17835).
                    if is_orphan_extension_entry(&failure.category) {
                        return None;
                    }
                    let extension_id = failure.id;
                    let recovery_command = if failure.category == "controller_version_incompatible"
                    {
                        "homeboy upgrade --skip-extensions".to_string()
                    } else {
                        format!("homeboy extension show {extension_id}")
                    };
                    return Some(ExtensionPreflightBlocker {
                        extension_id,
                        classification: failure.category,
                        detail: failure.diagnostic,
                        recovery_command,
                    });
                }
            };
            if homeboy_core::extension::catalog::is_extension_linked(&extension_id) {
                linked_extension_source_blocker(&extension_id, &source_path)
            } else {
                None
            }
        })
        .collect()
}

fn is_orphan_extension_entry(category: &str) -> bool {
    matches!(category, "target_missing" | "manifest_missing")
}

fn orphan_extension_warnings() -> Vec<ExtensionUpgradeSkip> {
    discover_extensions()
        .into_iter()
        .filter_map(|discovered| match discovered {
            DiscoveredExtension::Invalid(failure) if failure.category == "target_missing" => {
                let extension_id = failure.id;
                Some(ExtensionUpgradeSkip {
                    reason: "WARNING: linked target is missing; relink or uninstall this extension"
                        .to_string(),
                    recovery_commands: vec![
                        format!("homeboy extension relink {extension_id} <path>"),
                        format!("homeboy extension uninstall {extension_id}"),
                    ],
                    extension_id,
                })
            }
            DiscoveredExtension::Invalid(failure) if failure.category == "manifest_missing" => {
                Some(ExtensionUpgradeSkip {
                    reason: "WARNING: directory has no extension manifest and no installed extension owns it; remove it".to_string(),
                    recovery_commands: vec![format!("rm -r {}", failure.path.display())],
                    extension_id: failure.id,
                })
            }
            _ => None,
        })
        .collect()
}

/// A linked extension is refreshable from either a Git checkout or Homeboy's
/// registered durable source. Canonical paths make moved config roots and
/// symlinked source roots deterministic while rejecting links that escape the
/// registered extension workspace.
fn linked_extension_source_blocker(
    extension_id: &str,
    extension_path: &Path,
) -> Option<ExtensionPreflightBlocker> {
    if git::get_git_root(&extension_path.to_string_lossy()).is_ok() {
        return None;
    }

    let registered_root = homeboy_core::paths::extension_source_root(extension_id)
        .ok()
        .and_then(|root| root.canonicalize().ok());
    let source_path = extension_path.canonicalize().ok();
    let is_registered_source = matches!(
        (registered_root.as_deref(), source_path.as_deref()),
        (Some(root), Some(source)) if source.starts_with(root)
    );
    if is_registered_source
        && homeboy_core::extension::lifecycle::read_source_revision(extension_id).is_some()
    {
        return None;
    }

    let (classification, detail) = if source_path.is_none() {
        (
            "linked_source_missing",
            "linked extension source cannot be resolved",
        )
    } else if registered_root.is_none() {
        (
            "linked_source_root_unrecognized",
            "linked extension source is not registered in the local extension workspace",
        )
    } else if !is_registered_source {
        (
            "linked_source_root_unrecognized",
            "linked extension source escapes its registered local extension workspace",
        )
    } else {
        (
            "linked_source_revision_missing",
            "registered linked extension source has no resolvable installed revision",
        )
    };
    Some(ExtensionPreflightBlocker {
        extension_id: extension_id.to_string(),
        classification: classification.to_string(),
        detail: format!("{detail}: {}", extension_path.display()),
        recovery_command: format!("homeboy extension relink {extension_id} <path>"),
    })
}

fn upgrade_outcome(
    success: bool,
    runner_disposition: RunnerConvergenceDisposition,
) -> &'static str {
    if success && runner_disposition == RunnerConvergenceDisposition::Partial {
        "controller_updated_runner_failed"
    } else if success {
        "controller_updated"
    } else {
        "controller_update_failed"
    }
}

fn source_upgrade_bypasses_release_gate(decision: Option<SourceUpgradeDecision>) -> bool {
    decision.is_some_and(SourceUpgradeDecision::upgrades)
}

fn controller_replacement_proceeds(
    force: bool,
    source_decision: Option<SourceUpgradeDecision>,
    release_update_available: bool,
) -> bool {
    force || source_upgrade_bypasses_release_gate(source_decision) || release_update_available
}

/// A pinned release is an explicit instruction, including an explicit move to
/// an older release. Treating it like `--force` at the release gate is what
/// makes `--version <TAG>` mean anything: otherwise pinning a release that is
/// not newer than the running one reports "already at latest" and installs
/// nothing (#11750).
fn controller_replacement_is_deliberate(force: bool, pinned_version: Option<&str>) -> bool {
    force || pinned_version.is_some()
}

/// A published release pin identifies the binary transport when the operator
/// leaves method selection implicit. Explicit methods remain authoritative so
/// incompatible combinations reach validation and fail closed.
fn resolve_install_method<F>(
    method_override: Option<InstallMethod>,
    pinned_version: Option<&str>,
    detect: F,
) -> (InstallMethod, bool)
where
    F: FnOnce() -> InstallMethod,
{
    match method_override {
        Some(method) => (method, false),
        None if pinned_version.is_some() => (InstallMethod::Binary, true),
        None => (detect(), false),
    }
}

/// `--version` pins a published *release asset*, so it is only meaningful for
/// the install method that downloads one. Silently ignoring it for a source or
/// Homebrew install would be the same class of defect as the 404: the operator
/// asks for one release and gets another.
fn validate_pinned_version(pinned_version: Option<&str>, method: InstallMethod) -> Result<()> {
    let Some(requested) = pinned_version else {
        return Ok(());
    };
    if method == InstallMethod::Binary {
        return Ok(());
    }

    Err(Error::validation_invalid_argument(
        "version",
        format!(
            "--version pins a published release asset, which the {} install method does not download",
            method.as_str()
        ),
        Some(requested.to_string()),
        None,
    )
    .with_hint(format!(
        "Pin a release binary explicitly with: homeboy upgrade --method binary --version {requested}"
    ))
    .with_hint("Source installs converge on a checkout, not a release: homeboy upgrade --method source --source-path <PATH>"))
}

fn pinned_version_scope_error(problem: &str) -> Error {
    Error::validation_invalid_argument("version", problem, None, None)
        .with_hint("Drop --version, or run the controller upgrade without --runner-only.")
}

/// Decide which published release a binary upgrade installs.
///
/// Without a pin this is the newest release that ships an asset for the running
/// target — not simply the newest release. A release published without this
/// platform's asset used to make `upgrade` 404 with no way past it (#11750);
/// falling back one release is the difference between a stuck controller and a
/// controller five minor versions ahead.
fn resolve_binary_release(
    releases: &[ReleaseEntry],
    pinned_version: Option<&str>,
) -> Result<SelectedRelease> {
    let target = release_catalog::running_target_triple();

    if let Some(requested) = pinned_version {
        return resolve_pinned_release(releases, requested, target);
    }

    let selection = release_catalog::select_installable(releases, target);
    let Some(installable) = selection.installable.clone() else {
        return Err(no_installable_release_error(&selection, target));
    };

    match target {
        Some(target) => {
            if let Some(notice) = selection.upgrade_fallback_notice(target) {
                homeboy_core::log_status!("upgrade", "{}", notice);
            }
        }
        None => warn_unverified_target(),
    }

    Ok(SelectedRelease::new(installable, target))
}

fn resolve_pinned_release(
    releases: &[ReleaseEntry],
    requested: &str,
    target: Option<&str>,
) -> Result<SelectedRelease> {
    let Some(release) = release_catalog::find_release(releases, requested) else {
        return Err(Error::validation_invalid_argument(
            "version",
            format!("No published Homeboy release matches {requested}"),
            Some(requested.to_string()),
            Some(release_catalog::installable_tags(releases, target, 5)),
        )
        .with_hint(
            "Releases are tagged `v<major>.<minor>.<patch>`; both `v0.332.0` and `0.332.0` are accepted.",
        )
        .with_hint("List what can be installed here with: homeboy upgrade --check"));
    };

    match target {
        Some(target) => {
            if release_catalog::release_installs_on(releases, requested, Some(target))
                == Some(false)
            {
                return Err(Error::validation_invalid_argument(
                    "version",
                    format!("Release {} ships no {target} asset", release.tag),
                    Some(release.tag.clone()),
                    Some(release_catalog::installable_tags(releases, Some(target), 5)),
                )
                .with_hint(format!(
                    "Looked for asset: {}",
                    release_catalog::asset_archive_name(target)
                ))
                .with_hint("Pin one of the releases listed above, or build from source with: homeboy upgrade --method source --source-path <PATH>"));
            }
        }
        None => warn_unverified_target(),
    }

    Ok(SelectedRelease::new(release, target))
}

/// An undetermined running target is reported, not guessed. Every downstream
/// message then says asset availability was *not verified*, instead of
/// implying a triple nobody established.
fn warn_unverified_target() {
    homeboy_core::log_status!(
        "upgrade",
        "The running target triple could not be determined ({}); release asset availability was not verified.",
        release_catalog::running_platform_description()
    );
}

fn no_installable_release_error(selection: &InstallableSelection, target: Option<&str>) -> Error {
    let newest = selection
        .newest
        .as_ref()
        .map(|release| release.tag.clone())
        .unwrap_or_else(|| "none published".to_string());
    let described = target
        .map(str::to_string)
        .unwrap_or_else(release_catalog::running_platform_description);

    Error::internal_unexpected(format!(
        "no published Homeboy release ships an installable asset for {described} (newest release: {newest})"
    ))
    .with_hint("Inspect what this platform can install with: homeboy upgrade --check")
    .with_hint("Build from source instead with: homeboy upgrade --method source --source-path <PATH>")
}

/// Upgrade only explicitly selected runners without promoting the controller.
/// Runners converge to the initiating controller release through managed refresh.
fn run_targeted_runner_upgrade(
    method_override: Option<InstallMethod>,
    runner_targets: &[String],
    skip_extensions: bool,
) -> Result<UpgradeResult> {
    let previous_version = current_version().to_string();
    let previous_build_identity = build_identity::current().display;
    let install_method = method_override.unwrap_or_else(detect_install_method);
    if install_method == InstallMethod::Unknown {
        return Err(Error::validation_invalid_argument(
            "install_method",
            "Could not detect installation method",
            None,
            None,
        )
        .with_hint("Use a released controller to upgrade runners; use runner dev-sync for unreleased builds."));
    }
    let extensions = if skip_extensions {
        Vec::new()
    } else {
        installed_extension_catalog()
    };
    let (runners_updated, runners_skipped) = super::with_runner_upgrade(|provider| {
        provider.upgrade_configured_runners(
            Some(&previous_build_identity),
            runner_targets,
            &extensions,
            !skip_extensions,
            None,
        )
    })?;

    Ok(UpgradeResult {
        command: "upgrade".to_string(),
        token_source: crate::upgrade::github_api::token_source(),
        install_method,
        previous_version: previous_version.clone(),
        new_version: Some(previous_version.clone()),
        previous_build_identity: Some(previous_build_identity.clone()),
        new_build_identity: Some(previous_build_identity),
        source_revision: None,
        upgraded: false,
        outcome: Some("runner_only".to_string()),
        preflight: None,
        controller: Some(component_status(
            "unchanged",
            "targeted runner operation did not promote controller",
        )),
        extensions: Some(component_status(
            "skipped",
            "controller extensions were not refreshed",
        )),
        runners: Some(runner_component_status(
            runner_convergence_disposition(
                false,
                &runners_updated,
                &runners_skipped,
                Some(previous_version.as_str()),
            ),
            &runners_updated,
            &runners_skipped,
            false,
        )),
        partial: runner_convergence_failed(
            &runners_updated,
            &runners_skipped,
            Some(previous_version.as_str()),
        ),
        // Targeted runner upgrade always attempts convergence (never skipped).
        runner_convergence: Some(runner_convergence_disposition(
            false,
            &runners_updated,
            &runners_skipped,
            Some(previous_version.as_str()),
        )),
        message: targeted_runner_message(
            &previous_version,
            runner_targets,
            &runners_updated,
            &runners_skipped,
        ),
        restart_required: false,
        extensions_updated: Vec::new(),
        extensions_skipped: Vec::new(),
        extension_skips: Vec::new(),
        runners_updated,
        runners_skipped,
        extensions_unrefreshed: Vec::new(),
        services_restarted: Vec::new(),
        services_pending_restart: Vec::new(),
        operation_id: None,
        release_prefetch: None,
    })
}

fn component_status(status: &str, summary: &str) -> UpgradeComponentStatus {
    UpgradeComponentStatus {
        status: status.to_string(),
        summary: summary.to_string(),
    }
}

fn superseded_extension_status() -> UpgradeComponentStatus {
    component_status(
        "not_run",
        "extension evidence was invalidated after controller supersession",
    )
}

fn superseded_runner_status() -> UpgradeComponentStatus {
    component_status(
        "not_run",
        "runner evidence was invalidated after controller supersession",
    )
}

fn superseded_completion_message(active_identity: Option<&str>) -> String {
    match active_identity {
        Some(identity) => format!(
            "Controller operation was superseded by active build {identity}; extension and runner evidence was invalidated"
        ),
        None => "Controller operation was superseded; extension and runner evidence was invalidated"
            .to_string(),
    }
}

fn invalidate_superseded_evidence(result: &mut UpgradeResult) {
    result.extensions = Some(superseded_extension_status());
    result.runners = Some(superseded_runner_status());
    result.partial = false;
    result.runner_convergence = Some(RunnerConvergenceDisposition::Skipped);
    result.message = superseded_completion_message(result.new_build_identity.as_deref());
    result.extensions_updated.clear();
    result.extensions_skipped.clear();
    result.extension_skips.clear();
    result.extensions_unrefreshed.clear();
    result.runners_updated.clear();
    result.runners_skipped.clear();
}

/// Converge configured runners under the policy of the controller this
/// upgrade installed. When this process is the build being replaced, its own
/// runner selection and convergence rules are a release stale, so the
/// installed binary runs the runner phase (`upgrade --runner-only`) and its
/// structured entries are reported here (#20126). A controller that cannot
/// run that phase falls back to converging from this process.
fn upgrade_configured_runners_as_installed_controller(
    installed_identity: Option<&str>,
    runner_targets: &[String],
    extension_updates: &[ExtensionUpgradeEntry],
    skip_extensions: bool,
) -> Result<(Vec<RunnerUpgradeEntry>, Vec<RunnerUpgradeEntry>)> {
    if installed_controller_differs(installed_identity) {
        match active_binary_path()
            .map_err(|error| error.message)
            .and_then(|binary| installed_controller_runner_phase(&binary, runner_targets, skip_extensions))
        {
            Ok(entries) => return Ok(entries),
            Err(reason) => homeboy_core::log_status!(
                "upgrade",
                "Installed controller did not run the runner phase ({reason}); converging runners from this process"
            ),
        }
    }
    super::with_runner_upgrade(|p| {
        p.upgrade_configured_runners(
            installed_identity,
            runner_targets,
            extension_updates,
            !skip_extensions,
            None,
        )
    })
}

fn installed_controller_runner_phase(
    binary: &Path,
    runner_targets: &[String],
    skip_extensions: bool,
) -> std::result::Result<(Vec<RunnerUpgradeEntry>, Vec<RunnerUpgradeEntry>), String> {
    #[derive(serde::Deserialize)]
    struct RunnerPhase {
        outcome: Option<String>,
        #[serde(default)]
        runners_updated: Vec<RunnerUpgradeEntry>,
        #[serde(default)]
        runners_skipped: Vec<RunnerUpgradeEntry>,
    }
    let mut command = Command::new(binary);
    command.args(["upgrade", "--runner-only"]);
    if skip_extensions {
        command.arg("--skip-extensions");
    }
    for runner in runner_targets {
        command.args(["--upgrade-runner", runner]);
    }
    installed_controller_phase_result(command, "runner-phase", |data: RunnerPhase| {
        if data.outcome.as_deref() != Some("runner_only") {
            return Err("expected runner_only outcome");
        }
        Ok((data.runners_updated, data.runners_skipped))
    })
}

fn installed_controller_differs(installed_identity: Option<&str>) -> bool {
    installed_identity
        .is_some_and(|identity| !build_identity::same_build(identity, &current_build_version()))
}

fn installed_controller_phase_result<D: serde::de::DeserializeOwned, T>(
    mut command: Command,
    phase: &str,
    adopt: impl FnOnce(D) -> std::result::Result<T, &'static str>,
) -> std::result::Result<T, String> {
    #[derive(serde::Deserialize)]
    struct Envelope<D> {
        data: D,
    }

    // Progress streams to the operator; stdout carries the result. A valid
    // result can describe partial success, independent of the exit status.
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("could not start {command:?}: {error}"))?;
    serde_json::from_slice::<Envelope<D>>(&output.stdout)
        .map_err(|error| error.to_string())
        .and_then(|envelope| adopt(envelope.data).map_err(str::to_owned))
        .map_err(|reason| {
            format!(
                "{command:?} exited {} without a valid {phase} result: {reason}",
                output.status
            )
        })
}

fn refresh_configured_runners_with_progress<T>(
    operation: &UpgradeOperation,
    refresh: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let operation_id = operation.id().map(str::to_string);
    let progress_failure = std::sync::Mutex::new(None);
    let result = run_with_upgrade_heartbeats(
        UPGRADE_PROGRESS_HEARTBEAT_INTERVAL,
        |elapsed| {
            let progress = super::runner_convergence_progress();
            let reported = if let Some(run_id) = operation_id.as_deref() {
                persist_runner_progress(run_id, elapsed, progress.as_ref())
            } else {
                upgrade_phase(&super::operation::upgrade_runner_progress_message(
                    elapsed,
                    progress.as_ref(),
                ));
                Ok(())
            };
            if let Err(error) = reported {
                let mut failure = progress_failure
                    .lock()
                    .expect("record runner progress failure");
                if failure.is_none() {
                    *failure = Some(error);
                }
            }
        },
        refresh,
    );
    if let Some(error) = progress_failure
        .into_inner()
        .expect("runner progress failures are not poisoned")
    {
        return Err(error);
    }
    result
}

const DIRTY_LINKED_PREFIX: &str = "Linked extension source repo has uncommitted changes";

fn is_dirty_linked_skip(skip: &ExtensionUpgradeSkip) -> bool {
    skip.reason.starts_with(DIRTY_LINKED_PREFIX)
}

fn dirty_linked_summary(skips: &[&ExtensionUpgradeSkip]) -> String {
    let ids = skips
        .iter()
        .map(|skip| skip.extension_id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let remedy_id = skips
        .first()
        .map(|skip| skip.extension_id.as_str())
        .unwrap_or("<id>");
    format!(
        "dirty linked checkout reported once ({ids}): Linked extension source repo has uncommitted changes. remedy: homeboy extension update {remedy_id} --force"
    )
}

fn extension_component_status(
    attempted: bool,
    skipped_by_flag: bool,
    updated: &[ExtensionUpgradeEntry],
    skipped: &[ExtensionUpgradeSkip],
) -> UpgradeComponentStatus {
    let blocking = skipped
        .iter()
        .filter(|skip| {
            !is_dirty_linked_skip(skip) && !skip.reason.starts_with(lifecycle::OPERATOR_PIN_PREFIX)
        })
        .collect::<Vec<_>>();
    let dirty = skipped
        .iter()
        .filter(|skip| is_dirty_linked_skip(skip))
        .collect::<Vec<_>>();
    let status = if skipped_by_flag {
        "skipped"
    } else if !attempted {
        "not_run"
    } else if blocking.is_empty() {
        if dirty.is_empty() {
            "completed"
        } else {
            "skipped"
        }
    } else {
        "partial"
    };
    // A dirty linked checkout is one operator notice with its remedy. It must
    // not turn the upgrade into a silent partial. Real skips still name each
    // failure so a `partial` outcome stays self-explanatory (#12181).
    let summary = if blocking.is_empty() && !dirty.is_empty() {
        dirty_linked_summary(&dirty)
    } else if skipped.is_empty() {
        format!("{} updated, {} skipped", updated.len(), skipped.len())
    } else {
        let mut detail = skipped
            .iter()
            .filter(|skip| !is_dirty_linked_skip(skip))
            .map(|skip| format!("{}: {}", skip.extension_id, skip.reason))
            .collect::<Vec<_>>();
        if !dirty.is_empty() {
            detail.push(dirty_linked_summary(&dirty));
        }
        format!(
            "{} updated, {} skipped ({})",
            updated.len(),
            skipped.len(),
            detail.join("; ")
        )
    };
    component_status(status, &summary)
}

fn runner_component_status(
    disposition: RunnerConvergenceDisposition,
    updated: &[RunnerUpgradeEntry],
    skipped: &[RunnerUpgradeEntry],
    blocked_by_controller: bool,
) -> UpgradeComponentStatus {
    if blocked_by_controller {
        return component_status(
            "not_run",
            "controller installation prevented runner convergence",
        );
    }
    let status = match disposition {
        RunnerConvergenceDisposition::Converged => "converged",
        RunnerConvergenceDisposition::Partial => "partial",
        RunnerConvergenceDisposition::Skipped => "skipped",
    };
    component_status(
        status,
        &format!(
            "{} converged, {} require repair",
            updated.len(),
            skipped.len()
        ),
    )
}

fn runner_convergence_failed(
    updated: &[RunnerUpgradeEntry],
    skipped: &[RunnerUpgradeEntry],
    controller_version: Option<&str>,
) -> bool {
    updated.iter().chain(skipped).any(|runner| {
        !runner.success
            || controller_version
                .is_some_and(|version| runner.new_version.as_deref() != Some(version))
    })
}

/// Classify runner convergence from explicit runner selection and evidence.
///
/// Distinguishes an explicit skip, verified convergence, and partial convergence, so the rendered message and structured
/// output never claim convergence that was not actually verified (#9842).
fn runner_convergence_disposition(
    convergence_skipped: bool,
    updated: &[RunnerUpgradeEntry],
    skipped: &[RunnerUpgradeEntry],
    controller_version: Option<&str>,
) -> RunnerConvergenceDisposition {
    if convergence_skipped {
        return RunnerConvergenceDisposition::Skipped;
    }
    if runner_convergence_failed(updated, skipped, controller_version) {
        return RunnerConvergenceDisposition::Partial;
    }
    RunnerConvergenceDisposition::Converged
}

/// Human clause appended to the upgrade banner when extensions were only
/// partially refreshed, so a real extension failure is prominent rather than a
/// passing count after a success banner (#12181). Empty when the extension
/// outcome is anything other than `partial` (deliberately skipped, not run,
/// completed).
fn extension_partial_clause(extensions: Option<&UpgradeComponentStatus>) -> String {
    match extensions.filter(|status| status.status == "partial") {
        Some(status) => format!(". EXTENSIONS PARTIAL: {}", status.summary),
        None => String::new(),
    }
}

fn upgrade_message(
    success: bool,
    new_version: Option<&str>,
    new_build_identity: Option<&str>,
    disposition: RunnerConvergenceDisposition,
    updated: &[RunnerUpgradeEntry],
    skipped: &[RunnerUpgradeEntry],
    extensions: Option<&UpgradeComponentStatus>,
) -> String {
    let controller = new_version.unwrap_or("unverified");
    let identity = new_build_identity
        .map(|identity| format!(" ({identity})"))
        .unwrap_or_default();
    let base = if disposition == RunnerConvergenceDisposition::Partial {
        format!(
            "PARTIAL: controller upgraded to {controller}{identity}, but {} selected configured runner(s) did not converge",
            updated.len() + skipped.len()
        )
    } else if success {
        // Report the runner disposition honestly: an explicit skip is never
        // rendered as convergence (#9842).
        let runner_clause = match disposition {
            RunnerConvergenceDisposition::Skipped => "runner convergence skipped",
            _ => "configured runners converged",
        };
        format!("Controller upgraded to {controller}{identity}; {runner_clause}")
    } else if new_version.is_some() {
        format!("Upgrade command completed but active controller is still {controller}")
    } else {
        "Upgrade command completed but active controller version could not be verified".to_string()
    };
    let clause = extension_partial_clause(extensions);
    if clause.is_empty() {
        base
    } else if base.ends_with('.') {
        // Avoid a doubled period when the base already ends in one.
        format!("{}{}", base.trim_end_matches('.'), clause)
    } else {
        format!("{base}{clause}")
    }
}

fn targeted_runner_message(
    controller_version: &str,
    runner_targets: &[String],
    updated: &[RunnerUpgradeEntry],
    skipped: &[RunnerUpgradeEntry],
) -> String {
    let next = format!(
        "homeboy upgrade --force{}",
        runner_targets
            .iter()
            .map(|runner| format!(" --upgrade-runner {runner}"))
            .collect::<String>()
    );
    let prefix = "TARGETED RUNNER SCOPE: selected runners refreshed without promoting the initiating controller";
    if runner_convergence_failed(updated, skipped, Some(controller_version)) {
        format!("PARTIAL: {prefix}; controller remains {controller_version}. Next convergence command: {next}")
    } else {
        format!("{prefix}; controller remains {controller_version}. To promote controller and reconverge: {next}")
    }
}

/// Read extension provenance without refreshing local extension sources. Entries
/// lacking a reproducible URL or revision are forwarded as unrefreshable so the
/// runner can report that condition explicitly.
fn installed_extension_catalog() -> Vec<ExtensionUpgradeEntry> {
    installed_extension_catalog_for(&homeboy_core::extension::catalog::available_extension_ids())
}

fn installed_extension_catalog_for(extension_ids: &[String]) -> Vec<ExtensionUpgradeEntry> {
    extension_ids
        .iter()
        .cloned()
        .map(
            |extension_id| match homeboy_core::extension::catalog::load_extension(&extension_id) {
                Ok(manifest) => {
                    let (source_url, update_note) =
                        match lifecycle::source_metadata::resolve_source_url_read_only(&extension_id)
                        {
                            Ok(source_url) if is_git_url(&source_url) => {
                                (Some(source_url), None)
                            }
                            Ok(source_url) => (
                                None,
                                Some(format!(
                                    "unrefreshable extension provenance: local source `{source_url}` cannot be materialized on a runner"
                                )),
                            ),
                            Err(err) => (
                                None,
                                Some(format!(
                                    "unrefreshable extension provenance: {}",
                                    err.message
                                )),
                            ),
                        };
                    ExtensionUpgradeEntry {
                        extension_id: extension_id.clone(),
                        old_version: manifest.version.clone(),
                        new_version: manifest.version,
                        linked: homeboy_core::extension::catalog::is_extension_linked(&extension_id),
                        source_path: manifest.extension_path,
                        git_root: None,
                        source_url,
                        source_revision: homeboy_core::extension::lifecycle::read_source_revision(&extension_id),
                        source_update: homeboy_extension_contract::update_output::ExtensionSourceUpdate {
                            update_note,
                            ..Default::default()
                        },
                    }
                }
                Err(err) => ExtensionUpgradeEntry {
                    extension_id,
                    old_version: String::new(),
                    new_version: String::new(),
                    linked: false,
                    source_path: None,
                    git_root: None,
                    source_url: None,
                    source_revision: None,
                    source_update: homeboy_extension_contract::update_output::ExtensionSourceUpdate {
                        update_note: Some(format!(
                            "unrefreshable extension manifest: {}",
                            err.message
                        )),
                        ..Default::default()
                    },
                },
            },
        )
        .collect()
}

// Upgrade output must remain visible when a controller captures stdout/stderr.
// `homeboy_core::log_status!` intentionally only writes to an interactive terminal.
fn upgrade_phase(phase: &str) {
    super::operation::emit_upgrade_phase(phase);
}

/// Restart declared binary-resident services after a successful binary swap.
///
/// Returns `(restarted, pending)`. When the swap did not succeed there is no
/// new binary to load, so nothing is restarted. When `skip_services` is set,
/// every declared service is reported as pending with its recovery command.
fn restart_resident_services_after_swap(
    swap_succeeded: bool,
    skip_services: bool,
) -> (Vec<ServiceRestartEntry>, Vec<ServiceRestartEntry>) {
    if !swap_succeeded {
        return (Vec::new(), Vec::new());
    }

    let resident_services = defaults::load_config().resident_services;
    if resident_services.is_empty() {
        return (Vec::new(), Vec::new());
    }

    if skip_services {
        let pending = services::pending_when_skipped(&resident_services);
        warn_pending_resident_services(&pending);
        return (Vec::new(), pending);
    }

    homeboy_core::log_status!(
        "upgrade",
        "Restarting {} binary-resident service(s) to load the new binary...",
        resident_services.len()
    );

    let (restarted, pending) =
        services::restart_resident_services(&resident_services, services::run_restart_command);

    for entry in &restarted {
        homeboy_core::log_status!("upgrade", "  {} restarted", entry.service_id);
    }
    warn_pending_resident_services(&pending);

    (restarted, pending)
}

fn restart_resident_services_after_reconciliation(
    completion_superseded: bool,
    restart: impl FnOnce() -> (Vec<ServiceRestartEntry>, Vec<ServiceRestartEntry>),
) -> (Vec<ServiceRestartEntry>, Vec<ServiceRestartEntry>) {
    if completion_superseded {
        (Vec::new(), Vec::new())
    } else {
        restart()
    }
}

const INSTALLED_DAEMON_START_WAIT: Duration = Duration::from_secs(45);

/// A local daemon is controller-owned runtime state even though it is not a
/// configured resident service. Do this after reconciliation so a contender
/// cannot cause this invocation to rotate a daemon for a controller it did not
/// promote.
///
/// After an on-disk swap this process can still be the previous generation.
/// In-process `daemon ensure-running` then admits against that generation and reports a
/// Lab Cook timeout for a daemon that already matches the installed binary.
/// Returns whether a managed peer is serving the store instead of a local daemon.
fn converge_resident_daemon_after_controller_reconciliation(
    completion: &ControllerCompletionIdentity,
) -> Result<bool> {
    #[cfg(test)]
    if TEST_SKIP_DAEMON_CONVERGENCE.get() {
        return Ok(false);
    }
    if completion.superseded {
        return Ok(false);
    }
    let Some(installed_identity) = completion.build_identity.as_deref() else {
        return homeboy_core::daemon::converge_current_build_daemon().map(|()| false);
    };
    let invoking = build_identity::current().display;
    let status = homeboy_core::daemon::read_status()?;
    let daemon_identity = status
        .state
        .as_ref()
        .map(|state| state.build_identity.display.as_str())
        .or(status.freshness.daemon_build_identity.as_deref());
    match promoted_daemon_start(
        &invoking,
        installed_identity,
        status.running,
        daemon_identity,
        status.freshness.lease_id.as_deref().is_some(),
        homeboy_core::daemon::managed_store_peer,
    ) {
        PromotedDaemonStart::InProcess => {
            homeboy_core::daemon::converge_current_build_daemon()?;
        }
        PromotedDaemonStart::AlreadyInstalled => {}
        PromotedDaemonStart::ServedByManagedPeer => return Ok(true),
        PromotedDaemonStart::MissingLease => {
            return Err(upgrade_daemon_start_error(
                "the stale resident daemon has no exact lease identity to stop safely",
            ));
        }
        PromotedDaemonStart::InstalledBinary => {
            start_installed_daemon(installed_identity, None)?;
        }
        PromotedDaemonStart::RestartInstalledBinary => {
            start_installed_daemon(installed_identity, status.freshness.lease_id.as_deref())?;
        }
    }
    Ok(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromotedDaemonStart {
    InProcess,
    AlreadyInstalled,
    ServedByManagedPeer,
    InstalledBinary,
    RestartInstalledBinary,
    MissingLease,
}

fn promoted_daemon_start(
    invoking_identity: &str,
    installed_identity: &str,
    daemon_running: bool,
    daemon_identity: Option<&str>,
    has_lease: bool,
    managed_store_peer: impl FnOnce() -> Option<String>,
) -> PromotedDaemonStart {
    if !daemon_running && managed_store_peer().is_some() {
        return PromotedDaemonStart::ServedByManagedPeer;
    }
    if invoking_identity == installed_identity
        && (!daemon_running || daemon_identity == Some(installed_identity))
    {
        return PromotedDaemonStart::InProcess;
    }
    if !daemon_running {
        return PromotedDaemonStart::InstalledBinary;
    }
    if daemon_identity == Some(installed_identity) {
        return PromotedDaemonStart::AlreadyInstalled;
    }
    if !has_lease {
        PromotedDaemonStart::MissingLease
    } else {
        PromotedDaemonStart::RestartInstalledBinary
    }
}

fn upgrade_daemon_start_error(cause: &str) -> Error {
    let command = homeboy_core::daemon::recovery_actions::ensure_running().render_command();
    let mut error = Error::validation_invalid_argument(
        "daemon_build_identity",
        format!(
            "controller upgrade left a resident daemon that did not converge to the installed binary: {cause}"
        ),
        None,
        Some(vec![format!("Run: {command}")]),
    );
    error.details["recovery_command"] = serde_json::Value::String(command);
    error
}

/// Start the installed controller, first requesting stop of the exact resident
/// lease when supplied. Startup recovery resumes that lease's interrupted work.
pub fn start_installed_daemon(
    installed_identity: &str,
    stop_lease_id: Option<&str>,
) -> Result<bool> {
    if let Some(lease_id) = stop_lease_id {
        // A service manager restarts its daemon from the binary it runs; a
        // `daemon ensure-running` here would race that restart for the owner lock and
        // crash-loop the unit (#17387). Stop it and wait for the new build.
        let status = homeboy_core::daemon::read_status()?;
        if status
            .state
            .as_ref()
            .is_some_and(|state| state.lease_id == lease_id)
            && status.service_manager().is_some()
        {
            return homeboy_core::daemon::restart_service_managed(lease_id, |status| {
                status.reachable
                    && status
                        .state
                        .as_ref()
                        .is_some_and(|state| state.build_identity.display == installed_identity)
            })
            .map(|_| true)
            .map_err(|error| upgrade_daemon_start_error(&error.message));
        }
        // Never start beside a daemon whose exact lease could not be stopped.
        homeboy_core::daemon::stop_for_lease(lease_id)
            .map_err(|error| upgrade_daemon_start_error(&error.message))?;
    }
    let binary = active_binary_path()?;
    let mut command = Command::new(&binary);
    command.args(["daemon", "ensure-running"]);
    let output = command_output_with_timeout(
        &mut command,
        INSTALLED_DAEMON_START_WAIT,
        "installed controller daemon ensure-running",
    )?;
    if !output.status.success() {
        let redaction = homeboy_core::redaction::RedactionPolicy::default();
        let mut cause = format!("daemon ensure-running failed ({})", output.status);
        for (stream, bytes) in [("stderr", output.stderr), ("stdout", output.stdout)] {
            let text = String::from_utf8_lossy(&bytes);
            if !text.trim().is_empty() {
                // Redact before truncating so a cut cannot expose part of a secret.
                let redacted = match serde_json::from_str(text.trim()) {
                    Ok(value) => redaction.redact_json(&value).to_string(),
                    Err(_) => redaction.redact_env_value(text.trim()),
                };
                let excerpt = homeboy_engine_primitives::text::truncate_bytes(&redacted, 1024, "…");
                cause.push_str(&format!("; {stream}: {excerpt}"));
            }
        }
        return Err(Error::internal_unexpected(format!(
            "installed controller {cause}"
        )));
    }
    if !installed_daemon_matches(installed_identity) {
        return Err(Error::internal_unexpected(format!(
            "installed controller daemon ensure-running returned {} without admitting a lease for the promoted binary",
            output.status
        )));
    }
    Ok(true)
}

fn installed_daemon_matches(installed_identity: &str) -> bool {
    homeboy_core::daemon::read_status().is_ok_and(|status| {
        status.running
            && status.reachable
            && status
                .state
                .as_ref()
                .is_some_and(|state| state.build_identity.display == installed_identity)
    })
}

/// Report a stale runner service hosted on this machine without restarting it.
/// Report the explicit controller-side refresh that can converge it (#18550).
fn report_host_runner_service(result: &mut UpgradeResult, served_by_managed_peer: bool) {
    if !served_by_managed_peer
        && result.runner_convergence != Some(RunnerConvergenceDisposition::Skipped)
    {
        return;
    }
    let Some(version) = result.new_version.as_deref() else {
        return;
    };
    let pending = super::with_runner_upgrade(|provider| {
        provider.host_runner_service_pending_restart(version)
    });
    if pending.is_empty() {
        return;
    }
    warn_pending_resident_services(&pending);
    let units: Vec<_> = pending
        .iter()
        .map(|entry| entry.service_id.as_str())
        .collect();
    result.message = format!(
        "{}. HOST RUNNER SERVICE PENDING: {} not on {version}; run `{}` on its controller",
        result.message.trim_end_matches('.'),
        units.join(", "),
        pending[0].restart_command,
    );
    result.services_pending_restart.extend(pending);
}

/// Surface declared resident services that still hold the old binary, with the
/// exact recovery command, instead of failing the upgrade silently.
fn warn_pending_resident_services(pending: &[ServiceRestartEntry]) {
    for entry in pending {
        let detail = entry.detail.as_deref().unwrap_or("restart required");
        if entry.restart_command.is_empty() {
            homeboy_core::log_status!(
                "upgrade",
                "  WARNING: {} not restarted ({})",
                entry.service_id,
                detail,
            );
        } else {
            homeboy_core::log_status!(
                "upgrade",
                "  WARNING: {} not restarted ({}). Run: {}",
                entry.service_id,
                detail,
                entry.restart_command,
            );
        }
    }
}

fn source_upgrade_path_for_method(
    install_method: InstallMethod,
    source_path: Option<&Path>,
) -> Result<Option<PathBuf>> {
    if install_method == InstallMethod::Source {
        return resolve_source_workspace(source_path).map(Some);
    }

    Ok(source_path.map(Path::to_path_buf))
}

pub(crate) fn should_sync_after_upgrade(new_version: Option<&str>) -> bool {
    new_version.is_some()
}

#[derive(Debug, PartialEq, Eq)]
struct ControllerCompletionIdentity {
    superseded: bool,
    version: Option<String>,
    build_identity: Option<String>,
}

fn reconcile_controller_identity(
    active: Option<build_identity::BuildIdentity>,
    expected_build_identity: Option<&str>,
    expected_version: Option<&str>,
) -> Result<ControllerCompletionIdentity> {
    let active = active.ok_or_else(|| {
        Error::internal_unexpected(
            "active controller identity is unavailable after synchronized refresh",
        )
        .with_hint("Retry after the PATH-active controller reports a readable build identity.")
    })?;
    let matches_expected = match expected_build_identity {
        Some(expected) => active.display == expected,
        None => expected_version.is_some_and(|expected| active.version == expected),
    };
    Ok(ControllerCompletionIdentity {
        superseded: !matches_expected,
        version: Some(active.version),
        build_identity: Some(active.display),
    })
}

fn observed_installed_controller_identity() -> Result<Option<build_identity::BuildIdentity>> {
    let target = active_binary_path()?;
    installed_target_build_identity_from_disk(&target)
}

fn controller_allows_extension_refresh(
    already_superseded: bool,
    completion: &ControllerCompletionIdentity,
) -> bool {
    !already_superseded && !completion.superseded
}

fn runner_completion_is_skipped(upgrade_completed: bool, completion_superseded: bool) -> bool {
    !upgrade_completed || completion_superseded
}

fn controller_replacement_required_after_discovery(
    source_noop: bool,
    deliberate: bool,
    source_decision: Option<SourceUpgradeDecision>,
    update_available: bool,
) -> bool {
    !source_noop && controller_replacement_proceeds(deliberate, source_decision, update_available)
}

fn complete_upgrade_operation(
    mut operation: UpgradeOperation,
    mut result: UpgradeResult,
) -> Result<UpgradeResult> {
    let operation_id = operation.id().map(str::to_string);
    result.operation_id = operation_id.clone();
    if let Err(mut error) = operation.finish_completed_durable(&result) {
        if let Some(operation_id) = operation_id {
            error.details["operation_id"] = serde_json::Value::String(operation_id);
        }
        return Err(error);
    }
    Ok(result)
}

fn finish_completed_under_selection(
    operation: &mut UpgradeOperation,
    result: &UpgradeResult,
    selection_guard: homeboy_core::runtime_promotion::RuntimeSelectionGuard,
) -> Result<()> {
    let terminal = match operation.finish_completed_durable(result) {
        Ok(()) => Ok(()),
        Err(completion_error) => {
            match operation.replace_pending_terminal_with_failure(&completion_error) {
                Ok(()) => Err(completion_error),
                Err(mut terminal_error) => {
                    terminal_error.details["completion_error"] = serde_json::json!({
                        "code": format!("{:?}", completion_error.code),
                        "message": completion_error.message,
                    });
                    Err(terminal_error)
                }
            }
        }
    };
    drop(selection_guard);
    terminal
}

fn acquire_controller_selection_guard(
    operation: &mut UpgradeOperation,
    operation_name: &str,
) -> Result<homeboy_core::runtime_promotion::RuntimeSelectionGuard> {
    let operation_id = operation
        .id()
        .ok_or_else(|| Error::internal_unexpected("controller selection requires an operation"))?
        .to_string();
    let guard = homeboy_core::runtime_promotion::protect_runtime_selection_waiting_with_status(
        operation_name,
        "active controller",
        homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
            status_command: format!("homeboy self status {operation_id}"),
            operation_id,
        },
        CONTROLLER_UPGRADE_PROMOTION_WAIT_TIMEOUT,
        |event| operation.record_promotion_wait(&event),
    )?;
    operation.clear_promotion_wait_durable()?;
    operation.take_persistence_error()?;
    Ok(guard)
}

fn acquire_controller_selection_guard_fast(
    operation: &mut UpgradeOperation,
    operation_name: &str,
) -> Result<homeboy_core::runtime_promotion::RuntimeSelectionGuard> {
    let operation_id = operation
        .id()
        .ok_or_else(|| Error::internal_unexpected("controller selection requires an operation"))?
        .to_string();
    let guard = homeboy_core::runtime_promotion::try_protect_runtime_selection_with_status(
        operation_name,
        "active controller",
        homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
            status_command: format!("homeboy self status {operation_id}"),
            operation_id,
        },
    )?;
    operation.clear_promotion_wait_durable()?;
    operation.take_persistence_error()?;
    Ok(guard)
}

#[cfg(test)]
mod runner_refresh_admission_tests {
    use super::*;

    #[test]
    fn configured_runner_progress_does_not_reserve_controller_mutation_admission() {
        homeboy_core::test_support::with_isolated_home(|home| {
            assert!(
                homeboy_core::paths::runtime_promotion_dir()
                    .unwrap()
                    .starts_with(home.path()),
                "admission fixtures must never use the operator's promotion root"
            );
            let operation = UpgradeOperation::start("homeboy upgrade");
            let admitted = std::cell::Cell::new(false);
            refresh_configured_runners_with_progress(&operation, || {
                let pin = homeboy_core::runtime_promotion::pin_cook_generation_waiting(
                    "unrelated-local-cook",
                    Duration::from_secs(2),
                    || false,
                    |_| {},
                )
                .expect("eligible local cook starts during delayed runner preparation");
                admitted.set(true);
                drop(pin);
                Ok(())
            })
            .expect("configured runner progress completes without a controller lease");
            assert!(admitted.get());
        });
    }
}

fn acquire_controller_upgrade_lease(
    operation: &mut UpgradeOperation,
    operation_name: &str,
) -> Result<homeboy_core::runtime_promotion::RuntimePromotionLease> {
    let lease = if let Some(operation_id) = operation.id().map(str::to_string) {
        let status_command = format!("homeboy self status {operation_id}");
        homeboy_core::runtime_promotion::acquire_waiting_for_target_with_status(
            operation_name,
            "active controller",
            homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
                operation_id,
                status_command,
            },
            CONTROLLER_UPGRADE_PROMOTION_WAIT_TIMEOUT,
            |event| operation.record_promotion_wait(&event),
        )?
    } else {
        homeboy_core::runtime_promotion::acquire_waiting_for_compatible(
            operation_name,
            "active controller",
            CONTROLLER_UPGRADE_PROMOTION_WAIT_TIMEOUT,
            |event| operation.record_promotion_wait(&event),
        )?
    };
    operation.clear_promotion_wait_durable()?;
    operation.take_persistence_error()?;
    Ok(lease)
}

fn installed_controller_extension_phase(
    binary: &Path,
) -> std::result::Result<(Vec<UpdateEntry>, Vec<UpdateSkippedEntry>), String> {
    #[derive(serde::Deserialize)]
    #[serde(tag = "command")]
    enum ExtensionPhase {
        #[serde(rename = "extension.update_all")]
        UpdateAll {
            updated: Vec<UpdateEntry>,
            skipped_details: Vec<UpdateSkippedEntry>,
        },
    }

    let mut command = Command::new(binary);
    command.args([
        "extension",
        "update",
        "--all",
        "--placement",
        "local",
        "--for-release",
    ]);
    installed_controller_phase_result(command, "extension-phase", |data| {
        let ExtensionPhase::UpdateAll {
            updated,
            skipped_details,
        } = data;
        Ok((updated, skipped_details))
    })
}

/// Refresh under the installed controller's policy while retaining durable upgrade progress.
fn refresh_installed_extensions(
    operation_id: Option<&str>,
    installed_identity: Option<&str>,
) -> Result<(Vec<ExtensionUpgradeEntry>, Vec<ExtensionUpgradeSkip>)> {
    let active = std::sync::Mutex::new(None::<(String, usize, usize, std::time::Instant)>);
    let progress_failure = std::sync::Mutex::new(None);
    let result = run_with_upgrade_heartbeats(
        UPGRADE_PROGRESS_HEARTBEAT_INTERVAL,
        |elapsed| {
            let active = active.lock().expect("extension progress is not poisoned");
            let progress = if let Some((id, current, total, started)) = active.as_ref() {
                report_extension_progress(operation_id, id, *current, *total, started.elapsed())
            } else {
                upgrade_phase(&format!(
                    "phase=refreshing_installed_extensions elapsed={}s",
                    elapsed.as_secs()
                ));
                operation_id.map_or(Ok(()), |id| persist_upgrade_heartbeat(id, elapsed))
            };
            if let Err(error) = progress {
                let mut failure = progress_failure.lock().expect("extension progress failure");
                if failure.is_none() {
                    *failure = Some(error);
                }
            }
        },
        || -> Result<_> {
            if installed_controller_differs(installed_identity) {
                match active_binary_path()
                    .map_err(|error| error.message)
                    .and_then(|binary| installed_controller_extension_phase(&binary))
                {
                    Ok(entries) => return Ok(entries),
                    Err(reason) => homeboy_core::log_status!(
                        "upgrade",
                        "Installed controller did not run the extension phase ({reason}); refreshing extensions from this process"
                    ),
                }
            }
            let progress = |id: &str, current, total| {
                if let Some(error) = progress_failure
                    .lock()
                    .expect("extension progress failure")
                    .take()
                {
                    return Err(error);
                }
                let mut active = active.lock().expect("extension progress is not poisoned");
                report_extension_progress(operation_id, id, current, total, Duration::ZERO)?;
                *active = Some((id.to_owned(), current, total, std::time::Instant::now()));
                Ok(())
            };
            let result = if installed_controller_differs(installed_identity) {
                lifecycle::update_all(false, progress)
            } else {
                lifecycle::update_all_for_release(false, false, progress)
            }?;
            Ok((result.updated, result.skipped_details))
        },
    );
    if let Some(error) = progress_failure
        .into_inner()
        .expect("extension progress failure")
    {
        return Err(error);
    }
    let (updated, skipped) = result?;
    let updated = updated
        .into_iter()
        .map(|entry| ExtensionUpgradeEntry {
            source_revision: lifecycle::read_source_revision(&entry.extension_id),
            extension_id: entry.extension_id,
            old_version: entry.old_version,
            new_version: entry.new_version,
            linked: entry.linked,
            source_path: entry.source_path,
            git_root: entry.git_root,
            source_url: entry.source_url,
            source_update: entry.source_update,
        })
        .collect();
    let skipped: Vec<_> = skipped.into_iter().map(extension_upgrade_skip).collect();
    let dirty = skipped
        .iter()
        .filter(|skip| is_dirty_linked_skip(skip))
        .collect::<Vec<_>>();
    if !dirty.is_empty() {
        upgrade_phase(&dirty_linked_summary(&dirty));
    }
    Ok((updated, skipped))
}

fn extension_upgrade_skip(entry: UpdateSkippedEntry) -> ExtensionUpgradeSkip {
    let force = if entry.reason.starts_with(DIRTY_LINKED_PREFIX) {
        " --force"
    } else {
        ""
    };
    ExtensionUpgradeSkip {
        recovery_commands: if entry.reason.starts_with(lifecycle::OPERATOR_PIN_PREFIX) {
            Vec::new()
        } else if entry
            .reason
            .starts_with(lifecycle::LINKED_SOURCE_DIVERGENCE_PREFIX)
        {
            entry.hints
        } else {
            vec![format!(
                "homeboy extension update {}{force}",
                entry.extension_id
            )]
        },
        extension_id: entry.extension_id,
        reason: if entry
            .reason
            .starts_with(lifecycle::LINKED_SOURCE_DIVERGENCE_PREFIX)
        {
            format!("WARNING: {}", entry.reason)
        } else {
            entry.reason
        },
    }
}

fn report_extension_progress(
    operation_id: Option<&str>,
    extension_id: &str,
    current: usize,
    total: usize,
    elapsed: Duration,
) -> Result<()> {
    if let Some(run_id) = operation_id {
        return persist_extension_progress(run_id, extension_id, current, total, elapsed);
    }
    upgrade_phase(&super::operation::upgrade_extension_progress_message(
        extension_id,
        current,
        total,
        elapsed,
    ));
    Ok(())
}

/// Detect unrefreshed symlinked extension clones and log a loud, actionable
/// warning for each before returning them in the upgrade result.
fn warn_unrefreshed_symlinked_extensions(
    refreshed: &[ExtensionUpgradeEntry],
) -> Vec<UnrefreshedExtensionWarning> {
    let warnings = detect_unrefreshed_symlinked_extensions(refreshed);
    if warnings.is_empty() {
        return warnings;
    }

    homeboy_core::log_status!(
        "upgrade",
        "WARNING: {} symlinked extension clone(s) owned by '{}' were NOT refreshed by this privileged upgrade.",
        warnings.len(),
        warnings
            .first()
            .map(|w| w.invoking_user.as_str())
            .unwrap_or("the invoking user"),
    );
    homeboy_core::log_status!(
        "upgrade",
        "  Extension resolution is $HOME-scoped, so a sudo upgrade only refreshes root's copies. Inspect each clone below and run the recovery command shown:",
    );
    for w in &warnings {
        let behind = w
            .behind
            .map(|n| format!("{} commit(s) behind", n))
            .unwrap_or_else(|| "behind upstream".to_string());
        if w.dirty {
            let detail = if w.dirty_paths.is_empty() {
                "worktree state could not be verified".to_string()
            } else {
                w.dirty_paths.join(", ")
            };
            homeboy_core::log_status!(
                "upgrade",
                "  {} ({}, BLOCKED by uncommitted changes: {}) -> {}: {}",
                w.extension_id,
                behind,
                detail,
                w.source_path,
                w.recovery_command,
            );
            homeboy_core::log_status!(
                "upgrade",
                "  Resolve the uncommitted changes in the {} clone before refreshing; a `git pull --ff-only` cannot succeed while the checkout holds them.",
                w.extension_id,
            );
        } else {
            homeboy_core::log_status!(
                "upgrade",
                "  {} ({}) -> {}: {}",
                w.extension_id,
                behind,
                w.source_path,
                w.recovery_command,
            );
        }
    }

    warnings
}

/// Detect symlinked extension clones in the *invoking* user's config dir that
/// this upgrade could not refresh.
///
/// Extension resolution is `$HOME`-scoped (`core::paths::extension`). When the
/// upgrade runs under `sudo`, `$HOME` is root's, so `lifecycle::update_all()`
/// only ever visits root's own extension copies. Any non-root user whose
/// extension entry is a symlink into a workspace-managed git clone is therefore
/// silently left stale — the upgraded binary ships a fix the user can never
/// execute because the extension they actually run was never updated.
///
/// We do not refresh those clones here: they are owned by a different user and
/// may carry dirty/unpushed state, so mutating them from a privileged process
/// is unsafe. Instead we emit a loud, actionable warning with the exact
/// recovery command. Detection is read-only: it may fetch and inspect, and it
/// never resets, stashes, checks out, or otherwise mutates a worktree owned by
/// another user. Returns an empty vec when not running under `sudo`, when the
/// invoking user's config dir is absent, or when nothing is stale.
fn detect_unrefreshed_symlinked_extensions(
    refreshed: &[ExtensionUpgradeEntry],
) -> Vec<UnrefreshedExtensionWarning> {
    let Some(sudo_user) = std::env::var("SUDO_USER").ok().filter(|u| !u.is_empty()) else {
        return Vec::new();
    };
    // Never re-warn about root's own extensions if SUDO_USER somehow resolves to root.
    if sudo_user == "root" {
        return Vec::new();
    }

    let Some(invoking_home) = home_dir_for_user(&sudo_user) else {
        return Vec::new();
    };
    let extensions_dir = invoking_home
        .join(".config")
        .join(homeboy_product_identity::PRODUCT_IDENTITY.config_dirname)
        .join("extensions");
    detect_unrefreshed_in_extensions_dir(&extensions_dir, &sudo_user, refreshed)
}

/// The symlink-scan half of [`detect_unrefreshed_symlinked_extensions`],
/// separated so tests can drive detection against an isolated fixture dir
/// instead of a real user's home (#12181).
fn detect_unrefreshed_in_extensions_dir(
    extensions_dir: &Path,
    sudo_user: &str,
    refreshed: &[ExtensionUpgradeEntry],
) -> Vec<UnrefreshedExtensionWarning> {
    let Ok(entries) = std::fs::read_dir(extensions_dir) else {
        return Vec::new();
    };

    // Git roots already refreshed by the privileged run (canonicalized), so we
    // don't warn about a clone the upgrade actually updated.
    let refreshed_roots: std::collections::HashSet<PathBuf> = refreshed
        .iter()
        .filter_map(|e| e.git_root.as_deref())
        .map(|root| {
            let p = PathBuf::from(root);
            p.canonicalize().unwrap_or(p)
        })
        .collect();

    let mut warnings = Vec::new();
    for entry in entries.flatten() {
        let symlink_path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&symlink_path) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        let extension_id = match symlink_path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name.to_string(),
            None => continue,
        };
        // Extension manifests live in `extensions/<id>.json`; the symlink target
        // is the source dir. Resolve the symlink to its git working tree.
        let Ok(target) = std::fs::canonicalize(&symlink_path) else {
            continue;
        };
        let Ok(git_root_str) = git::get_git_root(&target.to_string_lossy()) else {
            continue;
        };
        let git_root = PathBuf::from(&git_root_str);
        let git_root = git_root.canonicalize().unwrap_or(git_root);

        if refreshed_roots.contains(&git_root) {
            continue;
        }

        let behind = git_commits_behind_upstream(&git_root);
        // Only warn when we can confirm the clone is actually behind. If we
        // can't determine drift, stay quiet rather than crying wolf.
        if behind.is_some_and(|n| n > 0) {
            // A `git pull --ff-only` is guaranteed to abort when the worktree
            // holds uncommitted changes, so before emitting that recovery
            // command check the same generated-metadata tolerance the update
            // gate uses. A dirty clone is reported as blocked with its
            // offending paths named; an unreadable status is treated as
            // blocked rather than risking a command we cannot verify (#12181).
            let dirty_paths = lifecycle::extension_update_dirty_paths(&git_root, &target);
            // Unknown status is blocked (like the update gate) rather than
            // risking a recovery command we cannot verify.
            let dirty = dirty_paths.as_ref().is_none_or(|paths| !paths.is_empty());
            let dirty_paths = dirty_paths.unwrap_or_default();
            warnings.push(UnrefreshedExtensionWarning {
                extension_id,
                invoking_user: sudo_user.to_string(),
                symlink_path: symlink_path.to_string_lossy().to_string(),
                source_path: git_root.to_string_lossy().to_string(),
                behind,
                dirty,
                dirty_paths,
                recovery_command: if dirty {
                    // No single command can safely refresh a dirty clone; point
                    // the user at the state they must resolve first.
                    format!("sudo -u {} git -C {} status", sudo_user, git_root.display())
                } else {
                    format!(
                        "sudo -u {} git -C {} pull --ff-only",
                        sudo_user,
                        git_root.display()
                    )
                },
            });
        }
    }

    warnings
}

/// Resolve a user's home directory without pulling in extra crates: prefer the
/// `getent passwd` database, fall back to `/home/<user>` only if it exists.
fn home_dir_for_user(user: &str) -> Option<PathBuf> {
    if let Ok(output) = Command::new("getent").args(["passwd", user]).output() {
        if output.status.success() {
            let line = String::from_utf8_lossy(&output.stdout);
            // passwd format: name:passwd:uid:gid:gecos:home:shell
            if let Some(home) = line.trim_end().split(':').nth(5) {
                if !home.is_empty() {
                    return Some(PathBuf::from(home));
                }
            }
        }
    }
    let fallback = PathBuf::from("/home").join(user);
    fallback.is_dir().then_some(fallback)
}

/// Number of commits the checked-out branch is behind its upstream, after a
/// fetch. Returns `None` when the count can't be determined (no upstream, not a
/// repo, fetch failed). Best-effort and read-only — never mutates the worktree.
fn git_commits_behind_upstream(git_root: &Path) -> Option<u32> {
    // Fetch updates shared remote-tracking refs even though it leaves the worktree unchanged.
    let _ = git::fetch_remote_tracking_refs_until(
        git_root,
        &["fetch", "origin"],
        "git fetch origin",
        &[],
        std::time::Instant::now() + Duration::from_secs(30),
    );
    let count = git::run_git(
        git_root,
        &["rev-list", "--count", "HEAD..@{upstream}"],
        "git rev-list behind upstream",
    )
    .ok()?;
    count.trim().parse::<u32>().ok()
}

/// Deterministic source-upgrade contract:
/// - a newer source semver upgrades;
/// - an equal source semver upgrades only when both builds expose a commit and
///   dirty-state identity and those identities differ;
/// - an identical, older, or unverifiable candidate is a safe no-op.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceUpgradeDecision {
    NewerVersion,
    DifferentIdentity,
    SameIdentity,
    OlderVersion,
    IdentityUnavailable,
}

impl SourceUpgradeDecision {
    pub(crate) fn upgrades(self) -> bool {
        matches!(self, Self::NewerVersion | Self::DifferentIdentity)
    }

    #[cfg(test)]
    fn no_op_message(self) -> String {
        match self {
            Self::OlderVersion => "Source checkout is older than the active binary; skipping downgrade".to_string(),
            Self::IdentityUnavailable => "Source checkout cannot be compared to the active build; skipping unverifiable replacement".to_string(),
            Self::SameIdentity => "Source checkout matches the active build identity".to_string(),
            Self::NewerVersion | Self::DifferentIdentity => "Source checkout requires upgrade".to_string(),
        }
    }
}

/// Resolve the (version, identity) pair the source-upgrade decision compares
/// against. This is the *installed target* controller, so a candidate binary
/// invoking itself evaluates replacement of the binary it is trying to promote
/// over rather than comparing against its own identity (#9371).
///
/// Falls back to the in-process identity when the source path is not engaged, or
/// when the installed target cannot be identified — both keep the existing,
/// safe behavior. The fallback for an unverifiable target still routes through
/// the decision's `IdentityUnavailable` no-op rather than promoting blindly.
fn resolve_source_upgrade_target(
    source_upgrade_engaged: bool,
    previous_version: &str,
) -> (String, build_identity::BuildIdentity) {
    let current = build_identity::current();
    if !source_upgrade_engaged {
        return (previous_version.to_string(), current);
    }

    match installed_target_build_identity() {
        Ok(Some(target)) => (target.version.clone(), target),
        // No verifiable installed target: keep comparing against the in-process
        // identity. The decision then reports SameIdentity/IdentityUnavailable
        // and no-ops, which is the safe outcome for an unknown target.
        Ok(None) | Err(_) => (previous_version.to_string(), current),
    }
}

pub(crate) fn source_upgrade_decision(
    active_version: &str,
    active_identity: &build_identity::BuildIdentity,
    source_path: &Path,
) -> SourceUpgradeDecision {
    let Some(source) = source_build_identity(source_path) else {
        return SourceUpgradeDecision::IdentityUnavailable;
    };
    source_upgrade_decision_for_identity(active_version, active_identity, &source)
}

/// Re-evaluate an already-built source candidate immediately before promotion.
/// A Git candidate may replace an installed Git revision only when the active
/// revision is an ancestor of its source HEAD; divergent or older candidates
/// are safe no-ops unless the caller explicitly forces a downgrade.
pub(crate) fn source_promotion_decision(
    active_identity: &build_identity::BuildIdentity,
    source_path: &Path,
) -> SourceUpgradeDecision {
    let decision = source_upgrade_decision(&active_identity.version, active_identity, source_path);
    if decision != SourceUpgradeDecision::DifferentIdentity
        || git::output_allow_empty(source_path, &["rev-parse", "--is-inside-work-tree"]).as_deref()
            != Some("true")
    {
        return decision;
    }

    let Some(active_commit) = active_identity.git_commit.as_deref() else {
        return SourceUpgradeDecision::IdentityUnavailable;
    };
    let active_object = format!("{active_commit}^{{commit}}");
    let object_exists = homeboy_core::git::run_git_output(
        source_path,
        &["cat-file", "-e", &active_object],
        "check active source commit",
    )
    .is_ok_and(|output| output.status.success());
    if !object_exists {
        return SourceUpgradeDecision::IdentityUnavailable;
    }

    if homeboy_core::git::run_git_output(
        source_path,
        &["merge-base", "--is-ancestor", active_commit, "HEAD"],
        "check active source commit",
    )
    .is_ok_and(|output| output.status.success())
    {
        SourceUpgradeDecision::DifferentIdentity
    } else {
        SourceUpgradeDecision::OlderVersion
    }
}

fn source_upgrade_decision_for_identity(
    active_version: &str,
    active_identity: &build_identity::BuildIdentity,
    source: &SourceBuildIdentity,
) -> SourceUpgradeDecision {
    let Ok(active_version) = Version::parse(active_version.trim_start_matches('v')) else {
        return SourceUpgradeDecision::IdentityUnavailable;
    };
    let Ok(source_version) = Version::parse(&source.version) else {
        return SourceUpgradeDecision::IdentityUnavailable;
    };

    if source_version > active_version {
        return SourceUpgradeDecision::NewerVersion;
    }
    if source_version < active_version {
        return SourceUpgradeDecision::OlderVersion;
    }

    if source.is_snapshot {
        return SourceUpgradeDecision::DifferentIdentity;
    }

    match (
        active_identity.git_commit.as_deref(),
        active_identity.git_dirty,
        source.git_commit.as_deref(),
        source.git_dirty,
    ) {
        (Some(active_commit), Some(active_dirty), Some(source_commit), Some(source_dirty)) => {
            if active_commit == source_commit && active_dirty == source_dirty {
                SourceUpgradeDecision::SameIdentity
            } else {
                SourceUpgradeDecision::DifferentIdentity
            }
        }
        _ => SourceUpgradeDecision::IdentityUnavailable,
    }
}

#[derive(Debug)]
struct SourceBuildIdentity {
    version: String,
    git_commit: Option<String>,
    git_dirty: Option<bool>,
    is_snapshot: bool,
}

fn source_build_identity(source_path: &Path) -> Option<SourceBuildIdentity> {
    let manifest = std::fs::read_to_string(source_path.join("Cargo.toml")).ok()?;
    let package = manifest.split("[package]").nth(1)?;
    let version = package
        .lines()
        .find_map(|line| line.trim().strip_prefix("version = "))?
        .trim_matches('"')
        .to_string();
    let is_git_checkout =
        git::output_allow_empty(source_path, &["rev-parse", "--is-inside-work-tree"]).as_deref()
            == Some("true");
    let (git_commit, git_dirty) =
        if let Some((commit, dirty)) = synthetic_snapshot_provenance(source_path) {
            (Some(commit), Some(dirty))
        } else {
            (
                git::output_allow_empty(source_path, &["rev-parse", "--short=12", "HEAD"])
                    .filter(|commit| !commit.is_empty()),
                git::output_allow_empty(source_path, &["status", "--porcelain"])
                    .map(|status| !status.is_empty()),
            )
        };

    Some(SourceBuildIdentity {
        version,
        git_commit,
        git_dirty,
        is_snapshot: !is_git_checkout,
    })
}

/// Synthetic snapshots are one-commit repositories whose Git commit identifies
/// the transport artifact. Their immutable controller identity is the recorded
/// source head in the signed snapshot note, matching product build metadata.
fn synthetic_snapshot_provenance(source_path: &Path) -> Option<(String, bool)> {
    let head = git::output_allow_empty(source_path, &["rev-parse", "HEAD"])?;
    let parents =
        git::output_allow_empty(source_path, &["rev-list", "--parents", "-n", "1", "HEAD"])?;
    let actors = git::output_allow_empty(
        source_path,
        &["show", "-s", "--format=%an <%ae>|%cn <%ce>", "HEAD"],
    )?;
    let timestamps =
        git::output_allow_empty(source_path, &["show", "-s", "--format=%at|%ct", "HEAD"])?;
    if parents.split_whitespace().count() != 1
        || actors != "Homeboy Snapshot <homeboy-snapshot@localhost>|Homeboy Snapshot <homeboy-snapshot@localhost>"
        || timestamps != "0|0"
    {
        return None;
    }
    let message = git::output_allow_empty(source_path, &["log", "-1", "--format=%B"])?;
    let snapshot = message.strip_prefix("Homeboy snapshot ")?;
    if snapshot.len() != 25
        || !snapshot.starts_with("snapshot:")
        || !is_lowercase_hex(&snapshot[9..], 16)
    {
        return None;
    }
    let note = git::output_allow_empty(
        source_path,
        &["notes", "--ref=homeboy-snapshot", "show", &head],
    )?;
    let source_head = note.strip_prefix(&format!("snapshot_identity={snapshot}\nsource_head="))?;
    let (source_head, dirty) = source_head.split_once("\nsource_dirty=")?;
    if !is_lowercase_hex(source_head, 40) {
        return None;
    }
    let dirty = match dirty {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    Some((short_sha(source_head).to_owned(), dirty))
}

// Match homeboy-product-identity's build-time snapshot provenance contract.
fn is_lowercase_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[cfg(test)]
mod runner_source_upgrade_tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    fn current_controller_upgrade_converges_default_runner_selection() {
        use super::super::runner_upgrade_provider::replace_test_runner_upgrade_provider;
        use super::super::RunnerUpgradeProvider;

        struct ConfiguredRunners;
        impl RunnerUpgradeProvider for ConfiguredRunners {
            fn preflight_configured_runners_for_upgrade(
                &self,
                _: &[String],
                _: &str,
            ) -> Result<Vec<RunnerUpgradeEntry>> {
                Ok(vec![])
            }

            fn upgrade_configured_runners(
                &self,
                _: Option<&str>,
                targets: &[String],
                _: &[ExtensionUpgradeEntry],
                _: bool,
                _: Option<&homeboy_core::runtime_promotion::RuntimePromotionLease>,
            ) -> Result<(Vec<RunnerUpgradeEntry>, Vec<RunnerUpgradeEntry>)> {
                assert!(
                    targets.is_empty(),
                    "an empty selection delegates connected-runner discovery"
                );
                let version = current_version();
                let entry = super::convergence_tests::runner(version, version, false);
                Ok((vec![entry], vec![]))
            }
        }

        homeboy_core::test_support::with_isolated_home(|home| {
            let tools = home.path().join("tools");
            std::fs::create_dir_all(&tools).unwrap();
            homeboy_test_support::write_executable(
                &tools.join("homeboy"),
                &format!("#!/bin/sh\necho '{}'\n", build_identity::current().display),
                0o755,
            )
            .unwrap();
            // Prepend rather than replace: PATH is process-global, and
            // concurrently running tests still need git on it.
            let _path = homeboy_core::test_support::EnvVarGuard::set(
                "PATH",
                format!("{}:{}", tools.display(), std::env::var("PATH").unwrap()),
            );
            let body = serde_json::json!([{
                "tag_name": format!("v{}", current_version()),
                "assets": [
                    {"name": "homeboy-x86_64-unknown-linux-gnu.tar.xz"},
                    {"name": "homeboy-x86_64-unknown-linux-gnu.tar.xz.sha256"},
                    {"name": "homeboy-aarch64-unknown-linux-gnu.tar.xz"},
                    {"name": "homeboy-aarch64-unknown-linux-gnu.tar.xz.sha256"},
                    {"name": "homeboy-aarch64-apple-darwin.tar.xz"},
                    {"name": "homeboy-aarch64-apple-darwin.tar.xz.sha256"}
                ]
            }])
            .to_string();
            let count = release_catalog::tests::with_catalog_server("200 OK", &body, |_| {
                // Exercise the detected binary path too: the old verdict code
                // re-detected the method before fetching the catalog again.
                TEST_INSTALL_METHOD.set(Some(InstallMethod::Binary));
                let previous =
                    replace_test_runner_upgrade_provider(Some(Box::new(ConfiguredRunners)));
                let result = run_upgrade_with_operation(
                    false,
                    Some(InstallMethod::Binary),
                    true,
                    true,
                    false,
                    &[],
                    None,
                    None,
                );
                replace_test_runner_upgrade_provider(previous);
                TEST_INSTALL_METHOD.set(None);
                let result = result.expect("same-version controller upgrade succeeds");
                assert_eq!(result.previous_version, current_version());
                assert_eq!(
                    result.runner_convergence,
                    Some(RunnerConvergenceDisposition::Converged)
                );
                assert_eq!(result.runners_updated.len(), 1);
                assert!(result.runners_skipped.is_empty());
            });
            assert_eq!(count, 1, "selection and verdict must share one catalog");
        });
    }

    #[cfg(unix)]
    #[test]
    fn queued_upgrade_to_a_release_an_earlier_owner_installed_completes_as_already_current() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let tools = home.path().join("tools");
            std::fs::create_dir_all(&tools).unwrap();
            let controller = tools.join("homeboy");
            let install = |version: &str| {
                let staged = tools.join("homeboy.staged");
                homeboy_test_support::write_executable(
                    &staged,
                    &format!("#!/bin/sh\necho 'homeboy {version}+abc1234'\n"),
                    0o755,
                )
                .unwrap();
                std::fs::rename(&staged, &controller).unwrap();
            };
            install(current_version());
            let _path = homeboy_core::test_support::EnvVarGuard::set(
                "PATH",
                format!("{}:{}", tools.display(), std::env::var("PATH").unwrap()),
            );
            let body = serde_json::json!([{
                "tag_name": "v99.0.0",
                "assets": [
                    {"name": "homeboy-x86_64-unknown-linux-gnu.tar.xz"},
                    {"name": "homeboy-x86_64-unknown-linux-gnu.tar.xz.sha256"},
                    {"name": "homeboy-aarch64-unknown-linux-gnu.tar.xz"},
                    {"name": "homeboy-aarch64-unknown-linux-gnu.tar.xz.sha256"},
                    {"name": "homeboy-aarch64-apple-darwin.tar.xz"},
                    {"name": "homeboy-aarch64-apple-darwin.tar.xz.sha256"}
                ]
            }])
            .to_string();
            release_catalog::tests::with_catalog_server("200 OK", &body, |_| {
                // The first queued operation owns the controller lease and
                // installs the same release the second one will select.
                let (held_tx, held_rx) = std::sync::mpsc::channel();
                let first = std::thread::scope(|scope| {
                    let first = scope.spawn(|| {
                        let lease = homeboy_core::runtime_promotion::acquire(
                            "first controller upgrade",
                            "active controller",
                        )
                        .expect("first owner acquires the controller lease");
                        held_tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(300));
                        install("99.0.0");
                        drop(lease);
                    });
                    held_rx.recv().unwrap();
                    TEST_SKIP_DAEMON_CONVERGENCE.set(true);
                    let second = run_upgrade_with_operation(
                        false,
                        Some(InstallMethod::Binary),
                        true,
                        true,
                        false,
                        &[],
                        None,
                        None,
                    );
                    TEST_SKIP_DAEMON_CONVERGENCE.set(false);
                    first.join().expect("first owner exits");
                    second
                });
                let result = first.expect("queued upgrade completes without a validation error");
                assert!(!result.upgraded);
                assert_eq!(result.outcome.as_deref(), Some("controller_unchanged"));
                assert_eq!(result.new_version.as_deref(), Some("99.0.0"));
                assert_eq!(
                    result.controller.as_ref().map(|c| c.status.as_str()),
                    Some("unchanged")
                );
                let status = super::super::operation::load_upgrade_operation_status(
                    result.operation_id.as_deref(),
                )
                .expect("operation remains inspectable");
                assert_eq!(status.status, "pass");
            });
        });
    }

    #[test]
    fn controller_upgrade_errors_preserve_the_durable_operation_id() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let error = run_upgrade_with_operation(
                false,
                Some(InstallMethod::Unknown),
                true,
                true,
                false,
                &[],
                None,
                None,
            )
            .expect_err("unknown method fails after operation admission");
            let operation_id = error.details["operation_id"]
                .as_str()
                .expect("error preserves operation identity");
            let status = super::super::operation::load_upgrade_operation_status(Some(operation_id))
                .expect("failed operation remains inspectable");
            assert_eq!(status.operation_id, operation_id);
            assert_eq!(status.status, "error");
            assert_eq!(status.phase, "failed");
        });
    }

    #[test]
    fn completion_persistence_failure_retries_the_same_operation_id() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut operation = UpgradeOperation::start("homeboy upgrade");
            let operation_id = operation.id().expect("durable operation").to_string();
            operation.fail_next_terminal_write();
            let result = source_upgrade_noop_result(
                InstallMethod::Source,
                "0.367.2".to_string(),
                Some("0.367.2+old".to_string()),
                SourceUpgradeDecision::SameIdentity,
            );

            let result = complete_upgrade_operation(operation, result)
                .expect("one-shot persistence failure is retried");
            assert_eq!(result.operation_id.as_deref(), Some(operation_id.as_str()));
            let status =
                super::super::operation::load_upgrade_operation_status(Some(&operation_id))
                    .expect("operation remains inspectable");
            assert_eq!(status.status, "pass");
            assert_eq!(status.phase, "completed");
        });
    }

    #[test]
    fn final_identity_and_terminal_cas_block_the_exact_controller_contender_interleaving() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut operation = UpgradeOperation::start("homeboy upgrade");
            let operation_id = operation.id().expect("durable operation").to_string();
            let selection_guard =
                homeboy_core::runtime_promotion::try_protect_runtime_selection_with_status(
                    "controller upgrade result",
                    "active controller",
                    homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
                        operation_id: operation_id.clone(),
                        status_command: format!("homeboy self status {operation_id}"),
                    },
                )
                .expect("protect final identity");
            let result = source_upgrade_noop_result(
                InstallMethod::Source,
                "0.367.2".to_string(),
                Some("0.367.2+selected".to_string()),
                SourceUpgradeDecision::SameIdentity,
            );
            let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
            let acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let contender_acquired = acquired.clone();
            let contender = std::thread::spawn(move || {
                let lease =
                    homeboy_core::runtime_promotion::acquire_waiting_for_target_with_status(
                        "contending controller upgrade",
                        "active controller",
                        homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
                            operation_id: "contender".to_string(),
                            status_command: "homeboy self status contender".to_string(),
                        },
                        std::time::Duration::from_secs(2),
                        |event| {
                            if event.wait_stage == "os_lock" {
                                let _ = waiting_tx.send(());
                            }
                        },
                    )
                    .expect("contender acquires after terminal CAS");
                contender_acquired.store(true, std::sync::atomic::Ordering::Release);
                drop(lease);
            });
            let progress_id = operation_id.clone();
            let acquired_before_terminal = acquired.clone();
            operation.before_terminal_write(move || {
                waiting_rx
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .expect("contender reaches final-read/terminal-CAS window");
                assert!(
                    !acquired_before_terminal.load(std::sync::atomic::Ordering::Acquire),
                    "contender cannot supersede identity before completion"
                );
                super::super::operation::persist_extension_progress(
                    &progress_id,
                    "wordpress",
                    1,
                    2,
                    std::time::Duration::from_secs(1),
                )
                .expect("force terminal metadata CAS retry");
            });

            finish_completed_under_selection(&mut operation, &result, selection_guard)
                .expect("terminal CAS completes under selection guard");
            contender.join().expect("contender exits");
            assert!(acquired.load(std::sync::atomic::Ordering::Acquire));
            let status =
                super::super::operation::load_upgrade_operation_status(Some(&operation_id))
                    .expect("load terminal operation");
            assert_eq!(status.status, "pass");
            assert_eq!(status.phase, "completed");
        });
    }

    #[test]
    fn reconciled_selection_blocks_a_controller_contender_during_resident_service_restart() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut operation = UpgradeOperation::start("homeboy upgrade");
            let selection_guard =
                acquire_controller_selection_guard(&mut operation, "controller upgrade result")
                    .expect("protect reconciled controller identity");
            let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
            let acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let contender_acquired = acquired.clone();
            let contender = std::thread::spawn(move || {
                let lease =
                    homeboy_core::runtime_promotion::acquire_waiting_for_target_with_status(
                        "contending controller upgrade",
                        "active controller",
                        homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
                            operation_id: "restart-contender".to_string(),
                            status_command: "homeboy self status restart-contender".to_string(),
                        },
                        std::time::Duration::from_secs(2),
                        |event| {
                            if event.wait_stage == "os_lock" {
                                let _ = waiting_tx.send(());
                            }
                        },
                    )
                    .expect("contender acquires after protected restart");
                contender_acquired.store(true, std::sync::atomic::Ordering::Release);
                drop(lease);
            });

            let restarted = restart_resident_services_after_reconciliation(false, || {
                waiting_rx
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .expect("contender reaches resident-service restart window");
                assert!(
                    !acquired.load(std::sync::atomic::Ordering::Acquire),
                    "contender cannot replace the reconciled controller during restart"
                );
                (Vec::new(), Vec::new())
            });
            assert_eq!(restarted, (Vec::new(), Vec::new()));
            assert!(!acquired.load(std::sync::atomic::Ordering::Acquire));

            drop(selection_guard);
            contender.join().expect("contender exits");
            assert!(acquired.load(std::sync::atomic::Ordering::Acquire));
        });
    }

    #[test]
    fn selection_and_mutation_admission_fail_on_recorded_wait_persistence_errors() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mutation_owner = homeboy_core::runtime_promotion::acquire(
                "blocking controller upgrade",
                "active controller",
            )
            .expect("acquire blocking mutation");
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let release_owner = std::thread::spawn(move || {
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("selection wait reports persistence attempt");
                drop(mutation_owner);
            });
            let mut selection_operation = UpgradeOperation::start("homeboy upgrade");
            selection_operation.fail_next_progress_write();
            selection_operation.after_promotion_wait(move || {
                release_tx.send(()).expect("release mutation owner");
            });

            let selection_error = acquire_controller_selection_guard(
                &mut selection_operation,
                "controller upgrade result",
            )
            .expect_err("selection admission fails closed on wait persistence");
            assert!(selection_error
                .message
                .contains("injected upgrade progress persistence failure"));
            release_owner.join().expect("selection blocker exits");

            let selection_owner =
                homeboy_core::runtime_promotion::try_protect_runtime_selection_with_status(
                    "blocking controller selection",
                    "active controller",
                    homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
                        operation_id: "selection-owner".to_string(),
                        status_command: "homeboy self status selection-owner".to_string(),
                    },
                )
                .expect("acquire blocking selection");
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let release_owner = std::thread::spawn(move || {
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("mutation wait reports persistence attempt");
                drop(selection_owner);
            });
            let mut mutation_operation = UpgradeOperation::start("homeboy upgrade");
            mutation_operation.fail_next_progress_write();
            mutation_operation.after_promotion_wait(move || {
                release_tx.send(()).expect("release selection owner");
            });

            let mutation_error =
                acquire_controller_upgrade_lease(&mut mutation_operation, "controller upgrade")
                    .expect_err("mutation admission fails closed on wait persistence");
            assert!(mutation_error
                .message
                .contains("injected upgrade progress persistence failure"));
            release_owner.join().expect("mutation blocker exits");
        });
    }

    #[test]
    fn exhausted_completion_cas_is_frozen_as_failure_before_selection_release() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut operation = UpgradeOperation::start("homeboy upgrade");
            let operation_id = operation.id().expect("durable operation").to_string();
            operation.fail_next_terminal_writes(3);
            let selection_guard =
                homeboy_core::runtime_promotion::try_protect_runtime_selection_with_status(
                    "controller upgrade result",
                    "active controller",
                    homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
                        operation_id: operation_id.clone(),
                        status_command: format!("homeboy self status {operation_id}"),
                    },
                )
                .expect("protect final identity");
            let result = source_upgrade_noop_result(
                InstallMethod::Source,
                "0.367.2".to_string(),
                Some("0.367.2+selected".to_string()),
                SourceUpgradeDecision::SameIdentity,
            );

            finish_completed_under_selection(&mut operation, &result, selection_guard)
                .expect_err("completion CAS exhaustion remains an operation error");
            let status =
                super::super::operation::load_upgrade_operation_status(Some(&operation_id))
                    .expect("load terminal operation");
            assert_eq!(status.status, "error");
            assert_eq!(status.phase, "failed");
        });
    }

    #[test]
    fn exhausted_completion_and_failure_cas_retain_a_retryable_failure_intent() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut operation = UpgradeOperation::start("homeboy upgrade");
            let operation_id = operation.id().expect("durable operation").to_string();
            operation.fail_next_terminal_writes(6);
            let selection_guard =
                homeboy_core::runtime_promotion::try_protect_runtime_selection_with_status(
                    "controller upgrade result",
                    "active controller",
                    homeboy_core::runtime_promotion::RuntimePromotionOwnerStatus {
                        operation_id: operation_id.clone(),
                        status_command: format!("homeboy self status {operation_id}"),
                    },
                )
                .expect("protect final identity");
            let result = source_upgrade_noop_result(
                InstallMethod::Source,
                "0.367.2".to_string(),
                Some("0.367.2+selected".to_string()),
                SourceUpgradeDecision::SameIdentity,
            );

            let terminal_error =
                finish_completed_under_selection(&mut operation, &result, selection_guard)
                    .expect_err("both bounded terminal attempts are exhausted");
            operation
                .finish_failed_durable(&terminal_error)
                .expect("outer error handling retries the retained failure intent");
            let status =
                super::super::operation::load_upgrade_operation_status(Some(&operation_id))
                    .expect("load terminal operation");
            assert_eq!(status.status, "error");
            assert_eq!(status.phase, "failed");
        });
    }

    #[test]
    fn supersession_reports_the_actual_active_controller_identity() {
        let completion = reconcile_controller_identity(
            Some(build_identity::BuildIdentity {
                version: "0.369.0".to_string(),
                git_commit: Some("replacement".to_string()),
                git_dirty: Some(false),
                display: "0.369.0+replacement".to_string(),
            }),
            Some("0.368.0+candidate"),
            Some("0.368.0"),
        )
        .expect("active replacement identity is readable");

        assert!(completion.superseded);
        assert_eq!(completion.version.as_deref(), Some("0.369.0"));
        assert_eq!(
            completion.build_identity.as_deref(),
            Some("0.369.0+replacement")
        );
        assert!(!controller_allows_extension_refresh(false, &completion));
        assert!(runner_completion_is_skipped(true, completion.superseded));
    }

    #[test]
    fn missing_active_identity_is_unknown_not_supersession() {
        let error = reconcile_controller_identity(None, Some("0.368.0+candidate"), Some("0.368.0"))
            .expect_err("missing identity cannot prove supersession");
        assert!(error.message.contains("identity is unavailable"));
    }

    #[test]
    fn controller_upgrade_preflights_only_explicitly_selected_runners() {
        use super::super::{register_runner_upgrade_provider, RunnerUpgradeProvider};
        use std::sync::{atomic::AtomicUsize, atomic::Ordering, Arc};

        struct CountingRunners(Option<Arc<AtomicUsize>>);
        impl RunnerUpgradeProvider for CountingRunners {
            fn preflight_configured_runners_for_upgrade(
                &self,
                targets: &[String],
                candidate: &str,
            ) -> Result<Vec<RunnerUpgradeEntry>> {
                if let Some(calls) = &self.0 {
                    assert_eq!(targets, ["lab-a"]);
                    assert_eq!(candidate, "1.2.3");
                    calls.fetch_add(1, Ordering::SeqCst);
                }
                Ok(Vec::new())
            }

            fn upgrade_configured_runners(
                &self,
                _: Option<&str>,
                _: &[String],
                _: &[ExtensionUpgradeEntry],
                _: bool,
                _: Option<&homeboy_core::runtime_promotion::RuntimePromotionLease>,
            ) -> Result<(Vec<RunnerUpgradeEntry>, Vec<RunnerUpgradeEntry>)> {
                assert!(self.0.is_none(), "unexpected runner convergence");
                Ok((Vec::new(), Vec::new()))
            }
        }

        homeboy_core::test_support::with_isolated_home(|_| {
            let source = tempdir().expect("source");
            write_source_manifest(source.path(), "1.2.3");
            // Reach controller execution without building or installing anything.
            let _nested =
                homeboy_core::test_support::EnvVarGuard::set("HOMEBOY_UPGRADE_IN_PROGRESS", "1");
            let calls = Arc::new(AtomicUsize::new(0));
            register_runner_upgrade_provider(Box::new(CountingRunners(Some(calls.clone()))));
            let upgrade = |targets: &[String]| {
                run_upgrade_with_operation(
                    true,
                    Some(InstallMethod::Source),
                    true,
                    true,
                    false,
                    targets,
                    Some(source.path()),
                    None,
                )
            };
            let controller_only = upgrade(&[]);
            let targeted = upgrade(&["lab-a".to_string()]);
            // Restore the registry before asserting, including on assertion failure.
            register_runner_upgrade_provider(Box::new(CountingRunners(None)));
            for result in [controller_only, targeted] {
                let error = result.expect_err("nested source execution stops before mutation");
                assert!(error.message.contains("nested source upgrade detected"));
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        });
    }

    fn write_extension(dir: &Path, id: &str, manifest: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{id}.json")), manifest).unwrap();
    }

    #[cfg(unix)]
    fn link_registered_extension(home: &Path, id: &str, source: &Path) {
        let extensions = home.join(".config/homeboy/extensions");
        write_extension(source, id, r#"{"name":"linked","version":"1.0.0"}"#);
        std::fs::create_dir_all(&extensions).expect("extensions directory");
        std::os::unix::fs::symlink(source, extensions.join(id)).expect("linked extension");
        std::fs::write(
            extensions.join(format!(".{id}.source-revision")),
            "fixture-revision",
        )
        .expect("registered revision");
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_refreshes_shared_linked_root_once() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let source = home.path().join("source");
            std::fs::create_dir_all(&source).unwrap();
            for id in ["fixture-a", "fixture-b"] {
                link_registered_extension(home.path(), id, &source.join(id));
            }
            homeboy_test_support::git::run(&source, &["init", "-b", "main"]);
            homeboy_test_support::git::run(
                &source,
                &["config", "user.email", "fixture@example.com"],
            );
            homeboy_test_support::git::run(&source, &["config", "user.name", "Fixture"]);
            homeboy_test_support::git::run(&source, &["add", "."]);
            homeboy_test_support::git::run(&source, &["commit", "-m", "initial extensions"]);
            let remote = home.path().join("remote.git");
            homeboy_test_support::git::run(
                home.path(),
                &[
                    "clone",
                    "--bare",
                    source.to_str().unwrap(),
                    remote.to_str().unwrap(),
                ],
            );
            homeboy_test_support::git::run(
                &source,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            homeboy_test_support::git::run(&source, &["fetch", "origin"]);
            homeboy_test_support::git::run(
                &source,
                &["branch", "--set-upstream-to=origin/main", "main"],
            );

            // Callback failures must stop the shared sweep before any Git update.
            let error = lifecycle::update_all(false, |_, _, _| {
                Err(Error::internal_unexpected("progress persistence failed"))
            })
            .unwrap_err();
            assert!(error.message.contains("progress persistence failed"));

            // Scope the transport probe to this repository, so parallel tests'
            // Git commands cannot contaminate the count. One root update opens
            // two remote sessions: default-branch discovery and the fetch.
            let probe = home.path().join("upload-pack-probe");
            let sessions = home.path().join("remote-sessions");
            std::fs::write(
                &probe,
                format!(
                    "#!/bin/sh\nprintf 'session\\n' >> '{}'\nexec git-upload-pack \"$@\"\n",
                    sessions.display(),
                ),
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
            homeboy_test_support::git::run(
                &source,
                &[
                    "config",
                    "remote.origin.uploadpack",
                    probe.to_str().unwrap(),
                ],
            );
            let result = refresh_installed_extensions(None, None);
            let (updated, skipped) = result.expect("upgrade extension sweep");
            assert!(skipped.is_empty(), "{skipped:?}");
            assert_eq!(updated.len(), 2);
            assert!(updated
                .iter()
                .all(|entry| entry.source_url.is_some() && entry.source_revision.is_some()));
            assert!(updated
                .iter()
                .all(|entry| entry.source_update.update_note.as_deref()
                    == Some("Linked source group updated transactionally.")));
            assert_eq!(
                std::fs::read_to_string(sessions).unwrap().lines().count(),
                2,
                "the shared root must perform only one discovery and one fetch"
            );
        });
    }

    #[test]
    fn extension_preflight_returns_bounded_manifest_blocker() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let extensions = home.path().join(".config/homeboy/extensions");
            write_extension(&extensions.join("broken"), "broken", "{ malformed");
            // A dead tree a prior upgrade recreated: no manifest, no owner.
            std::fs::create_dir_all(extensions.join("agent-runtimes/lib")).unwrap();

            let blockers = preflight_extensions_for_upgrade("1.0.0");
            assert_eq!(blockers.len(), 1);
            assert_eq!(blockers[0].extension_id, "broken");
            assert_eq!(blockers[0].classification, "manifest_json_malformed");
            assert_eq!(
                blockers[0].recovery_command,
                "homeboy extension show broken"
            );
            let warnings = orphan_extension_warnings();
            assert_eq!(warnings.len(), 1);
            assert_eq!(warnings[0].extension_id, "agent-runtimes");
        });
    }

    #[test]
    fn extension_preflight_blocks_a_manifest_incompatible_with_the_candidate() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let extensions = home.path().join(".config/homeboy/extensions");
            write_extension(
                &extensions.join("future"),
                "future",
                r#"{"name":"future","version":"1.0.0","requires":{"homeboy":">=999.0.0"}}"#,
            );

            let blockers = preflight_extensions_for_upgrade("2.0.0");
            assert_eq!(blockers.len(), 1);
            assert_eq!(
                blockers[0].classification,
                "controller_version_incompatible"
            );
            assert_eq!(
                blockers[0].detail,
                "requires homeboy >=999.0.0 but selected controller is 2.0.0"
            );
            assert!(preflight_extensions_for_upgrade("999.0.0").is_empty());
            assert_eq!(
                blockers[0].recovery_command,
                "homeboy upgrade --skip-extensions"
            );
        });
    }

    #[test]
    fn extension_preflight_defers_unknown_fields_only_when_the_requirement_is_met_by_the_candidate()
    {
        homeboy_core::test_support::with_isolated_home(|home| {
            let extension = home.path().join(".config/homeboy/extensions/future");
            for (manifest, expected_blocker) in [
                (
                    r#"{"name":"future","version":"1.0.0","notification_transports":[{"future_field":true,"id":"fixture","command":["true"]}],"requires":{"homeboy":">=999.0.0"}}"#,
                    None,
                ),
                (
                    r#"{"name":"future","version":"1.0.0","notification_transports":[{"future_field":true,"id":"fixture","command":["true"]}]}"#,
                    Some("manifest_deserialize_incompatible"),
                ),
                (
                    r#"{"name":"future","version":false,"requires":{"homeboy":">=999.0.0"}}"#,
                    Some("manifest_deserialize_incompatible"),
                ),
            ] {
                write_extension(&extension, "future", manifest);
                let blockers = preflight_extensions_for_upgrade("999.0.0");
                let classifications: Vec<_> = blockers
                    .iter()
                    .map(|blocker| blocker.classification.as_str())
                    .collect();
                assert_eq!(
                    classifications,
                    expected_blocker.into_iter().collect::<Vec<_>>(),
                    "{manifest}"
                );
            }
        });
    }

    #[test]
    fn extension_preflight_allows_a_compatible_copied_manifest() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let extensions = home.path().join(".config/homeboy/extensions");
            write_extension(
                &extensions.join("compatible"),
                "compatible",
                r#"{"name":"compatible","version":"1.0.0","requires":{"homeboy":">=1.0.0"}}"#,
            );

            assert!(preflight_extensions_for_upgrade("1.0.0").is_empty());
        });
    }

    #[cfg(unix)]
    #[test]
    fn extension_preflight_allows_moved_registered_source_root() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let config = home.path().join(".config/homeboy");
            let moved_sources = home.path().join("moved-extension-sources");
            let source = moved_sources.join("moved/moved");
            std::fs::create_dir_all(&config).expect("config directory");
            std::os::unix::fs::symlink(&moved_sources, config.join("extension-sources"))
                .expect("moved source root");
            link_registered_extension(home.path(), "moved", &source);

            assert!(preflight_extensions_for_upgrade("1.0.0").is_empty());
        });
    }

    #[cfg(unix)]
    #[test]
    fn extension_preflight_allows_symlinked_registered_source_root() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let root = home
                .path()
                .join(".config/homeboy/extension-sources/symlinked");
            let target = home.path().join("registered-source-target");
            std::fs::create_dir_all(root.parent().expect("source parent")).expect("source parent");
            std::os::unix::fs::symlink(&target, &root).expect("registered source link");
            link_registered_extension(home.path(), "symlinked", &target.join("symlinked"));

            assert!(preflight_extensions_for_upgrade("1.0.0").is_empty());
        });
    }

    #[cfg(unix)]
    #[test]
    fn extension_preflight_rejects_linked_sources_outside_registered_roots() {
        for (id, relative_source, detail) in [
            ("external", "external/external", "registered"),
            (
                "traversal",
                ".config/homeboy/extension-sources/traversal/../outside/traversal",
                "escapes",
            ),
        ] {
            homeboy_core::test_support::with_isolated_home(|home| {
                link_registered_extension(home.path(), id, &home.path().join(relative_source));

                let blockers = preflight_extensions_for_upgrade("1.0.0");
                assert_eq!(
                    blockers[0].classification,
                    "linked_source_root_unrecognized"
                );
                assert!(blockers[0].detail.contains(detail), "{id}");
            });
        }
    }

    #[test]
    fn extension_preflight_reports_missing_linked_source_without_mutation() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let path = home.path().join("missing-linked-source");
            let blocker = linked_extension_source_blocker("missing", &path).expect("blocker");

            assert_eq!(blocker.classification, "linked_source_missing");
            assert!(!path.exists(), "preflight must not create a missing source");
        });
    }

    #[cfg(unix)]
    #[test]
    fn missing_extension_target_is_a_warning_with_recovery_actions() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let extensions = home.path().join(".config/homeboy/extensions");
            std::fs::create_dir_all(&extensions).expect("extensions directory");
            std::os::unix::fs::symlink(
                home.path().join("removed-extension-worktree"),
                extensions.join("sample"),
            )
            .expect("dangling extension link");

            assert!(preflight_extensions_for_upgrade("1.0.0").is_empty());
            let warnings = orphan_extension_warnings();
            assert_eq!(warnings.len(), 1);
            assert_eq!(warnings[0].extension_id, "sample");
            assert!(warnings[0].reason.contains("WARNING"));
            assert_eq!(
                warnings[0].recovery_commands,
                vec![
                    "homeboy extension relink sample <path>",
                    "homeboy extension uninstall sample"
                ]
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn extension_preflight_allows_registered_linked_source_without_mutating_it() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let source = home
                .path()
                .join(".config/homeboy/extension-sources/dry-run/dry-run");
            link_registered_extension(home.path(), "dry-run", &source);

            assert!(preflight_extensions_for_upgrade("1.0.0").is_empty());
            assert!(
                !source.join(".source-url").exists(),
                "preflight must not write source metadata"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn extension_preflight_resolves_a_nested_linked_source_through_its_git_root() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let source_root = home.path().join("extension-source");
            let source = source_root.join("packages/nested");
            std::fs::create_dir_all(&source).expect("nested source");
            write_source_manifest(&source_root, "1.0.0");
            write_extension(&source, "nested", r#"{"name":"nested","version":"1.0.0"}"#);
            git(&source_root, &["init"]);
            git(&source_root, &["add", "."]);
            git(
                &source_root,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.test",
                    "commit",
                    "-m",
                    "source",
                ],
            );

            let extensions = home.path().join(".config/homeboy/extensions");
            std::fs::create_dir_all(&extensions).expect("extensions directory");
            std::os::unix::fs::symlink(&source, extensions.join("nested"))
                .expect("linked extension");

            assert!(preflight_extensions_for_upgrade("1.0.0").is_empty());
        });
    }

    #[test]
    fn extension_preflight_failure_result_reports_blockers() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let extensions = home.path().join(".config/homeboy/extensions");
            write_extension(
                &extensions.join("incompatible"),
                "incompatible",
                r#"{"name":"incompatible","version":"1.0.0","requires":{"homeboy":">=3.0.0"}}"#,
            );

            let blockers = preflight_extensions_for_upgrade("2.1.0");
            assert!(
                !blockers.is_empty(),
                "incompatible extension blocks upgrade"
            );
            let result = extension_preflight_failure_result(
                InstallMethod::Binary,
                "2.0.0".to_string(),
                None,
                "2.1.0",
                blockers,
            );
            assert_eq!(
                result.outcome.as_deref(),
                Some("extension_preflight_failed")
            );
            assert_eq!(result.preflight.unwrap().extension_blockers.len(), 1);
            assert!(
                result.message.starts_with(
                    "extension_preflight_failed: 1 extension(s) cannot be safely refreshed (incompatible: "
                ),
                "{}",
                result.message
            );
        });
    }

    #[test]
    fn installed_extension_catalog_reads_provenance_without_mutating_metadata() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let extensions = home.path().join(".config/homeboy/extensions");
            write_extension(
                &extensions.join("manifest"),
                "manifest",
                r#"{"name":"manifest","version":"1.0.0","source_url":" https://example.test/manifest.git "}"#,
            );
            write_extension(
                &extensions.join("alias"),
                "alias",
                r#"{"name":"alias","version":"1.0.0","sourceUrl":"https://example.test/alias.git"}"#,
            );
            write_extension(
                &extensions.join("sidecar"),
                "sidecar",
                r#"{"name":"sidecar","version":"1.0.0"}"#,
            );
            std::fs::write(
                extensions.join("sidecar/.source-url"),
                "https://example.test/sidecar.git\n",
            )
            .unwrap();
            write_extension(
                &extensions.join("local"),
                "local",
                r#"{"name":"local","version":"1.0.0","source_url":"/Users/chris/Developer/local-extension"}"#,
            );

            let catalog = installed_extension_catalog();
            assert_eq!(catalog.len(), 4);
            assert_eq!(
                catalog
                    .iter()
                    .find(|entry| entry.extension_id == "manifest")
                    .unwrap()
                    .source_url
                    .as_deref(),
                Some("https://example.test/manifest.git")
            );
            assert_eq!(
                catalog
                    .iter()
                    .find(|entry| entry.extension_id == "alias")
                    .unwrap()
                    .source_url
                    .as_deref(),
                None
            );
            assert_eq!(
                catalog
                    .iter()
                    .find(|entry| entry.extension_id == "sidecar")
                    .unwrap()
                    .source_url
                    .as_deref(),
                Some("https://example.test/sidecar.git")
            );
            let local = catalog
                .iter()
                .find(|entry| entry.extension_id == "local")
                .unwrap();
            assert!(local.source_url.is_none());
            assert!(local
                .source_update
                .update_note
                .as_deref()
                .unwrap()
                .contains("cannot be materialized on a runner"));
            assert!(catalog.iter().all(|entry| entry.source_revision.is_none()));
            assert!(!extensions.join("manifest/.source-url").exists());
            assert!(!extensions.join("alias/.source-url").exists());
            assert!(!extensions.join("local/.source-url").exists());
            assert_eq!(
                std::fs::read_to_string(extensions.join("sidecar/.source-url")).unwrap(),
                "https://example.test/sidecar.git\n"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn installed_extension_catalog_keeps_linked_and_broken_extensions_unrefreshable() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let extensions = home.path().join(".config/homeboy/extensions");
            let linked = home.path().join("linked");
            write_extension(&linked, "linked", r#"{"name":"linked","version":"1.0.0"}"#);
            git(&linked, &["init"]);
            git(
                &linked,
                &["remote", "add", "origin", "https://example.test/linked.git"],
            );
            std::fs::create_dir_all(&extensions).unwrap();
            std::os::unix::fs::symlink(&linked, extensions.join("linked")).unwrap();
            std::os::unix::fs::symlink(home.path().join("missing"), extensions.join("broken"))
                .unwrap();

            let catalog =
                installed_extension_catalog_for(&["linked".to_string(), "broken".to_string()]);
            let linked = catalog
                .iter()
                .find(|entry| entry.extension_id == "linked")
                .unwrap();
            assert_eq!(
                linked.source_url.as_deref(),
                Some("https://example.test/linked.git")
            );
            assert!(linked.source_revision.is_none());
            let broken = catalog
                .iter()
                .find(|entry| entry.extension_id == "broken")
                .unwrap();
            assert!(broken.source_url.is_none());
            assert!(broken
                .source_update
                .update_note
                .as_deref()
                .unwrap()
                .contains("unrefreshable extension manifest"));
        });
    }

    #[test]
    fn source_upgrade_path_resolves_explicit_checkout_for_runners() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("homeboy.json"), r#"{"id":"homeboy"}"#).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            r#"[package]
name = "homeboy"
version = "0.0.0"
"#,
        )
        .unwrap();
        let nested = dir.path().join("target/debug");
        std::fs::create_dir_all(&nested).unwrap();

        let resolved = source_upgrade_path_for_method(InstallMethod::Source, Some(&nested))
            .expect("source path")
            .expect("resolved checkout");

        assert_eq!(resolved, dir.path());
    }

    #[test]
    fn source_upgrade_identity_contract_is_deterministic() {
        let active = build_identity::BuildIdentity {
            version: "1.2.3".to_string(),
            git_commit: Some("active-commit".to_string()),
            git_dirty: Some(false),
            display: "homeboy 1.2.3+active-commit".to_string(),
        };
        let source =
            |version: &str, commit: Option<&str>, dirty: Option<bool>| SourceBuildIdentity {
                version: version.to_string(),
                git_commit: commit.map(str::to_string),
                git_dirty: dirty,
                is_snapshot: false,
            };

        assert_eq!(
            source_upgrade_decision_for_identity(
                "1.2.3",
                &active,
                &source("1.2.3", Some("active-commit"), Some(false)),
            ),
            SourceUpgradeDecision::SameIdentity
        );
        assert_eq!(
            source_upgrade_decision_for_identity(
                "1.2.3",
                &active,
                &source("1.2.3", Some("new-commit"), Some(false)),
            ),
            SourceUpgradeDecision::DifferentIdentity
        );
        assert_eq!(
            source_upgrade_decision_for_identity(
                "1.2.3",
                &active,
                &source("1.2.4", Some("new-commit"), Some(false)),
            ),
            SourceUpgradeDecision::NewerVersion
        );
        assert_eq!(
            source_upgrade_decision_for_identity(
                "1.2.3",
                &active,
                &source("1.2.2", Some("new-commit"), Some(false)),
            ),
            SourceUpgradeDecision::OlderVersion
        );
        assert_eq!(
            source_upgrade_decision_for_identity("1.2.3", &active, &source("1.2.3", None, None),),
            SourceUpgradeDecision::IdentityUnavailable
        );
    }

    fn write_source_manifest(path: &Path, version: &str) {
        std::fs::write(
            path.join("Cargo.toml"),
            format!("[package]\nname = \"homeboy\"\nversion = \"{version}\"\n"),
        )
        .expect("source manifest");
        std::fs::write(path.join("homeboy.json"), r#"{"id":"homeboy"}"#).expect("homeboy manifest");
    }

    fn init_git_source(path: &Path, version: &str) {
        git(path, &["init"]);
        write_source_manifest(path, version);
        git(path, &["add", "."]);
        git(
            path,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "-m",
                "source",
            ],
        );
    }

    fn active_identity(commit: &str) -> build_identity::BuildIdentity {
        build_identity::BuildIdentity {
            version: "1.2.3".to_string(),
            git_commit: Some(commit.to_string()),
            git_dirty: Some(false),
            display: format!("homeboy 1.2.3+{commit}"),
        }
    }

    #[test]
    fn explicit_source_build_bypasses_release_gate_for_controller_replacement() {
        let source = tempdir().expect("source");
        init_git_source(source.path(), "1.2.3");
        assert!(source_build_identity(source.path()).is_some());

        let decision =
            source_upgrade_decision("1.2.3", &active_identity("different-build"), source.path());

        assert_eq!(decision, SourceUpgradeDecision::DifferentIdentity);
        assert!(source_upgrade_bypasses_release_gate(Some(decision)));
        assert!(controller_replacement_proceeds(
            false,
            Some(decision),
            false
        ));
    }

    #[test]
    fn source_matching_candidate_still_promotes_over_a_different_installed_target() {
        // #9371 catch-22: a source-built candidate B invoking itself compared
        // its source against its own in-process identity, reported SameIdentity,
        // and no-op'd — leaving the older installed target A in place. The
        // decision must instead compare against the *installed target*.
        let source = tempdir().expect("source");
        init_git_source(source.path(), "0.298.1");
        let candidate_commit = source_build_identity(source.path())
            .expect("source identity")
            .git_commit
            .expect("source commit");

        // Comparing the source against the CANDIDATE's own identity (the buggy
        // pre-#9371 behavior) is a SameIdentity no-op: the source built this
        // very binary.
        let against_candidate = source_upgrade_decision(
            "0.298.1",
            &active_identity(&candidate_commit),
            source.path(),
        );
        assert_eq!(against_candidate, SourceUpgradeDecision::SameIdentity);
        assert!(!against_candidate.upgrades());

        // Comparing against the older INSTALLED TARGET (A, a different commit)
        // correctly promotes — this is the managed bootstrap path.
        let against_target = source_upgrade_decision(
            "0.298.1",
            &active_identity("installed-target-a"),
            source.path(),
        );
        assert_eq!(against_target, SourceUpgradeDecision::DifferentIdentity);
        assert!(against_target.upgrades());
        assert!(controller_replacement_proceeds(
            false,
            Some(against_target),
            false
        ));
    }

    #[test]
    fn source_promotion_requires_candidate_descend_from_active_revision() {
        let source = tempdir().expect("source");
        init_git_source(source.path(), "1.2.3");
        let first =
            git::output_allow_empty(source.path(), &["rev-parse", "HEAD"]).expect("first revision");
        std::fs::write(source.path().join("next"), "next").expect("next source");
        git(source.path(), &["add", "."]);
        git(
            source.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "-m",
                "next",
            ],
        );
        let second = git::output_allow_empty(source.path(), &["rev-parse", "HEAD"])
            .expect("second revision");

        assert_eq!(
            source_promotion_decision(&active_identity(&first), source.path()),
            SourceUpgradeDecision::DifferentIdentity
        );

        git(source.path(), &["reset", "--hard", &first]);
        assert_eq!(
            source_promotion_decision(&active_identity(&second), source.path()),
            SourceUpgradeDecision::OlderVersion
        );
    }

    #[test]
    fn gitless_source_snapshot_is_an_executable_same_version_candidate() {
        let source = tempdir().expect("source");
        write_source_manifest(source.path(), "1.2.3");
        assert!(source_build_identity(source.path()).is_some());

        let decision =
            source_upgrade_decision("1.2.3", &active_identity("active-build"), source.path());

        assert_eq!(decision, SourceUpgradeDecision::DifferentIdentity);
        assert!(source_upgrade_bypasses_release_gate(Some(decision)));
    }

    #[test]
    fn dirty_explicit_source_is_rejected_before_controller_side_effects() {
        let source = tempdir().expect("source");
        init_git_source(source.path(), "1.2.3");
        std::fs::write(source.path().join("dirty"), "uncommitted").expect("dirty source");

        let error = prepare_source_workspace_for_upgrade(source.path(), true)
            .expect_err("dirty source must be rejected during preflight");

        assert!(error.message.contains("uncommitted changes"));
    }

    #[test]
    fn synthetic_snapshot_uses_recorded_source_identity_for_parity() {
        let source = tempdir().expect("source");
        git(source.path(), &["init"]);
        // `git notes add` below authors an object, so it needs an identity just
        // as much as `git commit` does. Set it repo-locally right after `init`
        // rather than per-command: a CI runner has no global git identity, so
        // any authoring command that misses an inline `-c` fails with "Author
        // identity unknown" / "empty ident name".
        git(source.path(), &["config", "user.name", "Homeboy Snapshot"]);
        git(
            source.path(),
            &["config", "user.email", "homeboy-snapshot@localhost"],
        );
        write_source_manifest(source.path(), "1.2.3");
        git(source.path(), &["add", "."]);
        let commit = homeboy_test_support::git::GitFixture::new(source.path()).execute_with_env(
            &[
                "-c",
                "user.name=Homeboy Snapshot",
                "-c",
                "user.email=homeboy-snapshot@localhost",
                "commit",
                "-m",
                "Homeboy snapshot snapshot:0123456789abcdef",
            ],
            &[
                ("GIT_AUTHOR_DATE", "1970-01-01T00:00:00 +0000"),
                ("GIT_COMMITTER_DATE", "1970-01-01T00:00:00 +0000"),
            ],
        );
        assert!(
            commit.status.success(),
            "{}",
            String::from_utf8_lossy(&commit.stderr)
        );
        let source_head = "a".repeat(40);
        git(
            source.path(),
            &[
                "notes",
                "--ref=homeboy-snapshot",
                "add",
                "-m",
                &format!("snapshot_identity=snapshot:0123456789abcdef\nsource_head={source_head}\nsource_dirty=false"),
            ],
        );

        let decision =
            source_upgrade_decision("1.2.3", &active_identity(&source_head[..12]), source.path());

        assert_eq!(decision, SourceUpgradeDecision::SameIdentity);
        assert!(!source_upgrade_bypasses_release_gate(Some(decision)));

        for invalid_source_head in ["A".repeat(40), "g".repeat(40)] {
            git(
                source.path(),
                &[
                    "notes",
                    "--ref=homeboy-snapshot",
                    "add",
                    "-f",
                    "-m",
                    &format!("snapshot_identity=snapshot:0123456789abcdef\nsource_head={invalid_source_head}\nsource_dirty=false"),
                ],
            );

            assert!(synthetic_snapshot_provenance(source.path()).is_none());
            assert_ne!(
                source_upgrade_decision(
                    "1.2.3",
                    &active_identity(&invalid_source_head[..12]),
                    source.path(),
                ),
                SourceUpgradeDecision::SameIdentity
            );
        }
    }

    use homeboy_test_support::git::run as git;
}

#[cfg(test)]
mod symlinked_extension_tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    // Serialize SUDO_USER mutation across tests in this module.
    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    struct SudoUserGuard {
        prior: Option<String>,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl SudoUserGuard {
        fn set(value: Option<&str>) -> Self {
            let guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
            let prior = std::env::var("SUDO_USER").ok();
            match value {
                Some(v) => std::env::set_var("SUDO_USER", v),
                None => std::env::remove_var("SUDO_USER"),
            }
            Self {
                prior,
                _guard: guard,
            }
        }
    }

    impl Drop for SudoUserGuard {
        fn drop(&mut self) {
            match self.prior.take() {
                Some(v) => std::env::set_var("SUDO_USER", v),
                None => std::env::remove_var("SUDO_USER"),
            }
        }
    }

    #[test]
    fn no_warning_without_a_non_root_invoking_user_config_dir() {
        // Not under sudo, sudo as root, empty SUDO_USER, and a user with no
        // homeboy extensions dir (which must not panic) all warn about nothing.
        for sudo_user in [
            None,
            Some("root"),
            Some(""),
            Some("definitely-not-a-real-user-xyz"),
        ] {
            let _guard = SudoUserGuard::set(sudo_user);
            assert!(
                detect_unrefreshed_symlinked_extensions(&[]).is_empty(),
                "{sudo_user:?}"
            );
        }
    }

    /// Build a local remote plus a clone of it that is exactly one commit
    /// behind, and a second clone used only to advance the remote. Returns the
    /// tempdir (kept alive by the caller) and the behind clone path.
    fn behind_clone_fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let remote = dir.path().join("remote.git");
        homeboy_test_support::git::run(
            dir.path(),
            &["init", "--bare", "-b", "main", &remote.to_string_lossy()],
        );

        let clone = dir.path().join("clone");
        homeboy_test_support::git::run(dir.path(), &["clone", &remote.to_string_lossy(), "clone"]);
        homeboy_test_support::git::run(&clone, &["config", "user.email", "test@example.com"]);
        homeboy_test_support::git::run(&clone, &["config", "user.name", "test"]);
        std::fs::write(clone.join("wordpress.txt"), "initial").expect("write initial");
        homeboy_test_support::git::run(&clone, &["add", "-A"]);
        homeboy_test_support::git::run(&clone, &["commit", "-m", "initial"]);
        homeboy_test_support::git::run(&clone, &["push", "-u", "origin", "main"]);

        let upstream = dir.path().join("upstream");
        homeboy_test_support::git::run(
            dir.path(),
            &["clone", &remote.to_string_lossy(), "upstream"],
        );
        homeboy_test_support::git::run(&upstream, &["config", "user.email", "test@example.com"]);
        homeboy_test_support::git::run(&upstream, &["config", "user.name", "test"]);
        std::fs::write(upstream.join("wordpress.txt"), "advanced").expect("write advanced");
        homeboy_test_support::git::run(&upstream, &["add", "-A"]);
        homeboy_test_support::git::run(&upstream, &["commit", "-m", "advance"]);
        homeboy_test_support::git::run(&upstream, &["push", "origin", "main"]);

        (dir, clone)
    }

    #[test]
    fn clean_behind_symlink_gets_pull_ff_only_recovery() {
        let (dir, clone) = behind_clone_fixture();
        let extensions_dir = dir.path().join("extensions");
        std::fs::create_dir_all(&extensions_dir).expect("extensions dir");
        std::os::unix::fs::symlink(&clone, extensions_dir.join("wordpress"))
            .expect("symlink extension");

        let warnings = detect_unrefreshed_in_extensions_dir(&extensions_dir, "alice", &[]);

        assert_eq!(warnings.len(), 1);
        let warning = &warnings[0];
        assert_eq!(warning.extension_id, "wordpress");
        assert!(!warning.dirty, "{:?}", warning);
        assert!(warning.dirty_paths.is_empty(), "{:?}", warning);
        assert!(
            warning.recovery_command.contains("pull --ff-only"),
            "{}",
            warning.recovery_command
        );
    }

    #[test]
    fn dirty_behind_symlink_never_emits_pull_ff_only_and_names_paths() {
        let (dir, clone) = behind_clone_fixture();
        let extensions_dir = dir.path().join("extensions");
        std::fs::create_dir_all(&extensions_dir).expect("extensions dir");
        std::os::unix::fs::symlink(&clone, extensions_dir.join("wordpress"))
            .expect("symlink extension");

        // The user's clone holds an uncommitted change a pull would refuse to
        // fast-forward over (#12181).
        std::fs::write(clone.join("notes.txt"), "local edit").expect("write local edit");

        let warnings = detect_unrefreshed_in_extensions_dir(&extensions_dir, "alice", &[]);

        assert_eq!(warnings.len(), 1);
        let warning = &warnings[0];
        assert!(warning.dirty, "{:?}", warning);
        assert_eq!(warning.dirty_paths, vec!["notes.txt".to_string()]);
        assert!(
            !warning.recovery_command.contains("pull --ff-only"),
            "{}",
            warning.recovery_command
        );
        assert!(
            warning.recovery_command.contains(" status"),
            "{}",
            warning.recovery_command
        );
    }
}

#[cfg(test)]
mod convergence_tests {
    use super::*;

    pub(super) fn runner(previous: &str, current: &str, upgraded: bool) -> RunnerUpgradeEntry {
        RunnerUpgradeEntry {
            runner_id: "lab".to_string(),
            homeboy_path: "/opt/homeboy/homeboy".to_string(),
            success: true,
            upgraded,
            previous_version: Some(previous.to_string()),
            new_version: Some(current.to_string()),
            bare_homeboy_version: None,
            path_drift: None,
            recovery_commands: Vec::new(),
            extensions_synced: Vec::new(),
            extensions_skipped: Vec::new(),
            extensions_failed: Vec::new(),
            stale_daemon: None,
            daemon_previous_version: None,
            daemon_new_version: None,
            readopted_jobs: 0,
            service_binaries: Vec::new(),
            path_binaries: Vec::new(),
            exit_code: 0,
            detail: String::new(),
        }
    }

    #[test]
    fn runner_preflight_failure_names_the_way_forward() {
        let detail = "runner extension `webhook` manifest is invalid (target_missing)";
        let result = runner_preflight_failure_result(
            InstallMethod::Binary,
            "0.1.0".to_string(),
            None,
            vec![RunnerUpgradeEntry {
                success: false,
                exit_code: 1,
                detail: detail.to_string(),
                ..runner("0.1.0", "0.1.0", false)
            }],
        );

        assert!(!result.upgraded);
        assert_eq!(result.exit_code(), 1);
        let cause = format!("runner lab: {detail}");
        assert_eq!(result.runners.unwrap().summary, cause);
        assert!(result.message.contains(&cause));
        assert!(result.message.contains("controller was left unchanged"));
        assert!(result
            .message
            .contains("Fix the reported problem on the runner, then run `homeboy upgrade` again"));
        assert_eq!(
            result.runners_skipped[0].recovery_commands,
            ["homeboy upgrade"]
        );
    }

    #[test]
    fn late_supersession_invalidates_the_complete_prior_generation_result() {
        let stale_runner = runner("0.309.0", "0.310.0", true);
        let stale_extension = ExtensionUpgradeEntry {
            extension_id: "wordpress".to_string(),
            old_version: "1".to_string(),
            new_version: "2".to_string(),
            linked: false,
            source_path: None,
            git_root: None,
            source_url: None,
            source_revision: None,
            source_update: Default::default(),
        };
        let stale_skip = ExtensionUpgradeSkip {
            extension_id: "woocommerce".to_string(),
            reason: "stale generation failure".to_string(),
            recovery_commands: Vec::new(),
        };
        let mut result = UpgradeResult {
            command: "upgrade".to_string(),
            token_source: crate::upgrade::github_api::token_source(),
            install_method: InstallMethod::Binary,
            previous_version: "0.309.0".to_string(),
            new_version: Some("0.311.0".to_string()),
            previous_build_identity: Some("0.309.0+old".to_string()),
            new_build_identity: Some("0.311.0+contender".to_string()),
            source_revision: None,
            upgraded: true,
            outcome: Some("controller_superseded".to_string()),
            preflight: None,
            controller: Some(component_status("superseded", "controller superseded")),
            extensions: Some(component_status("partial", "stale extension evidence")),
            runners: Some(component_status("partial", "stale runner evidence")),
            partial: true,
            runner_convergence: Some(RunnerConvergenceDisposition::Partial),
            message: "stale runner and extension classifications".to_string(),
            restart_required: false,
            extensions_updated: vec![stale_extension],
            extensions_skipped: vec!["woocommerce".to_string()],
            extension_skips: vec![stale_skip],
            runners_updated: vec![stale_runner.clone()],
            runners_skipped: vec![stale_runner],
            extensions_unrefreshed: vec![UnrefreshedExtensionWarning {
                extension_id: "wordpress".to_string(),
                invoking_user: "alice".to_string(),
                symlink_path: "/tmp/extensions/wordpress".to_string(),
                source_path: "/tmp/wordpress".to_string(),
                behind: Some(1),
                dirty: false,
                dirty_paths: Vec::new(),
                recovery_command: "git pull".to_string(),
            }],
            services_restarted: Vec::new(),
            services_pending_restart: Vec::new(),
            operation_id: None,
            release_prefetch: None,
        };

        invalidate_superseded_evidence(&mut result);

        assert_eq!(result.new_version.as_deref(), Some("0.311.0"));
        assert_eq!(
            result.new_build_identity.as_deref(),
            Some("0.311.0+contender")
        );
        assert_eq!(result.outcome.as_deref(), Some("controller_superseded"));
        assert_eq!(
            result
                .controller
                .as_ref()
                .map(|status| status.status.as_str()),
            Some("superseded")
        );
        assert_eq!(
            result
                .extensions
                .as_ref()
                .map(|status| status.status.as_str()),
            Some("not_run")
        );
        assert_eq!(
            result.runners.as_ref().map(|status| status.status.as_str()),
            Some("not_run")
        );
        assert_eq!(
            result.runner_convergence,
            Some(RunnerConvergenceDisposition::Skipped)
        );
        assert!(!result.partial);
        assert!(result.message.contains("0.311.0+contender"));
        assert!(result.message.contains("evidence was invalidated"));
        let payload = serde_json::to_value(&result).expect("serialize result");
        for field in [
            "extensions_updated",
            "extensions_skipped",
            "extension_skips",
            "extensions_unrefreshed",
            "runners_updated",
            "runners_skipped",
        ] {
            assert!(
                payload.get(field).is_none(),
                "stale field survived: {field}"
            );
        }
        assert!(!payload.to_string().contains("wordpress"));
        assert!(!payload.to_string().contains("woocommerce"));
        assert!(!payload.to_string().contains("lab"));
    }

    #[test]
    fn runner_convergence_fails_on_failed_or_stale_children() {
        let mut failed = runner("0.304.0", "0.304.0", false);
        failed.success = false;
        // A failed child is partial even when the controller is already current.
        assert!(runner_convergence_failed(&[], &[failed], None));
        // A changed runner whose final version still misses the controller.
        assert!(runner_convergence_failed(
            &[runner("0.299.0", "0.300.0", true)],
            &[],
            Some("0.301.2")
        ));
        assert!(!runner_convergence_failed(
            &[runner("0.299.0", "0.301.2", true)],
            &[],
            Some("0.301.2")
        ));
    }

    #[test]
    fn successful_but_stale_child_is_partial_controller_convergence() {
        let runner = runner("0.301.2", "0.301.2", false);

        let disposition = runner_convergence_disposition(
            false,
            std::slice::from_ref(&runner),
            &[],
            Some("0.304.0"),
        );
        assert_eq!(disposition, RunnerConvergenceDisposition::Partial);
        assert!(upgrade_message(
            true,
            Some("0.304.0"),
            None,
            disposition,
            &[runner],
            &[],
            None
        )
        .starts_with("PARTIAL: controller upgraded to 0.304.0"));
    }

    #[test]
    fn runner_release_acquisition_overlaps_install_and_extension_refresh() {
        // Also pin the production call-site boundaries: the channel exercise below
        // must describe the upgrade, not just a manually ordered helper invocation.
        let source = include_str!("helpers.rs");
        let body = source
            .split("fn run_controller_upgrade_with_operation(")
            .nth(1)
            .unwrap()
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let revalidation = body.find("let runner_revalidation =").unwrap();
        let acquisition = body.find("let mut runner_acquisition =").unwrap();
        // The no-op path has its own extension refresh; use the last occurrence.
        let extension_refresh = body.rfind("refresh_installed_extensions(").unwrap();
        let join = body.find("join_acquisition(operation);").unwrap();
        let runner_refresh = body
            .rfind("set_phase_durable(\"refreshing configured runners\")")
            .unwrap();
        assert!(revalidation < acquisition);
        assert!(
            acquisition < extension_refresh && extension_refresh < join && join < runner_refresh
        );

        use super::super::{register_runner_upgrade_provider, RunnerUpgradeProvider};
        use std::sync::{mpsc, Mutex};

        struct Runners {
            revalidated: Mutex<bool>,
            acquiring: mpsc::Sender<()>,
            refreshed: Mutex<mpsc::Receiver<()>>,
        }
        impl RunnerUpgradeProvider for Runners {
            fn preflight_configured_runners_for_upgrade(
                &self,
                _: &[String],
                _: &str,
            ) -> Result<Vec<RunnerUpgradeEntry>> {
                *self.revalidated.lock().unwrap() = true;
                Ok(vec![])
            }
            fn acquire_runner_release(
                &self,
                _: &str,
                _: &[String],
            ) -> Result<super::super::RunnerReleasePrefetch> {
                assert!(
                    *self.revalidated.lock().unwrap(),
                    "revalidation must finish first"
                );
                self.acquiring.send(()).unwrap();
                self.refreshed
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .expect("extensions refresh before acquisition is joined");
                Err(Error::internal_unexpected("download failed"))
            }
            fn upgrade_configured_runners(
                &self,
                _: Option<&str>,
                _: &[String],
                _: &[ExtensionUpgradeEntry],
                _: bool,
                _: Option<&homeboy_core::runtime_promotion::RuntimePromotionLease>,
            ) -> Result<(Vec<RunnerUpgradeEntry>, Vec<RunnerUpgradeEntry>)> {
                Ok((vec![], vec![]))
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            let (acquiring, started) = mpsc::channel();
            let (refreshed, refresh_started) = mpsc::channel();
            register_runner_upgrade_provider(Box::new(Runners {
                revalidated: Mutex::new(false),
                acquiring,
                refreshed: Mutex::new(refresh_started),
            }));
            super::super::with_runner_upgrade(|p| {
                p.preflight_configured_runners_for_upgrade(&[], "1.2.3")
            })
            .unwrap();
            std::thread::scope(|scope| {
                let job = overlap_runner_release_acquisition(scope, Some("v1.2.3"), |tag| {
                    super::super::with_runner_upgrade(|p| p.acquire_runner_release(tag, &[]))
                })
                .unwrap();
                started.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(
                    !job.is_finished(),
                    "install runs while acquisition is in flight"
                );
                refresh_installed_extensions(None, None).unwrap();
                assert!(
                    !job.is_finished(),
                    "extension refresh precedes acquisition completion"
                );
                refreshed.send(()).unwrap();
                let (started_at, _, error, prefetched) = job.join().unwrap();
                assert!(prefetched.is_empty());
                assert!(started_at > 0);
                assert!(error.unwrap().contains("download failed"));
                assert!(
                    overlap_runner_release_acquisition(scope, None, |_| unreachable!()).is_none()
                );
            });
            let (acquiring, _) = mpsc::channel();
            let (_, refreshed) = mpsc::channel();
            register_runner_upgrade_provider(Box::new(Runners {
                revalidated: Mutex::new(false),
                acquiring,
                refreshed: Mutex::new(refreshed),
            }));
        });
    }

    #[test]
    fn runner_disposition_message_distinguishes_skipped_and_converged() {
        let converged = runner("0.301.2", "0.310.0", true);
        // #9842: an upgrade without runner selection must never claim convergence.
        for (skip, runners, expected, phrase, forbidden) in [
            (
                true,
                Vec::new(),
                RunnerConvergenceDisposition::Skipped,
                "runner convergence skipped",
                Some("converged"),
            ),
            (
                false,
                vec![converged],
                RunnerConvergenceDisposition::Converged,
                "configured runners converged",
                None,
            ),
        ] {
            let disposition = runner_convergence_disposition(skip, &runners, &[], Some("0.310.0"));
            assert_eq!(disposition, expected);
            let message = upgrade_message(
                true,
                Some("0.310.0"),
                None,
                disposition,
                &runners,
                &[],
                None,
            );
            assert!(message.contains(phrase), "{message}");
            if let Some(forbidden) = forbidden {
                assert!(!message.contains(forbidden), "{message}");
            }
        }
    }

    #[test]
    fn extension_status_distinguishes_skipped_and_not_run() {
        assert_eq!(
            extension_component_status(false, true, &[], &[]).status,
            "skipped"
        );
        assert_eq!(
            extension_component_status(false, false, &[], &[]).status,
            "not_run"
        );
        assert_eq!(
            extension_component_status(true, false, &[], &[]).status,
            "completed"
        );
    }

    #[test]
    fn source_divergence_skip_preserves_recovery_commands() {
        let commands = vec![
            "homeboy extension install https://example.com/current --id fixture --replace"
                .to_string(),
            "homeboy extension relink fixture <path to a checkout of the declared source>"
                .to_string(),
        ];
        let skip = extension_upgrade_skip(
            homeboy_extension_contract::update_output::UpdateSkippedEntry {
                extension_id: "fixture".to_string(),
                reason: format!("{} for fixture", lifecycle::LINKED_SOURCE_DIVERGENCE_PREFIX),
                hints: commands.clone(),
            },
        );
        assert!(skip.reason.starts_with("WARNING:"));
        assert_eq!(skip.recovery_commands, commands);
    }

    #[test]
    fn dirty_linked_checkout_is_reported_once_with_remedy_and_not_partial() {
        let skips = vec![
            ExtensionUpgradeSkip {
                extension_id: "wordpress".to_string(),
                reason: "Linked extension source repo has uncommitted changes for wordpress: src/plugin.php. Use --force to proceed, which applies the update over the listed changes.".to_string(),
                recovery_commands: Vec::new(),
            },
            ExtensionUpgradeSkip {
                extension_id: "woocommerce".to_string(),
                reason: "Linked extension source repo has uncommitted changes for woocommerce: src/plugin.php. Use --force to proceed, which applies the update over the listed changes.".to_string(),
                recovery_commands: Vec::new(),
            },
        ];
        let status = extension_component_status(true, false, &[], &skips);
        assert_ne!(status.status, "partial", "{status:?}");
        assert_eq!(status.summary.matches("uncommitted changes").count(), 1);
        assert!(status.summary.contains("remedy:"), "{status:?}");
        assert!(
            status.summary.contains("homeboy extension update"),
            "{status:?}"
        );
        let message = upgrade_message(
            true,
            Some("0.390.0"),
            None,
            RunnerConvergenceDisposition::Converged,
            &[],
            &[],
            Some(&status),
        );
        assert!(!message.contains("EXTENSIONS PARTIAL"), "{message}");
        assert!(!message.contains("PARTIAL:"), "{message}");
    }

    #[test]
    fn partial_extension_outcome_is_prominent_in_upgrade_message() {
        let skips = vec![ExtensionUpgradeSkip {
            extension_id: "wordpress".to_string(),
            reason: "extension source is unreachable".to_string(),
            recovery_commands: Vec::new(),
        }];
        let status = extension_component_status(true, false, &[], &skips);
        assert_eq!(status.status, "partial");
        let message = upgrade_message(
            true,
            Some("0.310.0"),
            None,
            RunnerConvergenceDisposition::Converged,
            &[],
            &[],
            Some(&status),
        );
        assert!(
            message.ends_with(". EXTENSIONS PARTIAL: 0 updated, 1 skipped (wordpress: extension source is unreachable)"),
            "{message}"
        );
        let plain = upgrade_message(
            true,
            Some("0.310.0"),
            None,
            RunnerConvergenceDisposition::Converged,
            &[],
            &[],
            Some(&component_status("completed", "1 updated, 0 skipped")),
        );
        assert!(!plain.contains("EXTENSIONS PARTIAL"), "{plain}");
    }

    #[test]
    fn runner_status_is_not_run_when_controller_blocks_convergence() {
        assert_eq!(
            runner_component_status(RunnerConvergenceDisposition::Skipped, &[], &[], true,).status,
            "not_run"
        );
    }

    #[test]
    fn targeted_runner_only_scope_names_exact_convergence_command() {
        let message = targeted_runner_message(
            "0.301.2",
            &["lab".to_string()],
            &[runner("0.301.2", "0.301.2", false)],
            &[],
        );

        assert!(message.starts_with("TARGETED RUNNER SCOPE"));
        assert!(message.contains("controller remains 0.301.2"));
        assert!(message.contains("homeboy upgrade --force --upgrade-runner lab"));

        let stale = targeted_runner_message(
            "0.301.2",
            &["lab".to_string()],
            &[runner("0.299.0", "0.299.0", false)],
            &[],
        );
        assert!(stale.starts_with("PARTIAL: TARGETED RUNNER SCOPE"));
    }
}

/// Release pinning and the deliberate-replacement gate (#11750).
///
/// These are the pure decisions behind `--version <TAG>`: which release a pin
/// resolves to, when a pin is refused, and why a pin has to bypass the
/// "already at the latest release" gate the way `--force` does.
#[cfg(test)]
mod pinned_release_tests {
    use super::*;
    use crate::upgrade::release_catalog::{ReleaseAsset, ReleaseEntry};

    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const MAC: &str = "aarch64-apple-darwin";

    fn release(tag: &str, targets: &[&str]) -> ReleaseEntry {
        let mut assets = Vec::new();
        for target in targets {
            assets.push(ReleaseAsset {
                name: format!("homeboy-{target}.tar.xz"),
            });
            assets.push(ReleaseAsset {
                name: format!("homeboy-{target}.tar.xz.sha256"),
            });
        }

        ReleaseEntry {
            tag_name: tag.to_string(),
            draft: false,
            prerelease: false,
            assets,
            body: String::new(),
        }
    }

    fn catalog() -> Vec<ReleaseEntry> {
        vec![
            release("v0.333.0", &[MAC]),
            release("v0.332.0", &[LINUX, MAC]),
            release("v0.331.0", &[LINUX, MAC]),
        ]
    }

    /// The escape the issue asked for: reach `v0.332.0` deliberately while
    /// `v0.333.0` is the newest tag and has no asset for this platform.
    #[test]
    fn a_pin_resolves_to_the_requested_release_and_its_target() {
        let selected = resolve_pinned_release(&catalog(), "v0.332.0", Some(LINUX))
            .expect("pinned release resolves");

        assert_eq!(selected.tag, "v0.332.0");
        assert_eq!(selected.version, "0.332.0");
        assert_eq!(selected.target.as_deref(), Some(LINUX));
        assert_eq!(
            selected.asset_url().as_deref(),
            Some("https://github.com/Extra-Chill/homeboy/releases/download/v0.332.0/homeboy-x86_64-unknown-linux-gnu.tar.xz")
        );
    }

    /// Pinning a release that cannot install here must fail before any binary
    /// mutation, naming the target it looked for and the releases that would
    /// work — the information the bare 404 withheld.
    #[test]
    fn a_pin_without_this_targets_asset_is_refused_with_alternatives() {
        let error = resolve_pinned_release(&catalog(), "v0.333.0", Some(LINUX))
            .expect_err("an uninstallable pin must not be attempted");

        assert!(
            error.message.contains(LINUX),
            "refusal must name the target triple: {}",
            error.message
        );
        assert!(
            error.hints.iter().any(|hint| hint
                .message
                .contains("homeboy-x86_64-unknown-linux-gnu.tar.xz")),
            "refusal must name the asset it looked for: {:?}",
            error.hints
        );
        assert!(
            error.details.to_string().contains("v0.332.0"),
            "refusal must offer an installable release: {}",
            error.details
        );
    }

    #[test]
    fn a_pin_to_an_unpublished_release_is_refused() {
        let error = resolve_pinned_release(&catalog(), "v9.9.9", Some(LINUX))
            .expect_err("an unpublished pin must not be attempted");

        assert!(error.message.contains("v9.9.9"), "{}", error.message);
        assert!(
            error.details.to_string().contains("v0.332.0"),
            "{}",
            error.details
        );
    }

    /// An undetermined target means asset availability was never verified. The
    /// pin still resolves — the operator asked for it — but nothing pretends a
    /// triple was established.
    #[test]
    fn a_pin_on_an_undetermined_target_resolves_without_claiming_verification() {
        let selected =
            resolve_pinned_release(&catalog(), "v0.333.0", None).expect("pinned release resolves");

        assert_eq!(selected.tag, "v0.333.0");
        assert!(selected.target.is_none());
        assert!(selected.asset_url().is_none());
    }

    /// Without this, `--version <older tag>` reports "already at latest" and
    /// installs nothing, which is exactly the dead end the pin exists to break.
    #[test]
    fn a_pin_is_as_deliberate_as_force_at_the_release_gate() {
        assert!(controller_replacement_is_deliberate(
            false,
            Some("v0.332.0")
        ));
        assert!(controller_replacement_is_deliberate(true, None));
        assert!(!controller_replacement_is_deliberate(false, None));

        // The gate itself must then proceed on the deliberate flag alone, with
        // no source decision and no available release update.
        assert!(controller_replacement_proceeds(
            controller_replacement_is_deliberate(false, Some("v0.332.0")),
            None,
            false
        ));
    }

    /// A pin names a release asset, so an install method that does not download
    /// one must refuse it rather than silently install something else.
    #[test]
    fn a_pin_is_refused_for_install_methods_that_download_no_release_asset() {
        assert!(validate_pinned_version(Some("v0.332.0"), InstallMethod::Binary).is_ok());
        assert!(validate_pinned_version(None, InstallMethod::Source).is_ok());

        for method in [InstallMethod::Source, InstallMethod::Homebrew] {
            let error = validate_pinned_version(Some("v0.332.0"), method)
                .expect_err("a pin is meaningless without a release download");
            assert!(
                error
                    .hints
                    .iter()
                    .any(|hint| hint.message.contains("--method binary")),
                "refusal must offer the method that honors a pin: {:?}",
                error.hints
            );
        }
    }

    #[test]
    fn an_omitted_method_infers_binary_for_a_pin_and_detects_otherwise() {
        let (method, inferred) = resolve_install_method(None, Some("v0.332.0"), || {
            panic!("a release pin must not use the detected cargo install method")
        });
        assert_eq!(method, InstallMethod::Binary);
        assert!(inferred);
        assert!(validate_pinned_version(Some("v0.332.0"), method).is_ok());

        let (method, inferred) = resolve_install_method(None, None, || InstallMethod::Homebrew);
        assert_eq!(method, InstallMethod::Homebrew);
        assert!(!inferred);
    }

    #[test]
    fn an_explicit_incompatible_method_with_a_pin_fails_closed() {
        for method in [InstallMethod::Source, InstallMethod::Homebrew] {
            let (resolved, inferred) =
                resolve_install_method(Some(method), Some("v0.332.0"), || {
                    panic!("explicit methods must not trigger detection")
                });

            assert_eq!(resolved, method);
            assert!(!inferred);
            validate_pinned_version(Some("v0.332.0"), resolved)
                .expect_err("an explicit incompatible method must reject the pin");
        }
    }

    #[test]
    fn no_installable_release_anywhere_names_the_target_and_the_newest_tag() {
        let selection = release_catalog::select_installable(
            &[release("v0.333.0", &[MAC]), release("v0.332.0", &[MAC])],
            Some(LINUX),
        );

        let error = no_installable_release_error(&selection, Some(LINUX));

        assert!(error.message.contains(LINUX), "{}", error.message);
        assert!(error.message.contains("v0.333.0"), "{}", error.message);
    }
}

#[cfg(test)]
mod promoted_daemon_tests {
    use super::{promoted_daemon_start, PromotedDaemonStart};

    const OLD: &str = "homeboy 0.391.1+old";
    const NEW: &str = "homeboy 0.391.2+new";

    #[test]
    fn upgrade_starts_no_daemon_beside_a_service_managed_store_peer() {
        // (invoking identity, resident running, resident identity, exact lease,
        // decision without a managed peer, decision with one)
        for (invoking, running, resident, lease, without_peer, with_peer) in [
            // A stale resident with the exact lease restarts from the installed
            // binary, whichever binary invokes; live jobs re-arm their resume.
            (
                OLD,
                true,
                Some(OLD),
                true,
                PromotedDaemonStart::RestartInstalledBinary,
                PromotedDaemonStart::RestartInstalledBinary,
            ),
            (
                NEW,
                true,
                Some(OLD),
                true,
                PromotedDaemonStart::RestartInstalledBinary,
                PromotedDaemonStart::RestartInstalledBinary,
            ),
            // A dead lease can still name a build, but it is not a resident.
            (
                OLD,
                false,
                Some(OLD),
                true,
                PromotedDaemonStart::InstalledBinary,
                PromotedDaemonStart::ServedByManagedPeer,
            ),
            (
                NEW,
                false,
                None,
                false,
                PromotedDaemonStart::InProcess,
                PromotedDaemonStart::ServedByManagedPeer,
            ),
            (
                OLD,
                true,
                Some(NEW),
                true,
                PromotedDaemonStart::AlreadyInstalled,
                PromotedDaemonStart::AlreadyInstalled,
            ),
            (
                NEW,
                true,
                Some(NEW),
                true,
                PromotedDaemonStart::InProcess,
                PromotedDaemonStart::InProcess,
            ),
            (
                OLD,
                true,
                Some(OLD),
                false,
                PromotedDaemonStart::MissingLease,
                PromotedDaemonStart::MissingLease,
            ),
        ] {
            for (managed, expected) in [(false, without_peer), (true, with_peer)] {
                let consulted = std::cell::Cell::new(false);
                let decision =
                    promoted_daemon_start(invoking, NEW, running, resident, lease, || {
                        consulted.set(true);
                        managed.then(|| "homeboy-runner.service serves this store".to_string())
                    });
                assert_eq!(
                    decision, expected,
                    "{invoking} {running} {resident:?} {lease} {managed}"
                );
                assert_eq!(consulted.get(), !running);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod installed_controller_phase_tests {
    use super::convergence_tests::runner;
    use super::*;
    use homeboy_test_support::write_executable;
    use serde_json::json;

    #[test]
    fn failed_installed_daemon_start_reports_its_cause() {
        use homeboy_core::test_support::{with_isolated_home, EnvVarGuard};

        with_isolated_home(|home| {
            // Keep git and other tools visible to tests running concurrently.
            let _path = EnvVarGuard::set(
                "PATH",
                format!(
                    "{}:{}",
                    home.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            );
            let binary = home.path().join("homeboy");
            write_executable(
                &binary,
                &format!(
                    "#!/bin/sh\n[ \"$*\" = 'daemon ensure-running' ] || exit 2\nprintf '%s\\n' 'refusing to start fixture API_TOKEN=fixture-secret-123' >&2\nprintf '%s' '{}'\nexit 42\n",
                    json!({"api_key": "fixture-json-secret-456", "summary": "é".repeat(1024)}),
                ),
                0o755,
            )
            .unwrap();

            let error = start_installed_daemon("homeboy 99.0.0", None).unwrap_err();
            assert!(error.message.contains("exit status: 42"), "{error}");
            assert!(
                error.message.contains("refusing to start fixture"),
                "{error}"
            );
            assert!(error.message.contains("API_TOKEN=[REDACTED]"), "{error}");
            assert!(
                error.message.contains(r#""api_key":"[REDACTED]""#),
                "{error}"
            );
            for secret in ["fixture-secret-123", "fixture-json-secret-456"] {
                assert!(!error.to_string().contains(secret));
                assert!(!error.details.to_string().contains(secret));
            }
            assert!(error.message.ends_with('…'), "{error}");
            assert!(error.message.len() < 1500, "{error}");
        });
    }

    fn extension_result(skipped_details: serde_json::Value) -> serde_json::Value {
        json!({"data": {
            "command": "extension.update_all",
            "updated": [{"extension_id": "fixture", "old_version": "1.0.0",
                         "new_version": "2.0.0", "linked": false}],
            "skipped": [],
            "skipped_details": skipped_details,
        }})
    }

    #[test]
    fn extension_phase_adopts_the_installed_controllers_result() {
        use homeboy_core::test_support::{with_isolated_home, EnvVarGuard};

        with_isolated_home(|home| {
            let _path = EnvVarGuard::set(
                "PATH",
                format!(
                    "{}:{}",
                    home.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            );
            let binary = home.path().join("homeboy");
            let reason = format!("{DIRTY_LINKED_PREFIX}: fixture checkout");
            let mut result =
                extension_result(json!([{"extension_id": "linked", "reason": reason}]));
            result["data"]["skipped"] = json!(["linked"]);
            for exit in [0, 1] {
                write_executable(
                    &binary,
                    &format!("#!/bin/sh\n[ \"$#\" = 6 ] && [ \"$*\" = 'extension update --all --placement local --for-release' ] || exit 2\nprintf '%s\\n' '{result}'\nexit {exit}\n"),
                    0o755,
                )
                .unwrap();
                let (updated, skipped) =
                    refresh_installed_extensions(None, Some("99.0.0")).unwrap();
                assert_eq!(updated.len(), 1);
                assert_eq!(updated[0].extension_id, "fixture");
                assert_eq!(updated[0].new_version, "2.0.0");
                assert_eq!(skipped.len(), 1);
                assert_eq!(skipped[0].extension_id, "linked");
                assert_eq!(skipped[0].reason, reason);
                assert_eq!(
                    skipped[0].recovery_commands,
                    ["homeboy extension update linked --force"]
                );
            }
        });
    }

    #[test]
    fn extension_phase_refuses_a_result_without_skip_details() {
        use homeboy_core::test_support::{with_isolated_home, EnvVarGuard};

        with_isolated_home(|home| {
            let _path = EnvVarGuard::set(
                "PATH",
                format!(
                    "{}:{}",
                    home.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            );
            let binary = home.path().join("homeboy");
            let dir = homeboy_core::paths::extension("no-source").unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("no-source.json"),
                r#"{"name":"No source","version":"1.0.0"}"#,
            )
            .unwrap();
            let mut other = extension_result(json!([]));
            other["data"]["command"] = json!("extension.list");
            let mut old = extension_result(json!([]));
            old["data"]
                .as_object_mut()
                .unwrap()
                .remove("skipped_details");
            for (stdout, expected) in [
                (String::new(), "EOF"),
                (other.to_string(), "extension.list"),
                (old.to_string(), "skipped_details"),
            ] {
                write_executable(
                    &binary,
                    &format!("#!/bin/sh\nprintf '%s' '{stdout}'\n"),
                    0o755,
                )
                .unwrap();
                let reason = installed_controller_extension_phase(&binary).unwrap_err();
                assert!(reason.contains(expected), "{reason}");
                let (updated, skipped) =
                    refresh_installed_extensions(None, Some("99.0.0")).unwrap();
                assert!(updated.is_empty());
                assert_eq!(skipped.len(), 1);
                assert_eq!(skipped[0].extension_id, "no-source");
            }
        });
    }

    #[test]
    fn controller_upgrade_refreshes_an_extension_with_a_new_manifest_field() {
        use homeboy_core::test_support::{with_isolated_home, EnvVarGuard};
        use homeboy_engine_primitives::content_hash::sha256_file;

        // Model the old controller's strict archive policy without the new field.
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct OldArchivePolicy {
            #[serde(rename = "path_pattern")]
            _path_pattern: String,
        }

        with_isolated_home(|home| {
            let extension_dir = homeboy_core::paths::extension("fixture").unwrap();
            std::fs::create_dir_all(&extension_dir).unwrap();
            let installed_manifest = extension_dir.join("fixture.json");
            let old_manifest = json!({"name": "Fixture", "version": "1.0.0"});
            std::fs::write(&installed_manifest, old_manifest.to_string()).unwrap();
            let policy = json!({"path_pattern": "*", "direct_install_probe_command": "true"});
            let Err(error) = serde_json::from_value::<OldArchivePolicy>(policy.clone()) else {
                panic!("old controller must reject the new field");
            };
            assert!(error
                .to_string()
                .contains("unknown field `direct_install_probe_command`"));
            let new_manifest = json!({"name": "Fixture", "version": "2.0.0",
                                      "deploy": {"archive_install": [policy]}});
            let available_manifest = home.path().join("available.json");
            std::fs::write(&available_manifest, new_manifest.to_string()).unwrap();

            let tools = home.path().join("tools");
            std::fs::create_dir(&tools).unwrap();
            write_executable(
                &tools.join("homeboy"),
                "#!/bin/sh\necho 'homeboy 1.0.0'\n",
                0o755,
            )
            .unwrap();
            let _path = EnvVarGuard::set(
                "PATH",
                format!("{}:{}", tools.display(), std::env::var("PATH").unwrap()),
            );
            let candidate = tools.join("candidate");
            let payload = extension_result(json!([]));
            let schema = homeboy_core::observation::store::CURRENT_SCHEMA_VERSION;
            write_executable(
                &candidate,
                &format!(
                    r#"#!/bin/sh
set -e
case "$*" in
  '--version') echo 'homeboy 99.0.0' ;;
  '--observation-schema-version') echo '{schema}' ;;
  'self identity') echo '{{"version":"99.0.0"}}' ;;
  'extension update --all --placement local --for-release')
    cp '{}' '{}'
    printf '%s\n' '{payload}' ;;
  'upgrade --runner-only') echo '{{"data":{{"outcome":"runner_only"}}}}' ;;
  *) exit 2 ;;
esac
"#,
                    available_manifest.display(),
                    installed_manifest.display()
                ),
                0o755,
            )
            .unwrap();
            let binaries = super::super::release_slot::binaries_dir().unwrap();
            let sha = sha256_file(&candidate).unwrap();
            let slot = binaries.join(format!("homeboy-{sha}"));
            std::fs::create_dir_all(&slot).unwrap();
            std::fs::rename(&candidate, slot.join("homeboy")).unwrap();
            std::fs::write(binaries.join(".release-v99.0.0.sha256"), sha).unwrap();

            let catalog = json!([{"tag_name": "v99.0.0", "assets": [
                {"name": "homeboy-x86_64-unknown-linux-gnu.tar.xz"},
                {"name": "homeboy-x86_64-unknown-linux-gnu.tar.xz.sha256"},
                {"name": "homeboy-aarch64-unknown-linux-gnu.tar.xz"},
                {"name": "homeboy-aarch64-unknown-linux-gnu.tar.xz.sha256"},
                {"name": "homeboy-aarch64-apple-darwin.tar.xz"},
                {"name": "homeboy-aarch64-apple-darwin.tar.xz.sha256"}
            ]}]);
            release_catalog::tests::with_catalog_server("200 OK", &catalog.to_string(), |_| {
                TEST_SKIP_DAEMON_CONVERGENCE.set(true);
                let result = run_upgrade_with_operation(
                    false,
                    Some(InstallMethod::Binary),
                    false,
                    true,
                    false,
                    &[],
                    None,
                    Some("v99.0.0"),
                );
                TEST_SKIP_DAEMON_CONVERGENCE.set(false);
                let result = result.unwrap();
                assert!(result.upgraded);
                assert_eq!(result.exit_code(), 0);
                assert!(result.extension_skips.is_empty());
                assert_eq!(result.extensions_updated.len(), 1);
                assert_eq!(result.extensions_updated[0].new_version, "2.0.0");
                let installed =
                    homeboy_core::extension::catalog::load_extension("fixture").unwrap();
                assert_eq!(installed.version, "2.0.0");
                assert_eq!(
                    installed.deploy_archive_installs()[0]
                        .direct_install_probe_command
                        .as_deref(),
                    Some("true")
                );
            });
        });
    }

    /// The runner phase runs under the installed controller's policy (#20126):
    /// its `upgrade --runner-only` result is adopted, and a binary that cannot
    /// produce one (an older release, or a different command outcome) is
    /// refused so the caller converges runners itself.
    #[test]
    fn runner_phase_adopts_only_the_installed_controllers_runner_only_result() {
        let entry = serde_json::to_string(&runner("0.1.0", "0.2.0", true)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("args");
        for (stdout, exit, adopted) in [
            (
                format!(r#"{{"data":{{"outcome":"runner_only","runners_updated":[{entry}]}}}}"#),
                1,
                true,
            ),
            (String::new(), 2, false),
            (
                format!(r#"{{"data":{{"outcome":"updated","runners_updated":[{entry}]}}}}"#),
                0,
                false,
            ),
        ] {
            let binary = dir.path().join("homeboy");
            write_executable(
                &binary,
                &format!(
                    "#!/bin/sh\necho \"$@\" > '{}'\ncat <<'JSON'\n{stdout}\nJSON\nexit {exit}\n",
                    args_file.display()
                ),
                0o755,
            )
            .unwrap();

            let result = installed_controller_runner_phase(&binary, &["lab".to_string()], false);

            assert_eq!(
                std::fs::read_to_string(&args_file).unwrap().trim(),
                "upgrade --runner-only --upgrade-runner lab"
            );
            match result {
                Ok((updated, skipped)) => {
                    assert!(adopted, "unexpected adoption of {stdout}");
                    assert_eq!(updated, [runner("0.1.0", "0.2.0", true)]);
                    assert!(skipped.is_empty());
                }
                Err(reason) => {
                    assert!(!adopted, "refused a runner-only result: {reason}");
                    assert!(reason.contains("without a valid runner-phase result"));
                }
            }
        }
    }
}
