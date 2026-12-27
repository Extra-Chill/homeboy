use std::path::{Path, PathBuf};

use homeboy_core::component::Component;
use homeboy_core::context::RemoteProjectContext;
use homeboy_core::extension::build;
use homeboy_core::project::Project;
use homeboy_engine_primitives::phase_timing::{PhaseTimer, PhaseTimingReport};

use super::super::generated_artifacts::GeneratedBuildArtifactCleanupGuard;
use super::super::lifecycle::DeployObservation;
use super::super::path_roots::{component_remote_path, resolve_effective_remote_path};
use super::super::phase_clock;
use super::super::policy::{owner_hint_for_path, protected_path_suffixes, validate_deploy_target};
use super::super::provenance::capture_build_provenance;
use super::super::types::{
    BuildProvenance, BuildSource, ComponentDeployResult, DeployArtifactSource, DeployConfig,
};
use super::super::version_overrides::{is_self_deploy, InstallOverride};
use super::preflight::{resolve_preflight_artifact_path, validate_preflight_file_artifact};
use super::release_plan::{
    rejects_unbound_artifact, release_artifact_plan, ReleaseArtifactPlan, UNBOUND_ARTIFACT,
};
use super::strategies::{
    execute_artifact_deploy, execute_command_deploy, execute_file_deploy, execute_git_deploy,
    FileDeployInput, GitDeployInput,
};
use homeboy_core::git::release_download::ReleaseArtifactLease;

pub(crate) struct PreparedComponentDeploy {
    pub(crate) component: Component,
    pub(crate) config: DeployConfig,
    pub(crate) install_dir: String,
    pub(crate) local_version: Option<String>,
    pub(crate) remote_version: Option<String>,
    pub(crate) build_exit_code: Option<i32>,
    pub(crate) artifact_path: Option<PathBuf>,
    pub(crate) build_key: Option<String>,
    pub(crate) artifact_source: Option<DeployArtifactSource>,
    pub(crate) canonical_release_artifact: Option<ReleaseArtifactLease>,
    pub(crate) package_manifest: Option<super::super::content_manifest::Manifest>,
    pub(crate) payload_sha256: Option<String>,
    pub(crate) build_provenance: BuildProvenance,
    pub(crate) cleanup_local_artifact: bool,
    /// Local preparation phases (build, package) for this component.
    pub(crate) phase_timings: PhaseTimingReport,
}

