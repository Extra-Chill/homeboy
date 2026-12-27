use std::path::Path;

use homeboy_core::artifact_inputs;
use homeboy_core::component::Component;
use homeboy_core::context::RemoteProjectContext;
use homeboy_core::error::Result;
use homeboy_core::project::Project;
use homeboy_engine_primitives::phase_timing::PhaseTimer;

use super::super::effect::{remote_version_after_deploy_effect, PostDeployVerification};
use super::super::generated_artifacts::GeneratedBuildArtifactCleanupGuard;
use super::super::lifecycle::DeployObservation;
use super::super::phase_clock;
use super::super::planning::{calculate_directory_size, format_bytes};
use super::super::safety_and_artifact::{
    deploy_artifact, deploy_via_git, ArtifactInstall, OverrideInstall,
};
use super::super::types::{ComponentDeployResult, DeployConfig, DeployResult};
use super::super::version_overrides::{
    find_deploy_verification, is_self_deploy, run_post_deploy_hooks, InstallOverride,
};
use super::prepare::PreparedComponentDeploy;

/// Deploy a component via git push strategy.
pub(super) struct GitDeployInput<'a> {
    pub(super) component: &'a Component,
    pub(super) config: &'a DeployConfig,
    pub(super) ctx: &'a RemoteProjectContext,
    pub(super) base_path: &'a str,
    pub(super) install_dir: &'a str,
    pub(super) project: &'a Project,
    pub(super) local_version: Option<String>,
    pub(super) remote_version: Option<String>,
    pub(super) observation: Option<&'a mut DeployObservation>,
}

pub(super) fn execute_git_deploy(input: GitDeployInput<'_>) -> ComponentDeployResult {
    let GitDeployInput {
        component,
        config,
        ctx,
        base_path,
        install_dir,
        project,
        local_version,
        remote_version,
        observation,
    } = input;
    let git_config = component.git_deploy.clone().unwrap_or_default();
    let deploy_result = deploy_via_git(
        &ctx.client,
        install_dir,
        &git_config,
        local_version.as_deref(),
        observation,
    );

    match deploy_result {
        Ok(DeployResult {
            success: true,
            exit_code,
            mut phase_timings,
            ..
        }) => {
            if let Ok(Some(summary)) = cleanup_build_dependencies(component, config) {
                homeboy_core::log_status!("deploy", "Cleanup: {}", summary);
            }
            let hooks = run_component_hooks(
                &mut phase_timings,
                ctx,
                component,
                project,
                install_dir,
                base_path,
            );

            ComponentDeployResult::new(component, base_path)
                .with_status("deployed")
                .with_versions(local_version.clone(), local_version)
                .with_remote_path(install_dir.to_string())
                .with_deploy_exit_code(Some(exit_code))
                .with_post_deploy_hooks(hooks)
                .with_phase_timings(phase_timings.into_report())
        }
        Ok(DeployResult {
            error, exit_code, ..
        }) => ComponentDeployResult::failed(
            component,
            base_path,
            local_version,
            remote_version,
            error.unwrap_or_default(),
        )
        .with_remote_path(install_dir.to_string())
        .with_deploy_exit_code(Some(exit_code)),
        Err(err) => ComponentDeployResult::failed(
            component,
            base_path,
            local_version,
            remote_version,
            err.to_string(),
        )
        .with_remote_path(install_dir.to_string()),
    }
}

