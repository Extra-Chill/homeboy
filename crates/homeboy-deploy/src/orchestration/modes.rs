use std::collections::HashMap;
use std::path::Path;

use homeboy_core::component::{resolve_component_scope, Component, ScopeCommand};
use homeboy_core::error::{Error, Result};
use homeboy_core::git::release_download::{ReleaseArtifactLease, ReleaseArtifactStore};
use homeboy_core::project::Project;
use homeboy_core::server::SshClient;

use super::super::execution::{
    rejects_unbound_artifact, release_artifact_plan, resolve_planned_release_artifact,
    ReleaseArtifactPlan, UNBOUND_ARTIFACT,
};
use super::super::orchestration_ref_checkout::resolve_exact_ref;
use super::super::orchestration_tag_checkout::{
    deploy_tag_for_version, latest_default_deploy_tag, TagCheckout,
};
use super::super::planning::{
    calculate_component_status_with_git_cache, calculate_release_state, ExtensionSkippedComponent,
    GitProbeCache, PlannedComponents,
};
use super::super::types::{
    compare_deployed_versions, ComponentDeployResult, ComponentStatus, DeployArtifactSource,
    DeployConfig, DeployOrchestrationResult, DeploySummary,
};

/// Check mode: return component status without building or deploying.
pub(super) struct CheckModeInput<'a> {
    /// Data root resolved by the deploy boundary. Check mode reads receipts
    /// the apply path later writes and invalidates, so all three must address
    /// the same home (#7505).
    pub(super) data_root: &'a std::path::Path,
    pub(super) components: &'a [Component],
    pub(super) local_versions: &'a HashMap<String, String>,
    pub(super) remote_versions: &'a HashMap<String, String>,
    pub(super) extension_skipped: &'a [ExtensionSkippedComponent],
    pub(super) project: &'a Project,
    pub(super) base_path: &'a str,
    pub(super) config: &'a DeployConfig,
    pub(super) client: &'a SshClient,
    pub(super) canonical_packages: &'a HashMap<String, ReleaseArtifactLease>,
    pub(super) unavailable_canonical_packages: &'a HashMap<String, Error>,
}

pub(super) fn run_check_mode(input: CheckModeInput<'_>) -> DeployOrchestrationResult {
    let CheckModeInput {
        data_root,
        components,
        local_versions,
        remote_versions,
        extension_skipped,
        project,
        base_path,
        config,
        client,
        canonical_packages,
        unavailable_canonical_packages,
    } = input;
    let mut git_probe_cache = GitProbeCache::default();
    let mut results: Vec<ComponentDeployResult> = components
        .iter()
        .map(|c| {
            if c.deploy_config().is_command_deploy() {
                let local = local_versions.get(&c.id).cloned();
                let remote = remote_versions.get(&c.id).cloned();
                let status = super::super::types::compare_deployed_versions(local.as_deref(), remote.as_deref());
                return ComponentDeployResult::new_for_project(c, project, base_path)
                    .with_status("checked")
                    .with_versions(local, remote)
                    .with_component_status(status);
            }
            let mut status =
                calculate_component_status_with_git_cache(c, remote_versions, &mut git_probe_cache);
            let release_state = calculate_release_state(c);
            let prepared = config
                .prepared_artifact
                .as_ref()
                .filter(|artifact| artifact.component_id == c.id);
            let target = super::super::path_roots::resolve_effective_remote_path(project, c, base_path)
                .unwrap_or_default();
            let manifest = if let Some(artifact) = prepared {
                super::super::content_manifest::compare_prepared_archive(
                    std::path::Path::new(artifact.effective_path()),
                    &target,
                    client,
                    &resolve_component_scope(c, ScopeCommand::Deploy).exclude,
                    artifact,
                )
            } else if let Some(package) = canonical_packages.get(&c.id) {
                match super::super::content_manifest::verify_archive_hash(&package.path, package) {
                    Ok(()) => super::super::content_manifest::compare_archive(
                        &package.path,
                        &target,
                        client,
                        &resolve_component_scope(c, ScopeCommand::Deploy).exclude,
                        Some(package),
                    ),
                    Err(error) => {
                        super::super::content_manifest::canonical_package_unavailable_for_artifact(
                            super::super::content_manifest::diagnostic_text(&error),
                            package,
                        )
                    }
                }
            } else if let Some(error) = unavailable_canonical_packages.get(&c.id) {
                super::super::content_manifest::canonical_package_unavailable(
                    super::super::content_manifest::diagnostic_text(error),
                    c.build_artifact.as_deref(),
                )
            } else {
                let version = remote_versions.get(&c.id).map(String::as_str).unwrap_or_default();
                match super::super::receipt::load(
                    data_root,
                    project,
                    &c.id,
                    &target,
                    version,
                    &resolve_component_scope(c, ScopeCommand::Deploy).exclude,
                ) {
                    Ok(Some(receipt)) => super::super::content_manifest::compare_saved_package_manifest(
                        &receipt.manifest,
                        &target,
                        client,
                        &receipt.exclusions,
                        receipt.provenance(),
                    ),
                    Ok(None) => super::super::content_manifest::local_build_package_unavailable(
                        "canonical package is unavailable in check mode and no deployed-package receipt matches this target and version".to_string(),
                        c.build_artifact.as_deref(),
                    ),
                    Err(error) => super::super::content_manifest::local_build_package_unavailable(
                        format!(
                            "deployed-package receipt unavailable: {}",
                            super::super::content_manifest::diagnostic_text(&error)
                        ),
                        c.build_artifact.as_deref(),
                    ),
                }
            };
            if manifest.status == "missing" {
                status = ComponentStatus::Missing;
            } else if manifest.status == "different" && matches!(status, ComponentStatus::UpToDate)
            {
                status = ComponentStatus::RemoteModified;
            } else if manifest.status == "different" && !matches!(status, ComponentStatus::UpToDate)
            {
                status = ComponentStatus::MixedDrift;
            } else if manifest.status == "unavailable" && matches!(status, ComponentStatus::UpToDate)
            {
                status = ComponentStatus::VersionUpToDateContentUnverified;
            }
            let mut result = ComponentDeployResult::new_for_project(c, project, base_path)
                .with_status("checked")
                .with_versions(
                    local_versions.get(&c.id).cloned(),
                    remote_versions.get(&c.id).cloned(),
                )
                .with_component_status(status)
                .with_content_manifest(manifest)
                .with_source_identity(c, config.head);
            if let Some(package) = canonical_packages.get(&c.id) {
                result = result
                    .with_artifact_path(Some(package.path.display().to_string()))
                    .with_artifact_source(DeployArtifactSource::ReleaseAsset);
            }
            if let Some(state) = release_state {
                result = result.with_release_state(state);
            }
            result
        })
        .collect();

    // Append components skipped because a required extension is not installed, so the
    // check-mode diff reports per-component status for the whole project (issue #4587).
    let skipped_results = extension_skipped_results(extension_skipped, project, base_path);
    let skipped = skipped_results.len() as u32;
    results.extend(skipped_results);

    let total = results.len() as u32;
    DeployOrchestrationResult {
        results,
        summary: DeploySummary {
            total,
            succeeded: 0,
            failed: 0,
            skipped,
        },
        deploy_run_id: None,
    }
}

/// Build check-mode result rows for components skipped due to missing extensions.
///
/// Each row is `status: "skipped"` with a warning explaining the missing extension,
/// so operators see `skipped: missing extension <id>` instead of the whole pass aborting.
pub(super) fn extension_skipped_results(
    extension_skipped: &[ExtensionSkippedComponent],
    project: &Project,
    base_path: &str,
) -> Vec<ComponentDeployResult> {
    extension_skipped
        .iter()
        .map(|skip| {
            let component = Component {
                id: skip.id.clone(),
                ..Default::default()
            };
            ComponentDeployResult::new_for_project(&component, project, base_path)
                .skipped(skip.skip_reason, &skip.reason)
        })
        .collect()
}