#[allow(clippy::result_large_err)]
pub(crate) fn prepare_component_deploy(
    component: &Component,
    config: &DeployConfig,
    base_path: &str,
    project: &Project,
    local_version: Option<String>,
    remote_version: Option<String>,
    release_artifact: Option<ReleaseArtifactLease>,
) -> std::result::Result<PreparedComponentDeploy, ComponentDeployResult> {
    let local_version = release_artifact
        .as_ref()
        .filter(|_| config.prepared_artifact.is_none())
        .and(config.expected_version.clone())
        .or(local_version);
    let version_check = ComponentDeployResult::new(component, base_path)
        .with_versions(local_version.clone(), remote_version.clone())
        .validate_version_downgrade(config);
    if version_check.error_code.is_some() {
        return Err(version_check);
    }

    let deploy = component.deploy_config();
    let is_git_deploy = deploy.is_git_deploy();
    let is_file_deploy = deploy.is_file_deploy();
    let uses_build_artifact = deploy.uses_build_artifact();

    if let Some(prepared_artifact) = config.prepared_artifact.as_ref() {
        if !uses_build_artifact {
            return Err(failed_component_deploy_result(
                component,
                base_path,
                local_version,
                remote_version,
                None,
                "Prepared artifacts require an artifact deploy strategy".to_string(),
            ));
        }
        if let Err(error) =
            prepared_artifact.validate(&component.id, config.expected_version.as_deref())
        {
            return Err(failed_component_deploy_result(
                component,
                base_path,
                local_version,
                remote_version,
                None,
                error.to_string(),
            ));
        }
    }

    // Use the explicit prepared payload or the run's verified release lease.
    // Only the local-build route may consult the configured artifact path.
    let canonical_release_artifact = selected_release_artifact(config, release_artifact);
    let release_artifact: Option<PathBuf> = if let Some(prepared_artifact) =
        config.prepared_artifact.as_ref()
    {
        Some(PathBuf::from(prepared_artifact.effective_path()))
    } else if let Some(artifact) = canonical_release_artifact.as_ref() {
        Some(artifact.path.clone())
    } else {
        match release_artifact_plan(component, config, is_git_deploy, is_file_deploy) {
            ReleaseArtifactPlan::Reuse { tag, .. } => {
                let reason = format!("release_asset rejected: verified run-scoped artifact is unavailable for tag {tag}");
                return Err(failed_component_deploy_result(
                    component,
                    base_path,
                    local_version,
                    remote_version,
                    None,
                    format!("{reason}. Refusing to fall back to local_build"),
                )
                .with_artifact_source(DeployArtifactSource::ReleaseAsset)
                .with_warnings(vec![reason, UNBOUND_ARTIFACT.to_string()]));
            }
            ReleaseArtifactPlan::LocalBuild { reason }
                if uses_build_artifact && rejects_unbound_artifact(config, component) =>
            {
                return Err(failed_component_deploy_result(
                    component,
                    base_path,
                    local_version,
                    remote_version,
                    None,
                    UNBOUND_ARTIFACT.to_string(),
                )
                .with_warnings(vec![
                    format!("release_asset not selected: {reason}"),
                    UNBOUND_ARTIFACT.to_string(),
                ]));
            }
            ReleaseArtifactPlan::LocalBuild { .. } => None,
        }
    };
    let artifact_source = if !uses_build_artifact {
        None
    } else if config.prepared_artifact.is_some() {
        Some(DeployArtifactSource::Prepared)
    } else if release_artifact.is_some() {
        Some(DeployArtifactSource::ReleaseAsset)
    } else {
        Some(DeployArtifactSource::LocalBuild)
    };

    let cleanup_generated_artifacts = uses_build_artifact
        && !config.skip_build
        && release_artifact.is_none()
        && !is_self_deploy(component);
    let local_path = Path::new(&component.local_path);
    let mut generated_cleanup_guard =
        GeneratedBuildArtifactCleanupGuard::new(local_path, cleanup_generated_artifacts);

    let mut timer = PhaseTimer::new();
    let subject = phase_clock::component_subject(&component.id);

    // Build (git-deploy, file-deploy, skip-build, and release-download skip this step)
    let mut build_timing = None;
    let mut build_ran = false;
    let mut build_exit_code = Some(0);
    if uses_build_artifact && !config.skip_build && release_artifact.is_none() {
        match build::build_component_for_deploy(component) {
            Ok((output, code)) => {
                build_exit_code = Some(code);
                build_ran = output.status == "built";
                build_timing = output.phase_timing;
                if let Some(span) = &build_timing {
                    phase_clock::log_span(&subject, span);
                }
            }
            Err((code, error)) => {
                return Err(ComponentDeployResult::failed(
                    component,
                    base_path,
                    local_version,
                    remote_version,
                    error,
                )
                .with_build_exit_code(Some(code)));
            }
        }
    }

    // Auto-resolve remote_path from linked extension deploy policy when not explicitly set.
    // This is a deploy-time safety net; the primary resolution happens in
    // resolve_project_component (#812).
    //
    // An unresolved multi-extension `remote_path_inference` conflict fails the
    // component deploy rather than deploying to an empty path (#11119).
    let effective_remote_path = component_remote_path(component).map_err(|error| {
        ComponentDeployResult::failed(
            component,
            base_path,
            local_version.clone(),
            remote_version.clone(),
            error.to_string(),
        )
        .with_build_exit_code(build_exit_code)
    })?;
    if component.remote_path.trim().is_empty() && !effective_remote_path.trim().is_empty() {
        homeboy_core::log_status!(
            "deploy",
            "Auto-resolved remote path: {}",
            effective_remote_path
        );
    }

    if component.remote_owner.is_none() {
        if let Some(suggested_owner) = owner_hint_for_path(component, &effective_remote_path) {
            homeboy_core::log_status!(
                "deploy",
                "⚠ Component '{}' deploys to a path that may need remote_owner='{}'. \
             Files may deploy with the SSH user's ownership. \
             Fix: homeboy component set {} --json '{{\"remote_owner\":\"{}\"}}'",
                component.id,
                suggested_owner,
                component.id,
                suggested_owner
            );
        }
    }

    // Resolve and validate install directory before any destructive operation.
    let install_dir =
        match resolve_effective_remote_path(project, component, base_path).and_then(|install_dir| {
            validate_deploy_target(
                &install_dir,
                base_path,
                &component.id,
                &protected_path_suffixes(component),
            )?;
            Ok(install_dir)
        }) {
            Ok(install_dir) => install_dir,
            Err(err) => {
                return Err(failed_component_deploy_result(
                    component,
                    base_path,
                    local_version,
                    remote_version,
                    build_exit_code,
                    err.to_string(),
                ));
            }
        };

    let artifact_path = if deploy.is_command_deploy() || is_git_deploy {
        None
    } else if is_file_deploy {
        validate_preflight_file_artifact(
            component,
            base_path,
            build_exit_code,
            local_version.clone(),
            remote_version.clone(),
        )?;
        None
    } else {
        match resolve_preflight_artifact_path(
            component,
            config,
            base_path,
            &install_dir,
            local_version.clone(),
            remote_version.clone(),
            build_exit_code,
            release_artifact.as_ref(),
        ) {
            Ok(path) => Some(path),
            Err(mut result) => {
                if let Some(source) = artifact_source {
                    result = result.with_artifact_source(source);
                }
                if config.expected_version.is_some() || config.has_requested_refs() {
                    let local_payload_rejected =
                        canonical_release_artifact.is_none() && config.prepared_artifact.is_none();
                    result.warnings.push(format!(
                        "{source} rejected during artifact preflight: {reason}",
                        source = if canonical_release_artifact.is_some() {
                            "release_asset"
                        } else {
                            "local payload"
                        },
                        reason = result.error.as_deref().unwrap_or("validation failed"),
                    ));
                    if local_payload_rejected {
                        result.warnings.push(UNBOUND_ARTIFACT.to_string());
                    }
                }
                return Err(result);
            }
        }
    };

    generated_cleanup_guard.disarm();

    let cleanup_local_artifact = artifact_path.as_ref().is_some_and(|_| {
        config.prepared_artifact.is_none()
            && release_artifact.is_none()
            && !config.skip_build
            && !is_self_deploy(component)
    });

    // Capture provenance now, while the source tree is at the built state and the
    // artifact still exists on disk (it may be cleaned up after a successful deploy).
    let build_source = if deploy.is_command_deploy() {
        BuildSource::HostCommand
    } else if is_git_deploy {
        BuildSource::GitPush
    } else if is_file_deploy {
        BuildSource::FileCopy
    } else if config.prepared_artifact.is_some() {
        BuildSource::PreparedArtifact
    } else if release_artifact.is_some() {
        BuildSource::DownloadedRelease
    } else if !build_ran {
        BuildSource::ReusedArtifact
    } else {
        BuildSource::FreshBuild
    };
    let build_provenance =
        capture_build_provenance(component, build_source, build_ran, artifact_path.as_deref());
    let exclusions = homeboy_core::component::resolve_component_scope(
        component,
        homeboy_core::component::ScopeCommand::Deploy,
    )
    .exclude;
    let (package_manifest, payload_sha256) = match artifact_path.as_deref().filter(|path| {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
    }) {
        Some(path) => match phase_clock::time(&mut timer, &subject, "package", || {
            (
                super::super::content_manifest::package_manifest(path, &exclusions),
                crate::sha256_file(path),
            )
        }) {
            (Ok(manifest), Ok(sha256)) => (Some(manifest), Some(sha256)),
            (Err(error), _) => {
                return Err(failed_component_deploy_result(
                    component,
                    base_path,
                    local_version,
                    remote_version,
                    build_exit_code,
                    format!(
                        "unable to capture deployed package receipt: {}",
                        super::super::content_manifest::diagnostic_text(&error)
                    ),
                ));
            }
            (_, Err(error)) => {
                return Err(failed_component_deploy_result(
                    component,
                    base_path,
                    local_version,
                    remote_version,
                    build_exit_code,
                    format!("unable to capture deployed package receipt: {error}"),
                ));
            }
        },
        None => (None, None),
    };

    let mut phase_timings = timer.into_report();
    if let Some(span) = build_timing {
        phase_timings.spans.insert(0, span);
    }
    Ok(PreparedComponentDeploy {
        component: component.clone(),
        config: config.clone(),
        install_dir,
        local_version,
        remote_version,
        build_exit_code,
        artifact_path,
        build_key: None,
        artifact_source,
        canonical_release_artifact,
        package_manifest,
        payload_sha256,
        build_provenance,
        cleanup_local_artifact,
        phase_timings,
    })
}

