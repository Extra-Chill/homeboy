use std::collections::HashMap;

use homeboy_core::component::Component;
use homeboy_core::error::Error;
use homeboy_core::project::Project;
use homeboy_engine_primitives::phase_timing::PhaseTimingReport;

use super::super::binding::bind_project_payloads;
use super::super::execution::{prepare_component_deploy, PreparedComponentDeploy};
use super::super::phase_clock;
use super::super::preparation::{ComponentPayloadPreparationRequest, DeploymentArtifactStore};
use super::super::provenance::record_payload_preparation_build;
use super::super::types::{ComponentDeployResult, DeployConfig};
use homeboy_core::git::release_download::ReleaseArtifactLease;

pub(super) struct PreparedDeployments {
    pub(super) deployments: Vec<PreparedComponentDeploy>,
    #[cfg(test)]
    _payloads: Option<super::super::preparation::PreparedPayloadCollection>,
}

impl std::ops::Deref for PreparedDeployments {
    type Target = [PreparedComponentDeploy];

    fn deref(&self) -> &Self::Target {
        &self.deployments
    }
}

pub(super) struct PrepareDeploymentsInput<'a> {
    pub(super) components: &'a [Component],
    pub(super) config: &'a DeployConfig,
    pub(super) project: &'a Project,
    pub(super) base_path: &'a str,
    pub(super) local_versions: &'a HashMap<String, String>,
    pub(super) remote_versions: &'a HashMap<String, String>,
    pub(super) release_artifacts: &'a HashMap<String, ReleaseArtifactLease>,
    pub(super) materialized_tags: &'a HashMap<String, String>,
}

pub(super) fn prepare_component_deployments_with_payloads(
    input: PrepareDeploymentsInput<'_>,
    artifacts: &mut DeploymentArtifactStore,
) -> std::result::Result<PreparedDeployments, Vec<ComponentDeployResult>> {
    let PrepareDeploymentsInput {
        components,
        config,
        project,
        base_path,
        local_versions,
        remote_versions,
        release_artifacts,
        materialized_tags,
    } = input;
    let mut prepared_deployments = Vec::new();
    let mut failures = Vec::new();

    let mut binding_payloads = config
        .prepared_artifact
        .as_ref()
        .map(|artifact| HashMap::from([(artifact.component_id.clone(), artifact.clone())]))
        .unwrap_or_default();
    let materialized = |component: &Component| {
        config.requested_ref_for(&component.id).is_some()
            || materialized_tags.contains_key(&component.id)
    };
    let effective_components: Vec<_> = components
        .iter()
        .map(|component| {
            let mut effective =
                homeboy_core::project::apply_component_overrides(component, project);
            if materialized(component) {
                effective.local_path = component.local_path.clone();
            }
            effective
        })
        .collect();
    let requests: Vec<_> = effective_components
        .iter()
        .filter(|component| {
            component.deploy_config().uses_build_artifact()
                && !component.is_file_component()
                && !config.skip_build
                && config.prepared_artifact.is_none()
                && !release_artifacts.contains_key(&component.id)
        })
        .map(|component| {
            let mut preparation_config = config.clone();
            preparation_config.requested_ref = None;
            preparation_config.requested_refs.clear();
            let mut request =
                ComponentPayloadPreparationRequest::new(component, &preparation_config);
            request.config.exact_ref_materialized = materialized(component);
            request
        })
        .collect();
    if let Err(error) = artifacts
        .payloads
        .prepare_local_builds(&requests, &mut artifacts.release_artifacts)
    {
        return Err(requests
            .iter()
            .map(|request| {
                let component = request.component();
                ComponentDeployResult::failed(
                    &component,
                    base_path,
                    local_versions.get(&component.id).cloned(),
                    remote_versions.get(&component.id).cloned(),
                    error.to_string(),
                )
                .with_build_exit_code(preparation_build_exit_code(&error))
            })
            .collect());
    }
    for component in effective_components {
        let effective_config = config.clone();
        let is_artifact_deploy =
            component.deploy_config().uses_build_artifact() && !component.is_file_component();
        let (effective_config, build_timing, build_ran, build_key) = if is_artifact_deploy
            && !config.skip_build
            && config.prepared_artifact.is_none()
            && !release_artifacts.contains_key(&component.id)
        {
            let mut preparation_config = effective_config.clone();
            // The existing detached checkout is the authoritative exact-ref source.
            preparation_config.requested_ref = None;
            preparation_config.requested_refs.clear();
            let mut request =
                ComponentPayloadPreparationRequest::new(&component, &preparation_config);
            request.config.exact_ref_materialized = materialized(&component);
            match artifacts
                .payloads
                .prepare(request, &mut artifacts.release_artifacts)
            {
                Ok(payload) => {
                    binding_payloads.insert(component.id.clone(), payload.artifact.clone());
                    if let Some(span) = &payload.build_timing {
                        phase_clock::log_span(&phase_clock::component_subject(&component.id), span);
                    }
                    let mut prepared = effective_config;
                    prepared.prepared_artifact = Some(payload.artifact.clone());
                    prepared.skip_build = true;
                    prepared.requested_ref = None;
                    (
                        prepared,
                        payload.build_timing.clone(),
                        payload.build_ran,
                        payload.build_key.clone(),
                    )
                }
                Err(error) => {
                    let mut failure = ComponentDeployResult::failed(
                        &component,
                        base_path,
                        local_versions.get(&component.id).cloned(),
                        remote_versions.get(&component.id).cloned(),
                        error.to_string(),
                    );
                    if let Some(exit_code) = preparation_build_exit_code(&error) {
                        failure = failure.with_build_exit_code(Some(exit_code));
                    }
                    failures.push(failure);
                    continue;
                }
            }
        } else {
            (effective_config, None, false, None)
        };

        match prepare_component_deploy(
            &component,
            &effective_config,
            base_path,
            project,
            local_versions.get(&component.id).cloned(),
            remote_versions.get(&component.id).cloned(),
            release_artifacts.get(&component.id).cloned(),
        ) {
            Ok(mut prepared) => {
                prepared.build_key = build_key;
                if build_ran {
                    record_payload_preparation_build(&mut prepared.build_provenance);
                }
                if let Some(span) = build_timing {
                    prepared.phase_timings.spans.insert(0, span);
                }
                prepared_deployments.push(prepared);
            }
            Err(result) => failures.push(result.with_phase_timings(PhaseTimingReport {
                spans: build_timing.into_iter().collect(),
            })),
        }
    }

    // Bind payloads to this project's policy before execution preflight. The
    // collection above retains the process-local artifact cleanup guards.
    if !binding_payloads.is_empty() {
        let binding_components = prepared_deployments
            .iter()
            .map(|deployment| deployment.component.clone())
            .collect::<Vec<_>>();
        if let Err(error) =
            bind_project_payloads(project, base_path, &binding_components, &binding_payloads)
        {
            return Err(binding_components
                .iter()
                .map(|component| {
                    ComponentDeployResult::failed(
                        component,
                        base_path,
                        local_versions.get(&component.id).cloned(),
                        remote_versions.get(&component.id).cloned(),
                        error.to_string(),
                    )
                })
                .collect());
        }
    }

    if failures.is_empty() {
        Ok(PreparedDeployments {
            deployments: prepared_deployments,
            #[cfg(test)]
            _payloads: None,
        })
    } else {
        Err(failures)
    }
}