/// Report a candidate that was already prepared for exact-ref content comparison.
pub(super) fn outdated_preview_result(
    prepared: &crate::execution::PreparedComponentDeploy,
    project: &Project,
    base_path: &str,
    identity: Option<&super::super::orchestration_ref_checkout::ExactRefIdentity>,
    selection_reason: Option<&str>,
) -> Result<ComponentDeployResult> {
    let component = &prepared.component;
    let mut result = ComponentDeployResult::new_for_project(component, project, base_path)
        .with_status(if selection_reason.is_some() {
            "planned"
        } else {
            "current"
        })
        .with_versions(
            prepared.local_version.clone(),
            prepared.remote_version.clone(),
        )
        .with_source_identity(component, prepared.config.head)
        .with_artifact_path(None);
    if let Some(identity) = identity {
        result = result
            .with_deployed_ref(identity.requested_ref.clone())
            .with_exact_ref_identity(
                &identity.requested_ref,
                &identity.resolved_sha,
                &identity.source,
                &identity.resolution_mode,
            );
    }
    if selection_reason.is_some() {
        result = result.with_deployment_log(
            component,
            prepared.remote_version.clone(),
            prepared.artifact_path.as_deref(),
        );
    }
    result.warnings.push(format!(
        "outdated selection: {}",
        selection_reason.unwrap_or("remote version and recorded content match")
    ));
    if let Some(source) = prepared.artifact_source {
        result = result.with_artifact_source(source);
    }
    if crate::route::resolve(project, &component.id, &prepared.config)
        == crate::route::DeployTarget::Server
    {
        result.warnings.push(
            crate::route::server_route_disclosure(component, project, &prepared.config)
                .unwrap_or_else(|| {
                    "deployment route: standard (no project deployment provider target selected)"
                        .to_string()
                }),
        );
    }
    if let Some(path) = prepared.artifact_path.as_deref() {
        let digest = match &prepared.payload_sha256 {
            Some(digest) => digest.clone(),
            None => crate::sha256_file(path)?,
        };
        let root = homeboy_core::extension::build::cache::directory()
            .ok_or_else(|| Error::internal_io("Build cache directory is unavailable", None))?;
        let exported = export_preview_package(&root, path, &digest)?;
        result.artifact_path = Some(exported.display().to_string());
        result.content_key = Some(prepared.build_key.clone().unwrap_or(digest));
    }
    Ok(result)
}

/// Keep a named, byte-addressed copy independent of both the source checkout
/// and the run-scoped prepared payload. Publish atomically for concurrent runs.
fn export_preview_package(
    cache_root: &std::path::Path,
    source: &std::path::Path,
    digest: &str,
) -> Result<std::path::PathBuf> {
    let directory = cache_root.join("deploy-preview").join(digest);
    let io_error = |error| {
        Error::internal_io(
            format!("Could not export deploy preview package: {error}"),
            Some(directory.display().to_string()),
        )
    };
    let filename = source.file_name().ok_or_else(|| {
        Error::internal_io(
            "Prepared package has no filename",
            Some(source.display().to_string()),
        )
    })?;
    std::fs::create_dir_all(&directory).map_err(io_error)?;
    let destination = directory.join(filename);
    if !crate::sha256_file(&destination).is_ok_and(|existing| existing == digest) {
        let temporary = tempfile::NamedTempFile::new_in(&directory).map_err(io_error)?;
        std::fs::copy(source, temporary.path()).map_err(io_error)?;
        temporary
            .persist(&destination)
            .map_err(|error| io_error(error.error))?;
    }
    destination.canonicalize().map_err(io_error)
}

/// Export release packages without running the build or apply lifecycle.
pub(super) fn run_release_package_preview(
    planned: &PlannedComponents,
    project: &Project,
    base_path: &str,
    config: &DeployConfig,
    store: &mut ReleaseArtifactStore,
    command_targets: &crate::command_target::CommandTargets,
    client: &SshClient,
) -> Result<DeployOrchestrationResult> {
    let mut results = Vec::with_capacity(planned.components.len());
    for component in &planned.components {
        let local = super::super::planning::local_deploy_version(component);
        let remote = planned
            .remote_versions
            .as_ref()
            .and_then(|versions| versions.get(&component.id));
        if !super::super::release_source::uses_release_package(component) {
            results.extend(
                run_dry_run_mode(
                    std::slice::from_ref(component),
                    &local
                        .map(|version| (component.id.clone(), version))
                        .into_iter()
                        .collect(),
                    &remote
                        .map(|version| (component.id.clone(), version.clone()))
                        .into_iter()
                        .collect(),
                    project,
                    base_path,
                    config,
                    command_targets,
                )?
                .results
                .into_iter()
                .map(|mut row| {
                    complete_install_preview(
                        &mut row, component, project, base_path, client, config,
                    );
                    row
                }),
            );
            continue;
        }
        let not_shipping = planned.preview_only.get(&component.id);
        let tag = if let Some(installed) = remote.filter(|version| {
            compare_deployed_versions(local.as_deref(), Some(version))
                == ComponentStatus::BehindRemote
        }) {
            // A remote ahead of the latest release will not be downgraded.
            // Preview the package that will still be installed after deploy.
            deploy_tag_for_version(component, installed)
        } else {
            super::required_release_tag(
                component,
                release_artifact_plan(component, config, false, false),
            )
        };
        let artifact = match tag
            .and_then(|tag| resolve_planned_release_artifact(component, config, &tag, store))
        {
            Ok(artifact) => artifact,
            Err(error) => {
                results.push(
                    ComponentDeployResult::new_for_project(component, project, base_path)
                        .with_versions(local, remote.cloned())
                        .with_release_asset_failure(&error),
                );
                continue;
            }
        };
        let root = homeboy_core::extension::build::cache::directory()
            .ok_or_else(|| Error::internal_io("Build cache directory is unavailable", None))?;
        let path = export_preview_package(&root, &artifact.path, &artifact.sha256)?;
        let mut row = ComponentDeployResult::new_for_project(component, project, base_path)
            .with_status(if not_shipping.is_some() {
                "current"
            } else {
                "planned"
            })
            .with_versions(local, remote.cloned())
            .with_deployed_ref(artifact.tag.clone())
            .with_artifact_source(DeployArtifactSource::ReleaseAsset)
            .with_artifact_path(Some(path.display().to_string()));
        row.content_key = Some(artifact.sha256.clone());
        if crate::route::resolve(project, &component.id, config)
            == crate::route::DeployTarget::Server
        {
            if let Some(disclosure) =
                crate::route::server_route_disclosure(component, project, config)
            {
                row.warnings.push(disclosure);
            }
        }
        if let Some(reason) = not_shipping {
            row.warnings.push(format!("outdated selection: {reason}"));
        } else {
            row = row.with_deployment_log(component, remote.cloned(), Some(&path));
        }
        complete_install_preview(&mut row, component, project, base_path, client, config);
        results.push(row);
    }
    Ok(DeployOrchestrationResult {
        summary: DeploySummary {
            total: results.len() as u32,
            failed: results.iter().filter(|row| row.status == "failed").count() as u32,
            ..DeploySummary::default()
        },
        results,
        deploy_run_id: None,
    })
}