/// Let a host-owned command apply the selected release, without uploading files.
pub(super) fn execute_command_deploy(
    prepared: &PreparedComponentDeploy,
    ctx: &RemoteProjectContext,
    base_path: &str,
    project: &Project,
    observation: Option<&mut DeployObservation>,
) -> ComponentDeployResult {
    use super::super::effect::observe_remote_version_from_applied_tree;
    use super::super::types::compare_deployed_versions;
    use homeboy_core::release_state::ComponentStatus;

    let component = &prepared.component;
    let install_dir = &prepared.install_dir;
    let row = ComponentDeployResult::new(component, base_path)
        .with_versions(
            prepared.local_version.clone(),
            prepared.remote_version.clone(),
        )
        .with_remote_path(install_dir.clone())
        .with_artifact_path(None);
    let Some(apply) = component
        .deploy_config()
        .command_deploy
        .map(|config| config.apply.as_str())
        .filter(|apply| !apply.trim().is_empty())
    else {
        return row
            .with_status("failed")
            .with_error("Command deploy requires a non-empty command_deploy.apply".to_string());
    };
    let Some(target) = prepared
        .local_version
        .as_deref()
        .filter(|version| semver::Version::parse(version).is_ok())
    else {
        return row
            .with_status("failed")
            .with_error("Command deploy requires a semantic target version".to_string());
    };
    if let Some(observation) = observation {
        if let Err(error) = observation.phase("extract", true) {
            return row.with_status("failed").with_error(error.to_string());
        }
    }

    let mut timer = PhaseTimer::new();
    let subject = phase_clock::component_subject(&component.id);
    let output = phase_clock::time(&mut timer, &subject, "install", || {
        ctx.client
            .execute_without_retry(&apply.replace("{{version}}", target))
    });
    let row = row.with_deploy_exit_code(Some(output.exit_code));
    match output.exit_code {
        0 => {}
        75 => {
            return row
                .with_status("deferred")
                .with_warnings(vec![
                    "Host command deferred deployment (exit 75)".to_string()
                ])
                .with_phase_timings(timer.into_report())
        }
        code => {
            return row
                .with_status("failed")
                .with_error(format!(
                    "Host command failed (exit {code})\nstdout: {}\nstderr: {}",
                    output.stdout, output.stderr
                ))
                .with_phase_timings(timer.into_report())
        }
    }

    let observed = phase_clock::time(&mut timer, &subject, "verify.version", || {
        observe_remote_version_from_applied_tree(component, project, base_path, &ctx.client)
    });
    let verified = matches!(
        compare_deployed_versions(Some(target), observed.as_deref()),
        ComponentStatus::UpToDate | ComponentStatus::BehindRemote
    );
    if !verified {
        return row.with_versions(prepared.local_version.clone(), observed.clone())
            .with_status("applied_unverified").with_error(format!(
            "Host command completed, but the remote version ({}) could not be verified as at least {target}. Reverify with 'homeboy deploy --project {} --component {} --check'.",
            observed.as_deref().unwrap_or("unreadable"), project.id, component.id,
        )).with_phase_timings(timer.into_report());
    }
    let hooks = run_component_hooks(&mut timer, ctx, component, project, install_dir, base_path);
    row.with_status("deployed")
        .with_versions(prepared.local_version.clone(), observed)
        .with_post_deploy_hooks(hooks)
        .with_phase_timings(timer.into_report())
}

/// Deploy a single file component via atomic SCP.
pub(super) struct FileDeployInput<'a> {
    pub(super) component: &'a Component,
    pub(super) ctx: &'a RemoteProjectContext,
    pub(super) base_path: &'a str,
    pub(super) install_dir: &'a str,
    pub(super) project: &'a Project,
    pub(super) local_version: Option<String>,
    pub(super) remote_version: Option<String>,
    pub(super) observation: Option<&'a mut DeployObservation>,
}