pub(crate) fn artifact_selection_evidence(
    config: &DeployConfig,
    release: Option<&ReleaseArtifactLease>,
) -> Vec<String> {
    if config.expected_version.is_none() && !config.has_requested_refs() {
        return Vec::new();
    }
    if let Some(release) = release {
        // The verified release asset displaced the local build output.
        return vec![
            format!(
                "release_asset selected: {} (tag {}, name {}, {} bytes, sha256 {})",
                release.url, release.tag, release.name, release.size, release.sha256
            ),
            UNBOUND_ARTIFACT.to_string(),
        ];
    }
    // A provenanced prepared payload is the local build itself: no local
    // candidate was rejected, so there is nothing unbound to report.
    config
        .prepared_artifact
        .as_ref()
        .map(|artifact| {
            vec![format!(
                "provenanced payload selected: version {}, ref {}, commit {}, sha256 {}",
                artifact.version, artifact.tag, artifact.source_commit, artifact.sha256
            )]
        })
        .unwrap_or_default()
}

pub(crate) fn execute_preflighted_component_deploy(
    prepared: &PreparedComponentDeploy,
    install_override: Option<&InstallOverride>,
    ctx: &RemoteProjectContext,
    base_path: &str,
    project: &Project,
    observation: Option<&mut DeployObservation>,
) -> ComponentDeployResult {
    let component = &prepared.component;

    // Dispatch by deploy strategy
    let strategy = component.deploy_strategy.as_deref().unwrap_or("rsync");

    if strategy == "command" {
        return execute_command_deploy(prepared, ctx, base_path, project, observation);
    }

    if strategy == "git" {
        return execute_git_deploy(GitDeployInput {
            component,
            config: &prepared.config,
            ctx,
            base_path,
            install_dir: &prepared.install_dir,
            project,
            local_version: prepared.local_version.clone(),
            remote_version: prepared.remote_version.clone(),
            observation,
        });
    }

    if strategy == "file" {
        return execute_file_deploy(FileDeployInput {
            component,
            ctx,
            base_path,
            install_dir: &prepared.install_dir,
            project,
            local_version: prepared.local_version.clone(),
            remote_version: prepared.remote_version.clone(),
            observation,
        });
    }

    execute_artifact_deploy(
        prepared,
        install_override,
        ctx,
        base_path,
        project,
        observation,
    )
}