/// Plan-only dry-run mode: return planned results without building or deploying.
pub(super) fn run_dry_run_mode(
    components: &[Component],
    local_versions: &HashMap<String, String>,
    remote_versions: &HashMap<String, String>,
    project: &Project,
    base_path: &str,
    config: &DeployConfig,
    command_targets: &crate::command_target::CommandTargets,
) -> Result<DeployOrchestrationResult> {
    let mut git_probe_cache = GitProbeCache::default();
    let results: Vec<ComponentDeployResult> = components
        .iter()
        .map(|c| {
            let status = if config.check {
                calculate_component_status_with_git_cache(c, remote_versions, &mut git_probe_cache)
            } else {
                ComponentStatus::Unknown
            };
            let mut result = ComponentDeployResult::new_for_project(c, project, base_path)
                .with_status("planned")
                .with_versions(
                    local_versions.get(&c.id).cloned(),
                    remote_versions.get(&c.id).cloned(),
                )
                .with_source_identity(c, config.head);
            if let Some(requested_ref) = config.requested_ref_for(&c.id) {
                let identity = if let Some(resolved_sha) = config.resolved_ref_for(&c.id) {
                    super::super::orchestration_ref_checkout::ExactRefIdentity {
                        requested_ref: requested_ref.to_string(),
                        resolved_sha: resolved_sha.to_string(),
                        source: c.local_path.clone(),
                        resolution_mode: "release-set-preflight".to_string(),
                    }
                } else {
                    resolve_exact_ref(c, requested_ref)?
                };
                if let Some(artifact) = config.prepared_artifact.as_ref() {
                    artifact.validate_exact_source(
                        &c.id,
                        config.expected_version.as_deref(),
                        &identity.resolved_sha,
                    )?;
                }
                result = result.with_exact_ref_identity(
                    &identity.requested_ref,
                    &identity.resolved_sha,
                    &identity.source,
                    &identity.resolution_mode,
                );
                result.warnings.push(format!(
                    "source: {}; resolution mode: {}; requested ref: {}; resolved SHA: {}; plan: materialize detached temporary worktree and build exact commit; destination: {}",
                    identity.source,
                    identity.resolution_mode,
                    identity.requested_ref,
                    identity.resolved_sha,
                    result.remote_path.as_deref().unwrap_or("unresolved")
                ));
            }
            let deploy_ref = if let Some(target) = command_targets.get(&c.id) {
                Some(target.tag.clone())
            } else {
                planned_deploy_ref(c, config)?
            };
            if let Some(deploy_ref) = deploy_ref {
                result = result.with_deployed_ref(deploy_ref);
            }
            if config.expected_version.is_some() && config.requested_ref_for(&c.id).is_none() {
                if let Some(artifact) = config.prepared_artifact.as_ref() {
                    artifact.validate(&c.id, config.expected_version.as_deref())?;
                }
            }
            result = with_dry_run_artifact_plan(result, c, config);
            let previous_version = result.remote_version.clone();
            // A release-asset plan only has a URL, not a downloaded payload.
            let artifact_path = config
                .prepared_artifact
                .as_ref()
                .filter(|artifact| {
                    result.artifact_source == Some(DeployArtifactSource::Prepared)
                        && artifact.component_id == c.id
                })
                .map(|artifact| Path::new(artifact.effective_path()));
            result = result.with_deployment_log(c, previous_version, artifact_path);
            if crate::route::resolve(project, &c.id, config) == crate::route::DeployTarget::Server {
                result.warnings.push(
                    crate::route::server_route_disclosure(c, project, config).unwrap_or_else(|| {
                        "deployment route: standard (no project deployment provider target selected)"
                            .to_string()
                    }),
                );
            }
            if config.check {
                result = result.with_component_status(status);
            }
            Ok(result.validate_version_downgrade(config))
        })
        .collect::<Result<Vec<_>>>()?;

    let failed = results
        .iter()
        .filter(|result| result.status == "failed")
        .count() as u32;
    let total = results.len() as u32;
    Ok(DeployOrchestrationResult {
        results,
        summary: DeploySummary {
            total,
            succeeded: 0,
            failed,
            skipped: 0,
        },
        deploy_run_id: None,
    })
}

/// Disclose an unchecked install route or check it without staging an archive.
/// An unresolved remote path is left to the existing path validation.
pub(super) fn complete_install_preview(
    row: &mut ComponentDeployResult,
    component: &Component,
    project: &Project,
    base_path: &str,
    client: &SshClient,
    config: &DeployConfig,
) {
    use crate::version_overrides::{install_runtime_vars, resolve_install_override};
    use homeboy_core::engine::template::{render_map, TemplateVars};
    use homeboy_core::error::posix_quote_arg;

    if row.status != "planned" {
        return;
    }
    if config.package_only {
        row.warnings
            .push("package-only preview: install route was not checked".into());
        return;
    }
    let Some(target) = row.remote_path.as_deref() else {
        return;
    };
    let Some(install) = resolve_install_override(component, project, target, base_path, client)
    else {
        return;
    };
    let Some(policy) = install.archive else {
        return;
    };
    let Some(layout) = policy.release_layout else {
        row.warnings
            .push("archive install route: direct directory install".into());
        return;
    };
    row.warnings
        .push("archive install route: release layout".into());
    homeboy_core::log_status!("deploy", "{}: release layout", component.id);
    let precondition = layout.validate().and_then(|()| {
        let Some(command) = layout.precondition_command.as_deref() else {
            return Ok(());
        };
        let vars = install_runtime_vars(component, project, target, base_path, &install.extension);
        let command = format!(
            "target={}\nparent={}\n( {}\n)",
            posix_quote_arg(target),
            posix_quote_arg(&vars[TemplateVars::TARGET_PARENT_DIR]),
            render_map(command, &vars),
        );
        let output = client.execute(&command);
        if output.success {
            Ok(())
        } else {
            Err(format!(
                "exit {}: {} {}",
                output.exit_code,
                output.stdout.trim(),
                output.stderr.trim()
            )
            .trim_end()
            .to_owned())
        }
    });
    if let Err(error) = precondition {
        row.status = "failed".into();
        row.error = Some(format!(
            "component `{}` in project `{}`: release layout precondition failed: {error}",
            component.id, project.id
        ));
    }
}

fn with_dry_run_artifact_plan(
    mut result: ComponentDeployResult,
    component: &Component,
    config: &DeployConfig,
) -> ComponentDeployResult {
    let deploy_config = component.deploy_config();
    let is_git_deploy = deploy_config.is_git_deploy();
    let is_file_deploy = deploy_config.is_file_deploy();
    if !deploy_config.uses_build_artifact() {
        return result;
    }

    if let Some(artifact) = config.prepared_artifact.as_ref() {
        result.warnings.push(format!(
            "artifact source: verified prepared artifact from commit {}; build phase: skipped; deploy phase: would upload prepared artifact",
            artifact.source_commit
        ));
        return result
            .with_artifact_path(Some(artifact.effective_path().to_string()))
            .with_artifact_source(DeployArtifactSource::Prepared);
    }

    match release_artifact_plan(component, config, is_git_deploy, is_file_deploy) {
        ReleaseArtifactPlan::Reuse { url, tag } => {
            result.warnings.push(format!(
                "artifact source: release asset for tag {tag}; build phase: skipped if asset is available; deploy phase: would upload downloaded asset"
            ));
            // The asset is not downloaded or verified in plan-only mode, so
            // keep reporting the local version; only a verified asset may
            // replace it.
            if config.expected_version.is_some() {
                result.warnings.push(UNBOUND_ARTIFACT.to_string());
            }
            result
                .with_artifact_path(Some(url))
                .with_artifact_source(DeployArtifactSource::ReleaseAsset)
        }
        ReleaseArtifactPlan::LocalBuild { reason } => {
            if rejects_unbound_artifact(config, component) {
                result
                    .warnings
                    .push(format!("release_asset not selected: {reason}"));
                result.warnings.push(UNBOUND_ARTIFACT.to_string());
                result.error = Some(UNBOUND_ARTIFACT.to_string());
                return result.with_status("failed");
            }
            // No local candidate is rejected here: the local build is the
            // selected payload, so there is nothing unbound to report.
            result.warnings.push(format!(
                "artifact source: local rebuild; reason: {reason}; build phase: would run before deploy; deploy phase: would upload local build_artifact"
            ));
            result.with_artifact_source(DeployArtifactSource::LocalBuild)
        }
    }
}