/// Deploy a single file component via atomic SCP.
///
/// File components (`deploy_strategy: "file"`) skip build entirely — the
/// `local_path` IS the artifact. The `remote_path` (resolved into `install_dir`)
/// is treated as the full destination file path, not a directory.
///
/// The parent directory is created on the remote if it doesn't exist.
/// Upload uses atomic SCP (temp file + mv) to prevent partial writes.
pub(super) fn execute_file_deploy(input: FileDeployInput<'_>) -> ComponentDeployResult {
    let FileDeployInput {
        component,
        ctx,
        base_path,
        install_dir,
        project,
        local_version,
        remote_version,
        observation,
    } = input;
    let local_path = Path::new(&component.local_path);

    if !local_path.exists() {
        let error = format!("Source file does not exist: {}", component.local_path);
        return failed_file_deploy_result(
            component,
            base_path,
            &local_version,
            &remote_version,
            error,
        );
    }

    if !local_path.is_file() {
        let error = format!(
            "Component '{}' has deploy_strategy 'file' but local_path is not a file: {}",
            component.id, component.local_path
        );
        return failed_file_deploy_result(
            component,
            base_path,
            &local_version,
            &remote_version,
            error,
        );
    }

    // Create the parent directory on the remote (not the file path itself!)
    let remote_parent = Path::new(install_dir)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or(".");

    let mkdir_cmd = format!(
        "mkdir -p {}",
        homeboy_core::engine::shell::quote_path(remote_parent)
    );
    if let Some(observation) = observation {
        if let Err(error) = observation.phase("transfer", true) {
            return ComponentDeployResult::failed(
                component,
                base_path,
                local_version,
                remote_version,
                error.to_string(),
            );
        }
    }
    let mut timer = PhaseTimer::new();
    let started = std::time::Instant::now();
    homeboy_core::log_status!("deploy", "Ensuring remote directory: {}", remote_parent);
    let mkdir_output = ctx.client.execute(&mkdir_cmd);
    if !mkdir_output.success {
        return ComponentDeployResult::failed(
            component,
            base_path,
            local_version,
            remote_version,
            format!("Failed to create remote directory: {}", mkdir_output.stderr),
        );
    }

    // Upload via atomic SCP (temp file + mv)
    homeboy_core::log_status!(
        "deploy",
        "Deploying file: {} -> {}",
        local_path.display(),
        install_dir
    );

    let deploy_result = super::super::transfer::upload_file(&ctx.client, local_path, install_dir);

    match deploy_result {
        Ok(super::super::types::DeployResult {
            success: true,
            exit_code,
            ..
        }) => {
            let subject = phase_clock::component_subject(&component.id);
            phase_clock::record(&mut timer, &subject, "transfer", started);
            // Fix ownership if configured
            let started = std::time::Instant::now();
            if let Some(owner) = component.remote_owner.as_deref() {
                let chown_cmd = format!(
                    "chown {} {}",
                    homeboy_core::error::posix_quote_arg(owner),
                    homeboy_core::engine::shell::quote_path(install_dir)
                );
                let chown_output = ctx.client.execute(&chown_cmd);
                if !chown_output.success {
                    homeboy_core::log_status!(
                        "deploy",
                        "Warning: could not set ownership to {}: {}",
                        owner,
                        chown_output.stderr
                    );
                }
            }

            phase_clock::record(&mut timer, &subject, "permissions", started);
            let hooks =
                run_component_hooks(&mut timer, ctx, component, project, install_dir, base_path);

            ComponentDeployResult::new(component, base_path)
                .with_status("deployed")
                .with_versions(local_version.clone(), local_version)
                .with_remote_path(install_dir.to_string())
                .with_deploy_exit_code(Some(exit_code))
                .with_post_deploy_hooks(hooks)
                .with_phase_timings(timer.into_report())
        }
        Ok(super::super::types::DeployResult {
            error, exit_code, ..
        }) => ComponentDeployResult::failed(
            component,
            base_path,
            local_version,
            remote_version,
            error.unwrap_or_default(),
        )
        .with_remote_path(install_dir.to_string())
        .with_deploy_exit_code(Some(exit_code)),
        Err(err) => ComponentDeployResult::failed(
            component,
            base_path,
            local_version,
            remote_version,
            err.to_string(),
        )
        .with_remote_path(install_dir.to_string()),
    }
}

fn failed_file_deploy_result(
    component: &Component,
    base_path: &str,
    local_version: &Option<String>,
    remote_version: &Option<String>,
    error: String,
) -> ComponentDeployResult {
    ComponentDeployResult::failed(
        component,
        base_path,
        local_version.clone(),
        remote_version.clone(),
        error,
    )
}

/// Deploy a component via artifact upload (rsync / extension override).
pub(super) fn execute_artifact_deploy(
    prepared: &PreparedComponentDeploy,
    install_override: Option<&InstallOverride>,
    ctx: &RemoteProjectContext,
    base_path: &str,
    project: &Project,
    observation: Option<&mut DeployObservation>,
) -> ComponentDeployResult {
    let component = &prepared.component;
    let _generated_cleanup_guard = GeneratedBuildArtifactCleanupGuard::new(
        Path::new(&component.local_path),
        prepared.cleanup_local_artifact,
    );
    let inputs = match checked_artifact(prepared, base_path) {
        Ok(inputs) => inputs,
        Err(result) => return result,
    };
    let install_dir = &prepared.install_dir;
    let verification = find_deploy_verification(install_dir);
    let install = match install_override {
        Some(install) => ArtifactInstall::Override(OverrideInstall {
            config: &install.config,
            extension: &install.extension,
            site_root: Some(base_path),
            domain: project.domain.as_deref(),
            cli_path: component.cli_path.as_deref(),
        }),
        None => ArtifactInstall::Extract(component.extract_command.as_deref()),
    };
    let deploy_result = deploy_artifact(
        &ctx.client,
        prepared.artifact_path.as_ref().expect("checked artifact"),
        install_dir,
        &install,
        verification.as_ref(),
        component.remote_owner.as_deref(),
        observation,
    );
    finish_artifact_deploy(prepared, ctx, base_path, project, inputs, deploy_result)
}