pub(super) fn failed_component_deploy_result(
    component: &Component,
    base_path: &str,
    local_version: Option<String>,
    remote_version: Option<String>,
    build_exit_code: Option<i32>,
    error: String,
) -> ComponentDeployResult {
    ComponentDeployResult::failed(component, base_path, local_version, remote_version, error)
        .with_build_exit_code(build_exit_code)
}

fn selected_release_artifact(
    config: &DeployConfig,
    release_artifact: Option<ReleaseArtifactLease>,
) -> Option<ReleaseArtifactLease> {
    config
        .prepared_artifact
        .is_none()
        .then_some(release_artifact)
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PreparedDeployArtifact;

    #[test]
    fn downgrade_preflight_blocks_before_build_even_with_force() {
        let config = DeployConfig {
            force: true,
            ..Default::default()
        };
        let result = prepare_component_deploy(
            &Component::default(),
            &config,
            "/srv/site",
            &Project::default(),
            Some("1.31.0".into()),
            Some("1.32.0".into()),
            None,
        )
        .err()
        .expect("downgrade blocked");
        assert_eq!(result.status, "failed");
        assert_eq!(
            result.error_code.as_deref(),
            Some("deploy.version_downgrade")
        );
        let error = result.error.unwrap();
        assert!(error.contains("1.31.0") && error.contains("1.32.0"));
        assert_eq!(result.build_exit_code, None);
    }

    #[test]
    fn version_guard_preserves_allowed_cases() {
        for (local, remote, allow) in [
            (Some("1.0.0"), Some("2.0.0"), true),
            (Some("1.0.0"), Some("1.0.0"), false),
            (Some("2.0.0"), Some("1.0.0"), false),
            (Some("1.0.0"), None, false),
            (None, Some("2.0.0"), false),
            (Some("dev"), Some("2.0.0"), false),
            (Some("1.0.0"), Some("dev"), false),
        ] {
            let result = ComponentDeployResult::new(&Component::default(), "/srv/site")
                .with_status("planned")
                .with_versions(local.map(str::to_string), remote.map(str::to_string))
                .validate_version_downgrade(&DeployConfig {
                    allow_downgrade: allow,
                    ..Default::default()
                });
            assert_eq!(result.status, "planned", "{local:?} / {remote:?}");
            assert!(result.error_code.is_none());
        }
    }

    #[test]
    fn prepared_artifact_does_not_inherit_an_unrelated_release_lease() {
        let mut config = DeployConfig::check_all_no_pull_head();
        config.prepared_artifact = Some(PreparedDeployArtifact {
            component_id: "fixture".to_string(),
            path: "prepared.zip".to_string(),
            durable_path: "prepared.zip".to_string(),
            size_bytes: 1,
            sha256: "prepared".to_string(),
            version: "1.0.0".to_string(),
            tag: "v1.0.0".to_string(),
            source_commit: "commit".to_string(),
        });
        let directory = tempfile::tempdir().expect("release artifact directory");
        let path = tempfile::NamedTempFile::new_in(directory.path()).expect("release asset");
        std::fs::write(path.path(), "release").expect("release bytes");
        let lease =
            ReleaseArtifactLease::test_new(homeboy_core::git::release_download::ReleaseArtifact {
                path: path.path().to_path_buf(),
                tag: "v1.0.0".to_string(),
                commit: None,
                url: "https://example.test/release.zip".to_string(),
                name: "release.zip".to_string(),
                size: 7,
                sha256: crate::sha256_file(path.path()).expect("sha"),
            })
            .expect("lease");

        assert!(selected_release_artifact(&config, Some(lease)).is_none());
    }
}