fn planned_deploy_ref(component: &Component, config: &DeployConfig) -> Result<Option<String>> {
    if component.is_file_component() {
        return Ok(None);
    }

    let path = &component.local_path;
    if let Some(requested_ref) = config.requested_ref_for(&component.id) {
        resolve_exact_ref(component, requested_ref)?;
        return Ok(Some(requested_ref.to_string()));
    }
    if config.head {
        return Ok(homeboy_core::engine::command::run_in_optional(
            path,
            "git",
            &["rev-parse", "--abbrev-ref", "HEAD"],
        )
        .map(|branch| format!("{} (HEAD)", branch)));
    }

    let tag = match config.pinned_release_asset(&component.id) {
        Some(pin) => pin.tag.clone(),
        None => latest_deploy_tag(component, config.expected_version.as_deref())?,
    };
    let tag_sha = homeboy_core::engine::command::run_in_optional(
        path,
        "git",
        &["rev-parse", "--short", &tag],
    );
    let head_ahead = homeboy_core::engine::command::run_in_optional(
        path,
        "git",
        &["rev-list", "--count", &format!("{}..HEAD", tag)],
    )
    .and_then(|out| out.trim().parse::<u32>().ok())
    .unwrap_or(0);

    Ok(Some(
        TagCheckout {
            component_id: component.id.clone(),
            tag,
            original_ref: String::new(),
            local_path: path.clone(),
            tag_sha,
            head_ahead,
        }
        .provenance_ref(),
    ))
}

fn latest_deploy_tag(component: &Component, expected_version: Option<&str>) -> Result<String> {
    if let Some(version) = expected_version {
        return deploy_tag_for_version(component, version);
    }

    // Shared with `execution::release_plan::deploy_release_tag` (#14813): a
    // component with no local checkout has no `git tag` to read, so this
    // consults its GitHub repository's latest release instead of only ever
    // reading local tags. Before this was unified, this call site kept the
    // local-tag-only read even after #14793 taught the release-asset lookup
    // the checkout-less fallback, so `deploy <project> <component>` with no
    // `--version` still failed "no version tags found" for a checkout-less
    // component.
    match latest_default_deploy_tag(component) {
        Ok(Some(tag)) => Ok(tag),
        Ok(None) => Err(Error::validation_invalid_argument(
            "deploy",
            format!(
                "Refusing to deploy '{}': no version tags found for default tagged deploy",
                component.id
            ),
            None,
            Some(vec![
                "Run `homeboy release` to create a tagged release first".to_string(),
                "Use `homeboy deploy --head` to deploy the current branch HEAD explicitly"
                    .to_string(),
            ]),
        )),
        Err(err) => Err(Error::git_command_failed(format!(
            "Could not read version tags for '{}': {}",
            component.id, err
        ))),
    }
}

#[cfg(test)]
mod tests {
    /// The data root of the isolated home each test below installs.
    ///
    /// Check mode reads receipts that the apply path writes and invalidates, so
    /// the test stands in for the deploy boundary and resolves once (#7505).
    fn test_data_root() -> std::path::PathBuf {
        homeboy_core::paths::homeboy_data().expect("data root")
    }

    use super::*;
    use crate::PreparedDeployArtifact;
    use std::collections::BTreeMap;