#[allow(clippy::result_large_err)]
pub(super) fn checked_artifact(
    prepared: &PreparedComponentDeploy,
    base_path: &str,
) -> std::result::Result<Vec<artifact_inputs::ResolvedArtifactInput>, ComponentDeployResult> {
    let component = &prepared.component;
    let install_dir = &prepared.install_dir;
    let Some(artifact_path) = prepared.artifact_path.as_ref() else {
        let result = ComponentDeployResult::failed(
            component,
            base_path,
            prepared.local_version.clone(),
            prepared.remote_version.clone(),
            format!(
                "Component '{}' has no resolved build artifact",
                component.id
            ),
        )
        .with_build_exit_code(prepared.build_exit_code);
        return Err(with_prepared_artifact_source(result, prepared));
    };
    // Hash the artifact once for both the post-preflight drift check and the
    // canonical release asset check.
    let actual_sha256 = (prepared.payload_sha256.is_some()
        || prepared.canonical_release_artifact.is_some())
    .then(|| crate::sha256_file(artifact_path));
    if let (Some(expected_manifest), Some(expected_sha256)) =
        (&prepared.package_manifest, &prepared.payload_sha256)
    {
        let exclusions = homeboy_core::component::resolve_component_scope(
            component,
            homeboy_core::component::ScopeCommand::Deploy,
        )
        .exclude;
        let manifest_matches =
            super::super::content_manifest::package_manifest(artifact_path, &exclusions)
                .is_ok_and(|manifest| manifest == *expected_manifest);
        let sha_matches = actual_sha256.as_ref().is_some_and(|sha256| {
            sha256
                .as_ref()
                .is_ok_and(|sha256| sha256 == expected_sha256)
        });
        if !manifest_matches || !sha_matches {
            let result = ComponentDeployResult::failed(
                component,
                base_path,
                prepared.local_version.clone(),
                prepared.remote_version.clone(),
                "prepared package changed after preflight; refusing transfer".to_string(),
            )
            .with_remote_path(install_dir.to_string())
            .with_build_exit_code(prepared.build_exit_code);
            return Err(with_prepared_artifact_source(result, prepared));
        }
    }
    if let Some(artifact) = prepared.canonical_release_artifact.as_ref() {
        let verified = match actual_sha256.as_ref() {
            Some(Ok(actual)) => super::super::content_manifest::verify_archive_digest(
                artifact_path,
                actual,
                artifact,
            ),
            Some(Err(error)) => Err(error.clone()),
            None => super::super::content_manifest::verify_archive_hash(artifact_path, artifact),
        };
        if let Err(error) = verified {
            let result = ComponentDeployResult::failed(
                component,
                base_path,
                prepared.local_version.clone(),
                prepared.remote_version.clone(),
                super::super::content_manifest::diagnostic_text(&error),
            )
            .with_remote_path(install_dir.to_string())
            .with_build_exit_code(prepared.build_exit_code);
            return Err(with_prepared_artifact_source(result, prepared));
        }
    }
    match artifact_inputs::resolve_metadata(component) {
        Ok(inputs) => Ok(inputs),
        Err(err) => {
            let result = ComponentDeployResult::failed(
                component,
                base_path,
                prepared.local_version.clone(),
                prepared.remote_version.clone(),
                err.to_string(),
            )
            .with_remote_path(install_dir.to_string())
            .with_build_exit_code(prepared.build_exit_code);
            Err(with_prepared_artifact_source(result, prepared))
        }
    }
}