#[cfg(test)]
pub(super) fn prepare_component_deployments(
    components: &[Component],
    config: &DeployConfig,
    project: &Project,
    base_path: &str,
    local_versions: &HashMap<String, String>,
    remote_versions: &HashMap<String, String>,
    release_artifacts: &HashMap<String, ReleaseArtifactLease>,
) -> std::result::Result<PreparedDeployments, Vec<ComponentDeployResult>> {
    let mut artifacts = DeploymentArtifactStore::default();
    let mut prepared = prepare_component_deployments_with_payloads(
        PrepareDeploymentsInput {
            components,
            config,
            project,
            base_path,
            local_versions,
            remote_versions,
            release_artifacts,
            materialized_tags: &HashMap::new(),
        },
        &mut artifacts,
    )?;
    prepared._payloads = Some(artifacts.payloads);
    Ok(prepared)
}

/// Read the build exit code the preparation step recorded on the structured
/// error details. The producer (`preparation::…` build failure) sets
/// `details.exit_code`, so this never depends on the human-readable message.
fn preparation_build_exit_code(error: &Error) -> Option<i32> {
    error
        .details
        .get("exit_code")
        .and_then(serde_json::Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_projects_share_one_prepared_payload() {
        let _home = homeboy_core::test_support::env_lock();
        let source = tempfile::tempdir().expect("source");
        let build_count = source.path().join("build-count");
        let mut component = Component::new(
            "fixture".to_string(),
            source.path().display().to_string(),
            "plugins/fixture".to_string(),
            Some("build/fixture.bin".to_string()),
        );
        component.scripts = Some(homeboy_core::component::ComponentScriptsConfig {
            build: vec![format!(
                "mkdir -p build && printf payload > build/fixture.bin && printf build >> {}",
                build_count.display()
            )],
            ..Default::default()
        });
        let config = DeployConfig {
            component_ids: vec![component.id.clone()],
            head: true,
            ..Default::default()
        };
        let mut artifacts = DeploymentArtifactStore::default();
        let versions = HashMap::new();
        let canonical_artifacts = HashMap::new();

        let first = prepare_component_deployments_with_payloads(
            PrepareDeploymentsInput {
                components: std::slice::from_ref(&component),
                config: &config,
                project: &Project {
                    id: "first".to_string(),
                    ..Default::default()
                },
                base_path: "/srv/first",
                local_versions: &versions,
                remote_versions: &versions,
                release_artifacts: &canonical_artifacts,
                materialized_tags: &HashMap::new(),
            },
            &mut artifacts,
        )
        .expect("first target preparation");
        let first_artifact = first[0]
            .config
            .prepared_artifact
            .clone()
            .expect("first prepared artifact");
        drop(first);

        let second = prepare_component_deployments_with_payloads(
            PrepareDeploymentsInput {
                components: &[component],
                config: &config,
                project: &Project {
                    id: "second".to_string(),
                    ..Default::default()
                },
                base_path: "/srv/second",
                local_versions: &versions,
                remote_versions: &versions,
                release_artifacts: &canonical_artifacts,
                materialized_tags: &HashMap::new(),
            },
            &mut artifacts,
        )
        .expect("second target preparation");
        let second_artifact = second[0]
            .config
            .prepared_artifact
            .as_ref()
            .expect("second prepared artifact");

        assert_eq!(
            std::fs::read_to_string(build_count).expect("build count"),
            "build"
        );
        assert_eq!(first_artifact.sha256, second_artifact.sha256);
        assert_eq!(first_artifact.durable_path, second_artifact.durable_path);
    }

    #[test]
    fn planned_consumers_share_a_dirty_workspace_dependency() {
        // HomeGuard changes process-wide paths. Run this fixture alone so its
        // temporary home cannot capture (and delete) parallel tests' checkouts.
        const CHILD: &str = "HOMEBOY_DEPLOY_SHARED_GRAPH_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            use homeboy_core::test_support::{HermeticTestContext, TestBinary};
            let context = HermeticTestContext::new();
            let output = context
                .command(TestBinary::CurrentTest)
                .args([
                    "--exact",
                    "orchestration::prepared_payloads::tests::planned_consumers_share_a_dirty_workspace_dependency",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .expect("run isolated deploy graph fixture");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            let source = tempfile::tempdir().unwrap();
            let extension = homeboy_core::paths::extension("deploy-fixture").unwrap();
            std::fs::create_dir_all(&extension).unwrap();
            std::fs::write(
                extension.join("deploy-fixture.json"),
                serde_json::json!({
                    "name": "Deploy fixture", "version": "1.0.0",
                    "build": {"cache": {"recipe": "fixture", "dependencies_setting": "workspace"}}
                })
                .to_string(),
            )
            .unwrap();
            let mut components = Vec::new();
            for id in ["shared", "first", "second"] {
                let path = source.path().join(id);
                std::fs::create_dir_all(&path).unwrap();
                std::fs::write(path.join("homeboy.json"), serde_json::json!({
                    "id": id,
                    "build_artifact": if id == "shared" { None } else { Some("build/package.bin") },
                    "remote_path": format!("plugins/{id}"),
                    "extensions": {"deploy-fixture": {"workspace": if id == "shared" {
                        serde_json::json!([])
                    } else { serde_json::json!([{"path": "../shared"}]) }}},
                    "scripts": {"build": ["test ! -e build/count && mkdir -p build && echo run > build/count && echo payload > build/package.bin"]}
                }).to_string()).unwrap();
                if id != "shared" {
                    components.push(
                        homeboy_core::component::try_discover_from_portable(&path)
                            .unwrap()
                            .unwrap(),
                    );
                }
            }
            // No git repository: no content key can mask duplicate scheduling.
            let prepared = prepare_component_deployments(
                &components,
                &DeployConfig {
                    head: true,
                    ..Default::default()
                },
                &Project::default(),
                "/srv/site",
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .unwrap_or_else(|failures| panic!("{failures:?}"));
            assert_eq!(prepared.len(), 2);
            assert_eq!(
                std::fs::read_to_string(source.path().join("shared/build/count")).unwrap(),
                "run\n"
            );
        });
    }

    /// Mirrors what the preparation build-failure producer records, without
    /// depending on the wording of the failure message.
    fn build_failure(exit_code: Option<i32>) -> Error {
        let mut error = Error::validation_invalid_argument(
            "build",
            "Build failed (exit code 3): extension build reported failure",
            None,
            None,
        );
        if let (Some(code), Some(details)) = (exit_code, error.details.as_object_mut()) {
            details.insert("exit_code".to_string(), serde_json::Value::from(code));
        }
        error
    }

    #[test]
    fn reads_structured_build_exit_code_only_when_present() {
        assert_eq!(
            preparation_build_exit_code(&build_failure(Some(3))),
            Some(3)
        );
        assert_eq!(preparation_build_exit_code(&build_failure(None)), None);
    }
}