    #[test]
    fn exact_ref_dry_run_reports_identity_plan_and_destination_without_mutation() {
        let repo = tempfile::tempdir().expect("repo");
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            repo.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        std::fs::write(repo.path().join("payload.txt"), "reviewed\n").expect("payload");
        git(repo.path(), &["add", "payload.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "reviewed"]);
        git(repo.path(), &["branch", "reviewed"]);
        let sha = homeboy_test_support::git::output(repo.path(), &["rev-parse", "reviewed"]);
        let before_status =
            homeboy_test_support::git::output(repo.path(), &["status", "--porcelain=v1"]);
        let component = Component {
            id: "fixture".to_string(),
            local_path: repo.path().to_string_lossy().to_string(),
            remote_path: "components/fixture".to_string(),
            build_artifact: Some("build/fixture.zip".to_string()),
            ..Component::default()
        };
        let config = DeployConfig {
            component_ids: vec!["fixture".to_string()],
            dry_run: true,
            requested_ref: Some("reviewed".to_string()),
            ..Default::default()
        };

        let result = run_dry_run_mode(
            std::slice::from_ref(&component),
            &HashMap::new(),
            &HashMap::new(),
            &Project::default(),
            "/srv/site",
            &config,
            &HashMap::new(),
        )
        .expect("dry-run plan");
        let evidence = &result.results[0];

        assert_eq!(evidence.status, "planned");
        assert_eq!(evidence.requested_ref.as_deref(), Some("reviewed"));
        assert_eq!(evidence.resolved_sha.as_deref(), Some(sha.as_str()));
        assert_eq!(
            evidence.remote_path.as_deref(),
            Some("/srv/site/components/fixture")
        );
        assert!(evidence.warnings.iter().any(|warning| {
            warning.contains("materialize detached temporary worktree")
                && warning.contains("destination: /srv/site/components/fixture")
        }));
        assert_eq!(
            homeboy_test_support::git::output(repo.path(), &["status", "--porcelain=v1"]),
            before_status
        );
        assert_eq!(
            homeboy_test_support::git::output(repo.path(), &["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
    }

    /// A dry run previews the deployment log: the planned result keeps the
    /// version it would replace and the changelog entries at the deploy tag,
    /// not the working tree that has already moved past it (#20468).
    #[test]
    fn dry_run_previews_previous_version_and_changes_at_the_deploy_tag() {
        let repo = homeboy_test_support::git::repo();
        homeboy_test_support::git::commit_file(
            repo.path(),
            "CHANGELOG.md",
            "# Changelog\n\n## [1.2.0] - 2026-01-03\n### Fixed\n- third\n\n## [1.1.0] - 2026-01-02\n### Added\n- second\n\n## [1.0.0] - 2026-01-01\n### Added\n- first\n",
            "release 1.2.0",
        );
        homeboy_test_support::git::run(repo.path(), &["tag", "v1.2.0"]);
        homeboy_test_support::git::commit_file(
            repo.path(),
            "CHANGELOG.md",
            "# Changelog\n\n## [1.3.0] - 2026-01-04\n- unreleased to target\n",
            "release 1.3.0 without a tag",
        );
        let component = Component {
            id: "fixture".to_string(),
            local_path: repo.path().to_string_lossy().to_string(),
            remote_path: "components/fixture".to_string(),
            deploy_strategy: Some("git".to_string()),
            changelog_target: Some("CHANGELOG.md".to_string()),
            ..Component::default()
        };
        let config = DeployConfig {
            component_ids: vec!["fixture".to_string()],
            dry_run: true,
            ..Default::default()
        };
        let local_versions = HashMap::from([("fixture".to_string(), "1.2.0".to_string())]);
        let plan = |remote_versions: HashMap<String, String>| {
            run_dry_run_mode(
                std::slice::from_ref(&component),
                &local_versions,
                &remote_versions,
                &Project::default(),
                "/srv/site",
                &config,
                &HashMap::new(),
            )
            .expect("dry-run plan")
            .results
            .remove(0)
        };

        let upgrade = plan(HashMap::from([(
            "fixture".to_string(),
            "1.0.0".to_string(),
        )]));
        assert_eq!(upgrade.status, "planned");
        let evidence = serde_json::to_value(&upgrade).expect("serialize planned result");
        assert_eq!(evidence["previous_version"], "1.0.0");
        assert_eq!(
            evidence["changes"],
            serde_json::json!([
                {"version": "1.2.0", "type": "Fixed", "text": "third"},
                {"version": "1.1.0", "type": "Added", "text": "second"},
            ])
        );

        let fresh = serde_json::to_value(plan(HashMap::new())).expect("serialize fresh install");
        assert_eq!(fresh["previous_version"], serde_json::Value::Null);
        assert_eq!(fresh["changes"], serde_json::json!([]));
    }

    /// A component that builds a server artifact *and* declares a provider is
    /// dual-deliverable. The plan must name the deliverable it selected and the
    /// one it did not, so a server route is never a silent choice (#12853).
    /// `--target provider` is an operator decision, so the plan must not
    /// re-decide it back to the server route.
    #[test]
    fn dry_run_reports_server_route_unless_provider_is_targeted() {
        let component = Component {
            id: "fixture".to_string(),
            local_path: "/source/fixture".to_string(),
            remote_path: "wp-content/plugins/fixture".to_string(),
            deployment_provider: Some(homeboy_core::component::DeploymentProviderAttachment {
                extension: "fixture-provider".to_string(),
                provider: "fixture.deploy".to_string(),
                contract: None,
                policy: Some(serde_json::json!({ "repository": "shared" })),
            }),
            ..Component::default()
        };
        let project = Project {
            components: vec![homeboy_core::project::ProjectComponentAttachment {
                id: "fixture".to_string(),
                local_path: component.local_path.clone(),
                remote_path: Some(component.remote_path.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut config = DeployConfig::check_all_no_pull_head();
        config.check = false;
        config.all = false;
        config.component_ids = vec!["fixture".to_string()];
        config.dry_run = true;
        let plan = |config: &DeployConfig| {
            run_dry_run_mode(
                std::slice::from_ref(&component),
                &HashMap::new(),
                &HashMap::new(),
                &project,
                "/srv/site",
                config,
                &HashMap::new(),
            )
            .expect("dry-run plan")
        };

        let result = plan(&config);
        let route = result.results[0]
            .warnings
            .iter()
            .find(|warning| warning.starts_with("deployment route:"))
            .expect("the selected deployment route must be reported");
        assert!(route.starts_with("deployment route: server"));
        assert!(route.contains("this project selects no provider target"));
        assert!(route.contains("'fixture.deploy'"));
        assert!(route.contains("--target provider"));

        config.target = Some(crate::route::DeployTarget::Provider);
        assert!(!plan(&config).results[0]
            .warnings
            .iter()
            .any(|warning| warning.starts_with("deployment route: server")));
    }

    #[test]
    fn multi_ref_dry_run_resolves_each_component_ref_without_mutating_either_checkout() {
        let first_repo = tempfile::tempdir().expect("first repo");
        let second_repo = tempfile::tempdir().expect("second repo");
        for (repo, branch) in [(&first_repo, "first-ref"), (&second_repo, "second-ref")] {
            git(repo.path(), &["init", "-q"]);
            git(repo.path(), &["config", "user.name", "Homeboy Test"]);
            git(
                repo.path(),
                &["config", "user.email", "homeboy@example.test"],
            );
            std::fs::write(repo.path().join("payload.txt"), branch).expect("payload");
            git(repo.path(), &["add", "payload.txt"]);
            git(repo.path(), &["commit", "-q", "-m", branch]);
            git(repo.path(), &["branch", branch]);
        }
        let components = vec![
            Component {
                id: "first".to_string(),
                local_path: first_repo.path().to_string_lossy().to_string(),
                remote_path: "components/first".to_string(),
                build_artifact: Some("build/first.zip".to_string()),
                ..Component::default()
            },
            Component {
                id: "second".to_string(),
                local_path: second_repo.path().to_string_lossy().to_string(),
                remote_path: "components/second".to_string(),
                build_artifact: Some("build/second.zip".to_string()),
                ..Component::default()
            },
        ];
        let config = DeployConfig {
            component_ids: vec!["first".to_string(), "second".to_string()],
            dry_run: true,
            requested_refs: BTreeMap::from([
                ("first".to_string(), "first-ref".to_string()),
                ("second".to_string(), "second-ref".to_string()),
            ]),
            ..Default::default()
        };

        let result = run_dry_run_mode(
            &components,
            &HashMap::new(),
            &HashMap::new(),
            &Project::default(),
            "/srv/site",
            &config,
            &HashMap::new(),
        )
        .expect("multi-ref dry-run plan");

        assert_eq!(
            result.results[0].requested_ref.as_deref(),
            Some("first-ref")
        );
        assert_eq!(
            result.results[1].requested_ref.as_deref(),
            Some("second-ref")
        );

        let mut invalid_config = config.clone();
        invalid_config
            .requested_refs
            .insert("second".to_string(), "missing-ref".to_string());
        let error = run_dry_run_mode(
            &components,
            &HashMap::new(),
            &HashMap::new(),
            &Project::default(),
            "/srv/site",
            &invalid_config,
            &HashMap::new(),
        )
        .expect_err("an unresolved member ref must fail before any mutation");
        assert!(error.message.contains("missing-ref"));

        for repo in [&first_repo, &second_repo] {
            assert_eq!(
                homeboy_test_support::git::output(repo.path(), &["status", "--porcelain=v1"]),
                ""
            );
            assert_eq!(
                homeboy_test_support::git::output(
                    repo.path(),
                    &["worktree", "list", "--porcelain"]
                )
                .matches("worktree ")
                .count(),
                1
            );
        }
    }

    #[test]
    fn exact_ref_dry_run_reports_verified_prepared_artifact_strategy() {
        let repo = tempfile::tempdir().expect("repo");
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            repo.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        std::fs::write(repo.path().join("payload.txt"), "reviewed\n").expect("payload");
        git(repo.path(), &["add", "payload.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "reviewed"]);
        let sha = homeboy_test_support::git::output(repo.path(), &["rev-parse", "HEAD"]);
        let artifact_path = repo.path().join("fixture.zip");
        std::fs::write(&artifact_path, "prepared bytes").expect("artifact");
        let component = Component {
            id: "fixture".to_string(),
            local_path: repo.path().to_string_lossy().to_string(),
            remote_path: "components/fixture".to_string(),
            build_artifact: Some("build/fixture.zip".to_string()),
            ..Component::default()
        };
        let mut config = DeployConfig {
            component_ids: vec!["fixture".to_string()],
            dry_run: true,
            requested_ref: Some(sha.clone()),
            ..Default::default()
        };
        config.prepared_artifact = Some(PreparedDeployArtifact {
            component_id: "fixture".to_string(),
            path: artifact_path.display().to_string(),
            durable_path: artifact_path.display().to_string(),
            size_bytes: "prepared bytes".len() as u64,
            sha256: crate::sha256_file(&artifact_path).expect("sha"),
            version: String::new(),
            tag: "prepared".to_string(),
            source_commit: sha,
        });

        let result = run_dry_run_mode(
            std::slice::from_ref(&component),
            &HashMap::new(),
            &HashMap::new(),
            &Project::default(),
            "/srv/site",
            &config,
            &HashMap::new(),
        )
        .expect("dry-run plan");
        let evidence = &result.results[0];

        assert_eq!(
            evidence.artifact_source,
            Some(DeployArtifactSource::Prepared)
        );
        assert!(evidence
            .warnings
            .iter()
            .any(|warning| warning.contains("verified prepared artifact")));
    }

    #[cfg(unix)]
    #[test]
    fn release_changelog_dry_run_reads_prepared_zip_before_github_contents() {
        use std::io::Write;

        let _env = homeboy_core::test_support::env_lock();
        let _github = crate::test_support::OfflineGithub::with_binaries(
            "#!/bin/sh\nexit 1\n",
            "#!/bin/sh\nfor arg in \"$@\"; do last=\"$arg\"; done\n\
             case \"$last\" in\n\
               https://api.github.com/repos/acme/monorepo/releases/tags/widget-v1.2.0) printf '{}\\n200' ;;\n\
               https://api.github.com/repos/acme/monorepo/contents/plugins/widget/CHANGELOG.md?ref=widget-v1.2.0) printf '# Changelog\\n\\n## [1.2.0]\\n### Added\\n- from GitHub\\n\\n200' ;;\n\
               *) printf '\\n404' ;;\n\
             esac\n",
        );
        let temp = tempfile::tempdir().expect("fixture dir");
        let component = Component {
            id: "widget".to_string(),
            local_path: temp.path().join("missing").display().to_string(),
            release_source_subpath: Some("plugins/widget/".to_string()),
            remote_url: Some("https://github.com/acme/monorepo".to_string()),
            build_artifact: Some("widget.zip".to_string()),
            ..Default::default()
        };
        let path = temp.path().join("widget.zip");
        for (entry, version, tag, expected) in [
            (
                "widget/docs/CHANGELOG.md",
                "1.2.0",
                "widget-v1.2.0",
                Some("from the artifact"),
            ),
            (
                "widget/README.md",
                "1.2.0",
                "widget-v1.2.0",
                Some("from GitHub"),
            ),
            ("widget/README.md", "1.2.1", "v1.2.1", None),
        ] {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).expect("artifact"));
            zip.start_file(entry, zip::write::FileOptions::default())
                .expect("zip entry");
            zip.write_all(b"# Changelog\n\n## [1.2.0]\n### Added\n- from the artifact\n")
                .expect("entry contents");
            zip.finish().expect("finish zip");

            let result = run_dry_run_mode(
                std::slice::from_ref(&component),
                &HashMap::from([(component.id.clone(), version.to_string())]),
                &HashMap::from([(component.id.clone(), "1.1.0".to_string())]),
                &Project::default(),
                "/srv/site",
                &DeployConfig {
                    dry_run: true,
                    expected_version: Some(version.to_string()),
                    prepared_artifact: Some(PreparedDeployArtifact {
                        component_id: component.id.clone(),
                        path: path.display().to_string(),
                        durable_path: path.display().to_string(),
                        size_bytes: path.metadata().expect("zip metadata").len(),
                        sha256: crate::sha256_file(&path).expect("sha"),
                        version: version.to_string(),
                        tag: tag.to_string(),
                        source_commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
                    }),
                    ..Default::default()
                },
                &HashMap::new(),
            )
            .expect("changelog lookup must not fail planning");
            let row = &result.results[0];
            assert_eq!(row.status, "planned");
            assert_eq!(row.previous_version.as_deref(), Some("1.1.0"));
            let texts: Vec<_> = row
                .changes
                .iter()
                .map(|entry| entry.text.as_str())
                .collect();
            assert_eq!(texts, expected.into_iter().collect::<Vec<_>>());
            let warning = row
                .warnings
                .iter()
                .find(|warning| warning.starts_with("deployment changes unavailable:"))
                .map(String::as_str);
            assert_eq!(
                warning,
                expected
                    .is_none()
                    .then_some("deployment changes unavailable: no changelog found at v1.2.1"),
            );
        }
    }

    #[test]
    fn dry_run_reports_unbound_artifact_only_when_a_local_candidate_is_rejected() {
        let component = Component {
            id: "fixture".to_string(),
            local_path: "/not/a/checkout".to_string(),
            build_artifact: Some("build/fixture.zip".to_string()),
            ..Component::default()
        };
        let plan = |config: &DeployConfig| {
            with_dry_run_artifact_plan(
                ComponentDeployResult::new(&component, "/srv/site"),
                &component,
                config,
            )
        };
        let unbound = |result: &ComponentDeployResult| {
            result
                .warnings
                .iter()
                .any(|warning| warning == UNBOUND_ARTIFACT)
        };
        let pinned = DeployConfig {
            dry_run: true,
            expected_version: Some("1.2.3".to_string()),
            ..Default::default()
        };

        // A pinned local rebuild uses the local build: nothing is rejected.
        let rebuild = plan(&pinned);
        assert_eq!(
            rebuild.artifact_source,
            Some(DeployArtifactSource::LocalBuild)
        );
        assert!(!unbound(&rebuild));
        assert_ne!(rebuild.status, "failed");

        // A provenanced prepared payload is the selected local build.
        let artifact_path = tempfile::NamedTempFile::new().expect("artifact");
        let prepared = plan(&DeployConfig {
            prepared_artifact: Some(PreparedDeployArtifact {
                component_id: "fixture".to_string(),
                path: artifact_path.path().display().to_string(),
                durable_path: artifact_path.path().display().to_string(),
                size_bytes: 0,
                sha256: String::new(),
                version: "1.2.3".to_string(),
                tag: "v1.2.3".to_string(),
                source_commit: "abc123".to_string(),
            }),
            ..pinned.clone()
        });
        assert_eq!(
            prepared.artifact_source,
            Some(DeployArtifactSource::Prepared)
        );
        assert!(!unbound(&prepared));

        // --skip-build would deploy existing unbound bytes: that candidate is rejected.
        let rejected = plan(&DeployConfig {
            skip_build: true,
            ..pinned.clone()
        });
        assert_eq!(rejected.status, "failed");
        assert!(unbound(&rejected));
    }

    #[test]
    fn check_and_dry_run_report_remote_newer_versions_without_safety_refusal() {
        let component = Component {
            id: "fixture".to_string(),
            local_path: "/not/a/checkout".to_string(),
            build_artifact: Some("build/fixture.zip".to_string()),
            ..Component::default()
        };
        let local_versions = HashMap::from([("fixture".to_string(), "1.2.3".to_string())]);
        let remote_versions = HashMap::from([("fixture".to_string(), "1.3.0".to_string())]);
        let config = DeployConfig {
            component_ids: vec!["fixture".to_string()],
            dry_run: true,
            no_pull: true,
            head: true,
            ..Default::default()
        };

        let checked = run_check_mode(CheckModeInput {
            data_root: &test_data_root(),
            components: std::slice::from_ref(&component),
            local_versions: &local_versions,
            remote_versions: &remote_versions,
            extension_skipped: &[],
            project: &Project::default(),
            base_path: "/srv/site",
            config: &config,
            client: &local_client(),
            canonical_packages: &HashMap::new(),
            unavailable_canonical_packages: &HashMap::new(),
        });
        assert_eq!(checked.results[0].status, "checked");
        assert_eq!(checked.results[0].local_version.as_deref(), Some("1.2.3"));
        assert_eq!(checked.results[0].remote_version.as_deref(), Some("1.3.0"));

        let planned = run_dry_run_mode(
            &[component],
            &local_versions,
            &remote_versions,
            &Project::default(),
            "/srv/site",
            &config,
            &HashMap::new(),
        )
        .expect("dry-run must report rather than refuse a remote-newer version");
        assert_eq!(planned.results[0].status, "failed");
        assert_eq!(planned.summary.failed, 1);
        assert_eq!(
            planned.results[0].error_code.as_deref(),
            Some("deploy.version_downgrade")
        );
        assert_eq!(planned.results[0].local_version.as_deref(), Some("1.2.3"));
        assert_eq!(planned.results[0].remote_version.as_deref(), Some("1.3.0"));

        let allowed = run_dry_run_mode(
            &[Component {
                id: planned.results[0].id.clone(),
                deploy_strategy: Some("file".into()),
                ..Default::default()
            }],
            &local_versions,
            &remote_versions,
            &Project::default(),
            "/srv/site",
            &DeployConfig {
                allow_downgrade: true,
                ..config
            },
            &HashMap::new(),
        )
        .expect("explicit rollback can be planned");
        assert_eq!(allowed.results[0].status, "planned");
        assert_eq!(allowed.summary.failed, 0);
    }

    #[test]
    fn check_uses_canonical_package_for_clean_and_modified_production_trees() {
        let temp = tempfile::tempdir().expect("temp");
        let source = temp.path().join("source");
        let remote = temp.path().join("plugin");
        std::fs::create_dir_all(source.join("tests")).expect("source tests");
        std::fs::create_dir_all(&remote).expect("remote");
        std::fs::write(source.join("README.md"), "source only").expect("readme");
        std::fs::write(source.join("tests/test.php"), "source only").expect("test");
        std::fs::write(source.join("plugin.php"), "Version: 1.0.0\nrelease")
            .expect("source plugin");
        std::fs::write(remote.join("plugin.php"), "Version: 1.0.0\nrelease")
            .expect("remote plugin");

        let package = temp.path().join("plugin.zip");
        let file = std::fs::File::create(&package).expect("package");
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("plugin/plugin.php", zip::write::FileOptions::default())
            .expect("entry");
        use std::io::Write as _;
        zip.write_all(b"Version: 1.0.0\nrelease").expect("contents");
        zip.finish().expect("finish");
        let bytes = std::fs::read(&package).expect("package bytes");
        let package =
            ReleaseArtifactLease::test_new(homeboy_core::git::release_download::ReleaseArtifact {
                path: package,
                tag: "v1.0.0".to_string(),
                commit: Some("release".to_string()),
                url: "https://example.test/plugin.zip".to_string(),
                name: "plugin.zip".to_string(),
                size: bytes.len() as u64,
                sha256: crate::sha256_file(temp.path().join("plugin.zip").as_path()).expect("sha"),
            })
            .expect("lease");
        let component = Component {
            id: "plugin".to_string(),
            local_path: source.to_string_lossy().to_string(),
            remote_path: remote.to_string_lossy().to_string(),
            version_targets: Some(vec![homeboy_core::component::VersionTarget {
                file: "plugin.php".to_string(),
                pattern: Some(r"Version:\s*([0-9.]+)".to_string()),
                artifact_path: None,
            }]),
            ..Component::default()
        };
        let versions = HashMap::from([("plugin".to_string(), "1.0.0".to_string())]);
        let config = DeployConfig::check_all_no_pull_head();
        let packages = HashMap::from([("plugin".to_string(), package)]);

        let clean = run_check_mode(CheckModeInput {
            data_root: &test_data_root(),
            components: std::slice::from_ref(&component),
            local_versions: &versions,
            remote_versions: &versions,
            extension_skipped: &[],
            project: &Project::default(),
            base_path: ".",
            config: &config,
            client: &local_client(),
            canonical_packages: &packages,
            unavailable_canonical_packages: &HashMap::new(),
        });
        assert_eq!(
            clean.results[0].component_status,
            Some(ComponentStatus::UpToDate)
        );
        let manifest = clean.results[0]
            .content_manifest
            .as_ref()
            .expect("package manifest");
        assert_eq!(manifest.scope, "canonical-package-installed-tree");
        assert_eq!(
            manifest
                .provenance
                .as_ref()
                .and_then(|provenance| provenance.artifact_tag.as_deref()),
            Some("v1.0.0")
        );

        std::fs::write(remote.join("plugin.php"), "modified").expect("drift");
        let drift = run_check_mode(CheckModeInput {
            data_root: &test_data_root(),
            components: std::slice::from_ref(&component),
            local_versions: &versions,
            remote_versions: &versions,
            extension_skipped: &[],
            project: &Project::default(),
            base_path: ".",
            config: &config,
            client: &local_client(),
            canonical_packages: &packages,
            unavailable_canonical_packages: &HashMap::new(),
        });
        assert_eq!(
            drift.results[0].component_status,
            Some(ComponentStatus::RemoteModified)
        );

        std::fs::write(&packages["plugin"].path, "mutated after lease").expect("mutate package");
        let mutated = run_check_mode(CheckModeInput {
            data_root: &test_data_root(),
            components: std::slice::from_ref(&component),
            local_versions: &versions,
            remote_versions: &versions,
            extension_skipped: &[],
            project: &Project::default(),
            base_path: ".",
            config: &config,
            client: &local_client(),
            canonical_packages: &packages,
            unavailable_canonical_packages: &HashMap::new(),
        });
        let manifest = mutated.results[0]
            .content_manifest
            .as_ref()
            .expect("unavailable canonical package evidence");
        assert_eq!(manifest.status, "unavailable");
        assert_eq!(manifest.scope, "canonical-package-unavailable");
        assert_eq!(
            mutated.results[0].component_status,
            Some(ComponentStatus::VersionUpToDateContentUnverified)
        );
        assert_eq!(
            manifest
                .provenance
                .as_ref()
                .and_then(|provenance| provenance.artifact_sha256.as_deref()),
            None
        );
    }

    #[test]
    fn prepared_artifact_is_selected_ahead_of_a_release_asset_during_check() {
        let temp = tempfile::tempdir().expect("temp");
        let remote = temp.path().join("plugin");
        std::fs::create_dir_all(&remote).expect("remote");
        std::fs::write(remote.join("plugin.php"), "prepared").expect("remote payload");
        let prepared_path = temp.path().join("prepared.zip");
        let release_path = temp.path().join("release.zip");
        for (path, contents) in [
            (&prepared_path, b"prepared".as_slice()),
            (&release_path, b"release".as_slice()),
        ] {
            let file = std::fs::File::create(path).expect("package");
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("plugin.php", zip::write::FileOptions::default())
                .expect("entry");
            use std::io::Write as _;
            zip.write_all(contents).expect("contents");
            zip.finish().expect("finish");
        }
        let release =
            ReleaseArtifactLease::test_new(homeboy_core::git::release_download::ReleaseArtifact {
                path: release_path.clone(),
                tag: "v1.0.0".to_string(),
                commit: None,
                url: "https://example.test/release.zip".to_string(),
                name: "release.zip".to_string(),
                size: std::fs::metadata(&release_path).expect("metadata").len(),
                sha256: crate::sha256_file(&release_path).expect("sha"),
            })
            .expect("lease");
        let component = Component {
            id: "plugin".to_string(),
            remote_path: remote.display().to_string(),
            ..Component::default()
        };
        let versions = HashMap::from([("plugin".to_string(), "1.0.0".to_string())]);
        let mut config = DeployConfig::check_all_no_pull_head();
        config.prepared_artifact = Some(PreparedDeployArtifact {
            component_id: "plugin".to_string(),
            path: prepared_path.display().to_string(),
            durable_path: prepared_path.display().to_string(),
            size_bytes: std::fs::metadata(&prepared_path).expect("metadata").len(),
            sha256: crate::sha256_file(&prepared_path).expect("sha"),
            version: "1.0.0".to_string(),
            tag: "v1.0.0".to_string(),
            source_commit: "prepared-commit".to_string(),
        });
        let result = run_check_mode(CheckModeInput {
            data_root: &test_data_root(),
            components: &[component],
            local_versions: &versions,
            remote_versions: &versions,
            extension_skipped: &[],
            project: &Project::default(),
            base_path: ".",
            config: &config,
            client: &local_client(),
            canonical_packages: &HashMap::from([("plugin".to_string(), release)]),
            unavailable_canonical_packages: &HashMap::new(),
        });
        let manifest = result.results[0]
            .content_manifest
            .as_ref()
            .expect("manifest");
        assert_eq!(manifest.status, "match");
        assert_eq!(
            manifest.provenance.as_ref().expect("provenance").source,
            "prepared-artifact"
        );
    }

    #[test]
    fn check_reports_mixed_version_and_content_drift_against_the_package() {
        let temp = tempfile::tempdir().expect("temp");
        let remote = temp.path().join("plugin");
        std::fs::create_dir_all(&remote).expect("remote");
        std::fs::write(remote.join("plugin.php"), "Version: 2.0.0\nmodified")
            .expect("remote plugin");
        let package = temp.path().join("plugin.zip");
        let file = std::fs::File::create(&package).expect("package");
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("plugin/plugin.php", zip::write::FileOptions::default())
            .expect("entry");
        use std::io::Write as _;
        zip.write_all(b"Version: 1.0.0\nrelease").expect("contents");
        zip.finish().expect("finish");
        let bytes = std::fs::read(&package).expect("package bytes");
        let lease =
            ReleaseArtifactLease::test_new(homeboy_core::git::release_download::ReleaseArtifact {
                path: package.clone(),
                tag: "v1.0.0".to_string(),
                commit: Some("release-commit".to_string()),
                url: "https://example.test/plugin.zip".to_string(),
                name: "plugin.zip".to_string(),
                size: bytes.len() as u64,
                sha256: crate::sha256_file(&package).expect("sha"),
            })
            .expect("lease");
        let component = Component {
            id: "plugin".to_string(),
            local_path: temp.path().display().to_string(),
            remote_path: remote.display().to_string(),
            ..Component::default()
        };
        let local_versions = HashMap::from([("plugin".to_string(), "1.0.0".to_string())]);
        let remote_versions = HashMap::from([("plugin".to_string(), "2.0.0".to_string())]);
        let result = run_check_mode(CheckModeInput {
            data_root: &test_data_root(),
            components: &[component],
            local_versions: &local_versions,
            remote_versions: &remote_versions,
            extension_skipped: &[],
            project: &Project::default(),
            base_path: ".",
            config: &DeployConfig::check_all_no_pull_head(),
            client: &local_client(),
            canonical_packages: &HashMap::from([("plugin".to_string(), lease)]),
            unavailable_canonical_packages: &HashMap::new(),
        });
        assert_eq!(
            result.results[0].component_status,
            Some(ComponentStatus::MixedDrift)
        );
        assert_eq!(
            result.results[0]
                .content_manifest
                .as_ref()
                .expect("manifest")
                .status,
            "different"
        );
    }

    #[test]
    fn check_reports_unavailable_canonical_package_without_reading_the_source_tree() {
        let component = Component {
            id: "plugin".to_string(),
            local_path: "/source/tree/must-not-be-read".to_string(),
            build_artifact: Some("dist/plugin.zip".to_string()),
            ..Component::default()
        };
        let versions = HashMap::from([("plugin".to_string(), "1.0.0".to_string())]);
        let result = run_check_mode(CheckModeInput {
            data_root: &test_data_root(),
            components: &[component],
            local_versions: &versions,
            remote_versions: &versions,
            extension_skipped: &[],
            project: &Project::default(),
            base_path: ".",
            config: &DeployConfig::check_all_no_pull_head(),
            client: &local_client(),
            canonical_packages: &HashMap::new(),
            unavailable_canonical_packages: &HashMap::from([(
                "plugin".to_string(),
                Error::internal_io("release asset download failed", None),
            )]),
        });
        let manifest = result.results[0]
            .content_manifest
            .as_ref()
            .expect("canonical unavailable evidence");
        assert_eq!(manifest.status, "unavailable");
        assert_eq!(manifest.scope, "canonical-package-unavailable");
        assert_eq!(
            manifest
                .provenance
                .as_ref()
                .and_then(|provenance| provenance.artifact_name.as_deref()),
            Some("dist/plugin.zip")
        );
    }

    #[test]
    fn tagged_and_skip_build_checks_require_a_canonical_package_or_receipt() {
        let temp = tempfile::tempdir().expect("temp");
        let source = temp.path().join("monorepo");
        let remote = temp.path().join("installed");
        std::fs::create_dir_all(source.join("packages/plugin")).expect("source");
        std::fs::create_dir_all(&remote).expect("remote");
        std::fs::write(source.join("README.md"), "source only").expect("source file");
        std::fs::write(source.join("packages/plugin/plugin.php"), "installed")
            .expect("source file");
        std::fs::write(remote.join("plugin.php"), "installed").expect("remote file");
        let component = Component {
            id: "plugin".to_string(),
            local_path: source.display().to_string(),
            remote_path: remote.display().to_string(),
            build_artifact: Some("packages/plugin/plugin.zip".to_string()),
            ..Component::default()
        };
        let versions = HashMap::from([("plugin".to_string(), "1.0.0".to_string())]);
        for mut config in [
            DeployConfig {
                tagged: true,
                ..DeployConfig::check_all_no_pull_head()
            },
            DeployConfig {
                skip_build: true,
                ..DeployConfig::check_all_no_pull_head()
            },
        ] {
            config.check = true;
            let result = run_check_mode(CheckModeInput {
                data_root: &test_data_root(),
                components: std::slice::from_ref(&component),
                local_versions: &versions,
                remote_versions: &versions,
                extension_skipped: &[],
                project: &Project::default(),
                base_path: ".",
                config: &config,
                client: &local_client(),
                canonical_packages: &HashMap::new(),
                unavailable_canonical_packages: &HashMap::new(),
            });
            let manifest = result.results[0]
                .content_manifest
                .as_ref()
                .expect("canonical package evidence");
            assert_eq!(manifest.status, "unavailable");
            assert_eq!(manifest.scope, "canonical-package-unavailable");
            assert_eq!(
                manifest
                    .provenance
                    .as_ref()
                    .map(|provenance| provenance.source.as_str()),
                Some("local-build")
            );
        }
    }

    #[test]
    fn check_does_not_use_package_coverage_without_an_immutable_payload() {
        let component = Component {
            id: "plugin".to_string(),
            local_path: "/source/tree/must-not-be-read".to_string(),
            build_artifact: Some("dist/plugin.zip".to_string()),
            ..Component::default()
        };
        let versions = HashMap::from([("plugin".to_string(), "1.0.0".to_string())]);
        let result = run_check_mode(CheckModeInput {
            data_root: &test_data_root(),
            components: &[component],
            local_versions: &versions,
            remote_versions: &versions,
            extension_skipped: &[],
            project: &Project::default(),
            base_path: ".",
            config: &DeployConfig::check_all_no_pull_head(),
            client: &local_client(),
            canonical_packages: &HashMap::new(),
            unavailable_canonical_packages: &HashMap::new(),
        });
        let manifest = result.results[0]
            .content_manifest
            .as_ref()
            .expect("manifest");
        assert_eq!(manifest.status, "unavailable");
        let diagnostic = manifest.diagnostic.as_deref().expect("diagnostic");
        assert!(
            diagnostic.contains("no deployed-package receipt"),
            "{diagnostic}"
        );
    }

    use homeboy_test_support::git::run as git;

    fn local_client() -> SshClient {
        SshClient {
            host: "localhost".to_string(),
            user: "test".to_string(),
            port: 22,
            identity_file: None,
            auth: None,
            is_local: true,
            env: Default::default(),
        }
    }
}