pub(super) fn finish_artifact_deploy(
    prepared: &PreparedComponentDeploy,
    ctx: &RemoteProjectContext,
    base_path: &str,
    project: &Project,
    artifact_input_metadata: Vec<artifact_inputs::ResolvedArtifactInput>,
    deploy_result: Result<DeployResult>,
) -> ComponentDeployResult {
    let component = &prepared.component;
    let config = &prepared.config;
    let install_dir = prepared.install_dir.as_str();
    match deploy_result {
        Ok(DeployResult {
            success: true,
            exit_code,
            effect,
            mut phase_timings,
            warnings: install_warnings,
            ..
        }) => {
            let subject = phase_clock::component_subject(&component.id);
            let verification =
                phase_clock::time(&mut phase_timings, &subject, "verify.version", || {
                    remote_version_after_deploy_effect(
                        component,
                        project,
                        base_path,
                        &ctx.client,
                        effect.as_ref(),
                        post_deploy_expected_version(prepared),
                    )
                });
            let reported_remote_version = match verification {
                Ok(PostDeployVerification::Verified(version)) => version,
                Ok(PostDeployVerification::AppliedUnverified(error)) => {
                    let result = ComponentDeployResult::applied_unverified(
                        component,
                        base_path,
                        prepared.local_version.clone(),
                        prepared.remote_version.clone(),
                        error,
                    )
                    .with_remote_path(install_dir.to_string())
                    .with_artifact_inputs(artifact_input_metadata)
                    .with_build_exit_code(prepared.build_exit_code)
                    .with_deploy_exit_code(Some(exit_code))
                    .with_warnings(install_warnings.clone())
                    .with_phase_timings(phase_timings.into_report());
                    return with_prepared_artifact_source(result, prepared);
                }
                Err(error) => {
                    let result = ComponentDeployResult::failed(
                        component,
                        base_path,
                        prepared.local_version.clone(),
                        prepared.remote_version.clone(),
                        error,
                    )
                    .with_remote_path(install_dir.to_string())
                    .with_artifact_inputs(artifact_input_metadata)
                    .with_build_exit_code(prepared.build_exit_code)
                    .with_deploy_exit_code(Some(exit_code))
                    .with_warnings(install_warnings.clone())
                    .with_phase_timings(phase_timings.into_report());
                    return with_prepared_artifact_source(result, prepared);
                }
            };

            if prepared.cleanup_local_artifact {
                cleanup_deploy_build_artifact(
                    component,
                    prepared.artifact_path.as_ref().expect("checked artifact"),
                );
            }

            if let Ok(Some(summary)) = cleanup_build_dependencies(component, config) {
                homeboy_core::log_status!("deploy", "Cleanup: {}", summary);
            }
            if is_self_deploy(component) {
                homeboy_core::log_status!(
                    "deploy",
                    "Deployed '{}' binary. Remote processes will use the new version on next invocation.",
                    component.id
                );
            }
            let hooks = run_component_hooks(
                &mut phase_timings,
                ctx,
                component,
                project,
                install_dir,
                base_path,
            );

            let result = ComponentDeployResult::new(component, base_path)
                .with_status("deployed")
                .with_versions(prepared.local_version.clone(), reported_remote_version)
                .with_remote_path(install_dir.to_string())
                .with_artifact_inputs(artifact_input_metadata)
                .with_build_exit_code(prepared.build_exit_code)
                .with_deploy_exit_code(Some(exit_code))
                .with_warnings(install_warnings)
                .with_post_deploy_hooks(hooks)
                .with_phase_timings(phase_timings.into_report());
            with_prepared_artifact_source(result, prepared)
        }
        Ok(DeployResult {
            success: false,
            exit_code,
            error,
            warnings,
            ..
        }) => {
            let result = ComponentDeployResult::failed(
                component,
                base_path,
                prepared.local_version.clone(),
                prepared.remote_version.clone(),
                error.unwrap_or_default(),
            )
            .with_remote_path(install_dir.to_string())
            .with_build_exit_code(prepared.build_exit_code)
            .with_deploy_exit_code(Some(exit_code))
            .with_warnings(warnings);
            with_prepared_artifact_source(result, prepared)
        }
        Err(err) => {
            let result = ComponentDeployResult::failed(
                component,
                base_path,
                prepared.local_version.clone(),
                prepared.remote_version.clone(),
                err.to_string(),
            )
            .with_remote_path(install_dir.to_string())
            .with_build_exit_code(prepared.build_exit_code);
            with_prepared_artifact_source(result, prepared)
        }
    }
}

/// Run the component's `post:deploy` hooks (extension, project, and component
/// scope) as the timed `hooks` phase.
fn run_component_hooks(
    timer: &mut PhaseTimer,
    ctx: &RemoteProjectContext,
    component: &Component,
    project: &Project,
    install_dir: &str,
    base_path: &str,
) -> Vec<crate::types::PostDeployHookEvidence> {
    let subject = phase_clock::component_subject(&component.id);
    phase_clock::time(timer, &subject, "hooks", || {
        run_post_deploy_hooks(&ctx.client, component, project, install_dir, base_path)
    })
}

pub(super) fn post_deploy_expected_version(prepared: &PreparedComponentDeploy) -> Option<&String> {
    prepared
        .config
        .prepared_artifact
        .as_ref()
        .map(|artifact| &artifact.version)
        .or(prepared.local_version.as_ref())
}

fn with_prepared_artifact_source(
    mut result: ComponentDeployResult,
    prepared: &PreparedComponentDeploy,
) -> ComponentDeployResult {
    if let Some(source) = prepared.artifact_source {
        result = result.with_artifact_source(source);
    }
    result
}

/// Remove the local build artifact created for a deploy.
///
/// `homeboy build` intentionally leaves a package for humans to inspect. During
/// `homeboy deploy`, that same package is transient plumbing and should not
/// leave a clean checkout dirty after the upload succeeds.
pub(super) fn cleanup_deploy_build_artifact(component: &Component, artifact_path: &Path) {
    let local_path = Path::new(&component.local_path);
    if !artifact_path.starts_with(local_path) || !artifact_path.exists() || !artifact_path.is_file()
    {
        return;
    }

    let size_before = artifact_path.metadata().map(|m| m.len()).unwrap_or(0);
    match std::fs::remove_file(artifact_path) {
        Ok(()) => {
            homeboy_core::log_status!(
                "cleanup",
                "Removed deploy artifact {} (freed {})",
                artifact_path.display(),
                format_bytes(size_before)
            );
            cleanup_empty_artifact_dirs(local_path, artifact_path.parent());
        }
        Err(err) => {
            homeboy_core::log_status!(
                "cleanup",
                "Warning: failed to remove deploy artifact {}: {}",
                artifact_path.display(),
                err
            );
        }
    }
}

fn cleanup_empty_artifact_dirs(local_path: &Path, start_dir: Option<&Path>) {
    let Some(mut dir) = start_dir else {
        return;
    };

    while dir.starts_with(local_path) && dir != local_path {
        match std::fs::remove_dir(dir) {
            Ok(()) => {
                dir = match dir.parent() {
                    Some(parent) => parent,
                    None => break,
                };
            }
            Err(_) => break,
        }
    }
}

/// Clean up build dependencies from component's local_path after successful deploy.
/// This is a best-effort operation - failures are logged but do not fail the deploy.
fn cleanup_build_dependencies(
    component: &Component,
    config: &DeployConfig,
) -> Result<Option<String>> {
    if !component.auto_cleanup {
        return Ok(None);
    }

    if config.keep_deps {
        return Ok(Some("skipped (--keep-deps flag)".to_string()));
    }

    if super::super::orchestration_ref_checkout::is_disposable_source(Path::new(
        &component.local_path,
    )) {
        return Ok(Some("skipped (disposable exact-ref checkout)".to_string()));
    }

    let mut cleanup_paths = Vec::new();
    if let Some(ref extensions) = component.extensions {
        for extension_id in extensions.keys() {
            if let Ok(manifest) = homeboy_core::extension::catalog::load_extension(extension_id) {
                if let Some(ref build) = manifest.build {
                    cleanup_paths.extend(build.cleanup_paths.iter().cloned());
                }
            }
        }
    }

    if cleanup_paths.is_empty() {
        return Ok(Some(
            "skipped (no cleanup paths configured in extensions)".to_string(),
        ));
    }

    let local_path = Path::new(&component.local_path);
    let mut cleaned_paths = Vec::new();
    let mut total_bytes_freed = 0u64;

    for cleanup_path in &cleanup_paths {
        let full_path = local_path.join(cleanup_path);

        if !full_path.exists() {
            continue;
        }

        // Calculate size before deletion
        let size_before = if full_path.is_dir() {
            calculate_directory_size(&full_path).unwrap_or(0)
        } else {
            full_path.metadata().map(|m| m.len()).unwrap_or(0)
        };

        // Attempt to remove the path
        let cleanup_result = if full_path.is_dir() {
            std::fs::remove_dir_all(&full_path)
        } else {
            std::fs::remove_file(&full_path)
        };

        match cleanup_result {
            Ok(()) => {
                cleaned_paths.push(cleanup_path.clone());
                total_bytes_freed += size_before;
                homeboy_core::log_status!(
                    "cleanup",
                    "Removed {} (freed {})",
                    cleanup_path,
                    format_bytes(size_before)
                );
            }
            Err(e) => {
                homeboy_core::log_status!(
                    "cleanup",
                    "Warning: failed to remove {}: {}",
                    cleanup_path,
                    e
                );
                // Don't return error - cleanup is best-effort
            }
        }
    }

    if cleaned_paths.is_empty() {
        Ok(Some("no paths needed cleanup".to_string()))
    } else {
        let summary = format!(
            "cleaned {} path(s), freed {}",
            cleaned_paths.len(),
            format_bytes(total_bytes_freed)
        );
        Ok(Some(summary))
    }
}
