pub(crate) mod binding;
#[cfg(test)]
mod test_support;

mod command_target;
mod content_manifest;
mod deploy_order;
mod effect;
mod execution;
mod generated_artifacts;
mod install_script;
mod lifecycle;
mod orchestration;
mod orchestration_ref_checkout;
mod orchestration_tag_checkout;
mod ownership;
mod parallel;
mod path_roots;
pub(crate) mod permissions;
mod phase_clock;
mod planning;
mod policy;
pub(crate) mod preparation;
pub(crate) mod provenance;
mod provider;
pub mod provider_impl;
mod receipt;
mod release_layout;
mod release_set_pin;
mod release_source;
mod route;
mod safety_and_artifact;
mod smoke;
mod transfer;
mod types;
mod version_overrides;

// Public API — every item here is named by `homeboy-cli` or `homeboy-release`.
// Anything they do not name stays `pub(crate)` so `dead_code` can see it.
// `homeboy-release` reads artifact digests through this when projecting a
// release deployment, so it crosses the crate boundary now.
pub use types::sha256_file;
pub use types::{
    compare_deployed_versions, parse_bulk_component_ids, ComponentDeployResult, ComponentStatus,
    DeployConfig, DeployControlPlaneLineage, DeployOrchestrationResult, DeploySummary,
    MultiDeployResult, MultiDeploySummary, PinnedReleaseAsset, PreparedDeployArtifact,
    PreparedDeployProjection, ProjectDeployResult, ReleaseState, ReleaseStateStatus, SkipReason,
};
// `homeboy project status` classifies a component's release state from cached git data.
pub use planning::calculate_release_state;
pub use version_overrides::RemoteVersionProbeResult;

// Crate-internal re-exports: deploy's own submodules reach these through
// `crate::` paths, but nothing outside the crate names them.
pub(crate) use planning::{bucket_release_states, classify_release_state};
// The CLI selects a deployment target explicitly and `homeboy-release` names it
// when projecting a release deployment, so this crosses the boundary.
pub use route::DeployTarget;
// `homeboy deploy --outdated --dry-run --emit-release-set` pins the planned set.
pub use release_set_pin::plan_release_set;

/// Resolve an exact component source reference for a caller-owned preflight.
/// The resolver is shared with deploy materialization so acceptance criteria do
/// not diverge between a release-set proof and the eventual deploy action.
pub(crate) fn preflight_exact_ref(
    component: &component::Component,
    requested_ref: &str,
) -> Result<String> {
    Ok(orchestration_ref_checkout::resolve_exact_ref(component, requested_ref)?.resolved_sha)
}

/// Resolve every exact source identity before a caller crosses a mutation boundary.
/// Remote inspection uses `ls-remote`, so this cannot update configured checkouts.
pub fn preflight_exact_refs(
    refs: &[(&component::Component, &str)],
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut refs = refs.to_vec();
    refs.sort_by(|(left_component, left_ref), (right_component, right_ref)| {
        left_component
            .id
            .cmp(&right_component.id)
            .then_with(|| left_ref.cmp(right_ref))
    });

    let mut resolved = std::collections::BTreeMap::new();
    let mut failures = Vec::new();
    let mut component_counts = std::collections::BTreeMap::new();
    for (component, _) in &refs {
        *component_counts
            .entry(component.id.as_str())
            .or_insert(0usize) += 1;
    }
    for (component_id, count) in component_counts {
        if count > 1 {
            failures.push(format!(
                "component '{component_id}' appears {count} times in the ref preflight"
            ));
        }
    }
    for (component, requested_ref) in refs {
        match orchestration_ref_checkout::resolve_exact_ref(component, requested_ref) {
            Ok(identity) => {
                resolved
                    .entry(component.id.clone())
                    .or_insert(identity.resolved_sha);
            }
            Err(error) => failures.push(format!(
                "component '{}' ref '{}': {}",
                component.id, requested_ref, error.message
            )),
        }
    }

    if failures.is_empty() {
        Ok(resolved)
    } else {
        Err(Error::validation_invalid_argument(
            "ref",
            format!(
                "Release-set ref preflight failed for every unresolved component: {}",
                failures.join("; ")
            ),
            None,
            None,
        ))
    }
}

use homeboy_core::component;
use homeboy_core::context::{require_project_base_path, resolve_project_ssh_with_base_path};
use homeboy_core::error::{Error, Result};
use homeboy_core::project;
use homeboy_engine_primitives::phase_timing::PhaseTimer;
use uuid::Uuid;

/// Verify only successful writes from this invocation, using receipt-first checks.
pub fn verify_deployed(project_id: &str, result: &mut DeployOrchestrationResult) -> Result<()> {
    let component_ids: Vec<String> = result
        .results
        .iter()
        // Command deploys already verified the selected version in the apply path;
        // there is no uploaded package or receipt to compare.
        .filter(|entry| {
            entry.status == "deployed"
                && !entry
                    .build_provenance
                    .as_ref()
                    .is_some_and(|provenance| provenance.source == types::BuildSource::HostCommand)
        })
        .map(|entry| entry.id.clone())
        .collect();
    if component_ids.is_empty() {
        return Ok(());
    }
    let checked = run(
        project_id,
        &DeployConfig {
            component_ids,
            check: true,
            ..DeployConfig::check_all_no_pull_head()
        },
    )?;
    for verification in checked.results {
        if let Some(entry) = result
            .results
            .iter_mut()
            .find(|entry| entry.id == verification.id)
        {
            if verification
                .content_manifest
                .as_ref()
                .is_none_or(|manifest| manifest.status != "match")
            {
                entry.status = "failed".into();
                entry.error = Some("Post-deploy receipt verification failed".into());
                result.summary.failed += 1;
                result.summary.succeeded = result.summary.succeeded.saturating_sub(1);
            }
            entry.content_manifest = verification.content_manifest;
        }
    }
    Ok(())
}

/// Run deployment for a project, resolving project and SSH context once.
pub fn run(project_id: &str, config: &DeployConfig) -> Result<DeployOrchestrationResult> {
    validate_preview_mode(config)?;
    // One deploy reuses one SSH connection per server (#16806).
    let _ssh_mux = homeboy_core::server::ssh_mux::scope();
    let mut artifacts = preparation::DeploymentArtifactStore::default();
    // Single-project deploy is its own unit of work: resolve once here so the
    // receipt read, write, and invalidation below all address one home (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let prepared = prepare_project_deployment(roots.data(), project_id, config, &mut artifacts)?;
    apply_project_deployment(roots.data(), prepared)
}

fn validate_preview_mode(config: &DeployConfig) -> Result<()> {
    if config.package_only
        && (!config.dry_run || !config.outdated || config.requested_ref.is_none() || config.check)
    {
        return Err(Error::validation_invalid_argument(
            "package_only",
            "--package-only requires --dry-run --outdated --ref and cannot be combined with --check",
            None,
            None,
        ));
    }
    Ok(())
}

enum PreparedProjectKind {
    Provider(provider::PreparedProviderDeployment),
    Server {
        ctx: Box<homeboy_core::context::RemoteProjectContext>,
        base_path: String,
        deployment: orchestration::PreparedDeployment,
    },
}

struct PreparedProjectDeployment {
    project: project::Project,
    config: DeployConfig,
    observation: Option<lifecycle::DeployObservation>,
    kind: PreparedProjectKind,
}

fn prepare_project_deployment(
    data_root: &std::path::Path,
    project_id: &str,
    config: &DeployConfig,
    artifacts: &mut preparation::DeploymentArtifactStore,
) -> Result<PreparedProjectDeployment> {
    let project = project::load(project_id)?;
    let config = &ownership::resolve_selection(&project, config)?;
    let source =
        lifecycle_identity(&[project_id.to_string()], &config.component_ids, config).source;
    let mut observation = should_observe_deploy(config)
        .then(|| lifecycle::DeployObservation::start(project_id, &source))
        .transpose()?;
    let admitted_run_id = observation.as_ref().map(|run| run.run_id().to_string());
    if let Some(provider) = provider::prepare_if_configured(project_id, &project, config)
        .map_err(|error| attach_admitted_run_id(error, admitted_run_id.as_deref()))?
    {
        return Ok(PreparedProjectDeployment {
            project,
            config: config.clone(),
            observation,
            kind: PreparedProjectKind::Provider(provider),
        });
    }
    // A version-pinned release asset is resolved remotely before orchestration;
    // requiring its configured checkout to exist would reintroduce a mutable
    // source gate. Other modes retain the existing early local-path validation.
    //
    // `--check` is read-only and returns before any build or remote write, so
    // this fail-closed gate protects nothing there — it only aborts the status
    // pass and hides every other component (#12214). Check mode reports each
    // absent checkout as a scoped skipped result instead.
    //
    // `--outdated` is exempt for the same reason as a version-pinned deploy:
    // component-by-component resolution (not this project-wide pre-check) is
    // what actually knows whether a missing local_path is fatal or
    // release-materializable (#14782). This gate's own
    // `validate_deploy_component_local_paths` has no such per-component
    // fallback — deferring to resolution lets a project mixing local-build
    // and checkout-less GitHub-backed components run `--outdated` without
    // every component needing a clone up front. A component that genuinely
    // cannot resolve still fails, just at resolution instead of here, with
    // the same underlying message.
    if !config.check
        && !config.outdated
        && config.expected_version.is_none()
        && config.prepared_projection.is_none()
        && config.prepared_artifact.is_none()
    {
        project::validate_deploy_component_local_paths(&project, &config.component_ids)
            .map_err(|error| attach_admitted_run_id(error, admitted_run_id.as_deref()))?;
    }
    preflight_prepared_payload_binding(&project, project_id, config)
        .map_err(|error| attach_admitted_run_id(error, admitted_run_id.as_deref()))?;
    let (ctx, base_path) = resolve_project_ssh_with_base_path(project_id)
        .map_err(|error| attach_admitted_run_id(error, admitted_run_id.as_deref()))?;
    let deployment = orchestration::prepare_components(
        data_root,
        config,
        &project,
        &ctx,
        &base_path,
        artifacts,
        observation.as_mut(),
    )
    .map_err(|error| attach_admitted_run_id(error, admitted_run_id.as_deref()))?;
    Ok(PreparedProjectDeployment {
        project,
        config: config.clone(),
        observation,
        kind: PreparedProjectKind::Server {
            ctx: Box::new(ctx),
            base_path,
            deployment,
        },
    })
}

fn apply_project_deployment(
    data_root: &std::path::Path,
    prepared: PreparedProjectDeployment,
) -> Result<DeployOrchestrationResult> {
    let PreparedProjectDeployment {
        project,
        config,
        mut observation,
        kind,
    } = prepared;
    let admitted_run_id = observation.as_ref().map(|run| run.run_id().to_string());
    let (mut result, server_route) = match kind {
        PreparedProjectKind::Provider(prepared) => (
            provider::apply_prepared(prepared, observation.as_mut())
                .map_err(|error| attach_admitted_run_id(error, admitted_run_id.as_deref()))?,
            false,
        ),
        PreparedProjectKind::Server {
            ctx,
            base_path,
            deployment,
        } => {
            let result = match deployment {
                orchestration::PreparedDeployment::Complete(result) => result,
                orchestration::PreparedDeployment::Apply(plan) => {
                    orchestration::apply_prepared_components(
                        data_root,
                        *plan,
                        &ctx,
                        &base_path,
                        observation.as_mut(),
                    )
                    .map_err(|error| attach_admitted_run_id(error, admitted_run_id.as_deref()))?
                }
            };
            (result, true)
        }
    };
    if server_route {
        disclose_server_routes(&project, &config, &mut result);
    }
    if let Some(observation) = observation.as_mut() {
        let failed = result.exit_code() != 0;
        observation.finish(
            if !failed {
                homeboy_core::observation::RunStatus::Pass
            } else {
                homeboy_core::observation::RunStatus::Fail
            },
            failed.then(|| {
                result
                    .failure_detail()
                    .unwrap_or_else(|| "deployment reported one or more failures".to_string())
            }),
        );
        result.deploy_run_id = Some(observation.run_id().to_string());
    }
    Ok(result)
}

fn project_preflight_failed(prepared: &PreparedProjectDeployment) -> bool {
    match &prepared.kind {
        PreparedProjectKind::Provider(_) => false,
        PreparedProjectKind::Server {
            deployment: orchestration::PreparedDeployment::Complete(result),
            ..
        } => result.summary.failed > 0,
        PreparedProjectKind::Server {
            deployment: orchestration::PreparedDeployment::Apply(_),
            ..
        } => false,
    }
}

fn project_requires_apply(prepared: &PreparedProjectDeployment) -> bool {
    match &prepared.kind {
        PreparedProjectKind::Provider(_) => !prepared.config.dry_run && !prepared.config.check,
        PreparedProjectKind::Server {
            deployment: orchestration::PreparedDeployment::Apply(_),
            ..
        } => true,
        PreparedProjectKind::Server {
            deployment: orchestration::PreparedDeployment::Complete(_),
            ..
        } => false,
    }
}

fn abort_project_before_apply(
    mut prepared: PreparedProjectDeployment,
    reason: &str,
) -> Result<DeployOrchestrationResult> {
    let run_id = prepared
        .observation
        .as_ref()
        .map(|observation| observation.run_id().to_string());
    if let Some(observation) = prepared.observation.as_mut() {
        observation.finish(
            homeboy_core::observation::RunStatus::Fail,
            Some(reason.to_string()),
        );
    }
    Err(attach_admitted_run_id(
        Error::validation_invalid_argument(
            "projects",
            reason,
            Some(prepared.project.id),
            Some(vec![
                "Resolve every reported target preflight failure, then rerun the complete deployment"
                    .to_string(),
            ]),
        ),
        run_id.as_deref(),
    ))
}

struct PreparedTargetJob {
    project_id: String,
    timer: PhaseTimer,
    preparation: Result<PreparedProjectDeployment>,
}

struct TargetOutcome {
    project_id: String,
    result: Result<DeployOrchestrationResult>,
    timings: homeboy_engine_primitives::phase_timing::PhaseTimingReport,
}

/// A multi-target deploy's checkpoint together with the run row that stores it.
type CheckpointedRun = (lifecycle::DeployLifecycleRun, lifecycle::DeployObservation);

fn persist_target_outcome(
    lifecycle_run: &std::sync::Mutex<Option<CheckpointedRun>>,
    project_id: &str,
    result: &Result<DeployOrchestrationResult>,
    timings: &homeboy_engine_primitives::phase_timing::PhaseTimingReport,
) -> Result<()> {
    let mut lifecycle_run = lifecycle_run
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some((run, observation)) = lifecycle_run.as_mut() else {
        return Ok(());
    };
    let (status, error) = match result {
        Ok(result) if result.exit_code() == 0 => (lifecycle::DeployTargetStatus::Succeeded, None),
        Ok(result) => {
            let applied_unverified_only = result
                .results
                .iter()
                .any(|row| row.status == "applied_unverified")
                && result.results.iter().all(|row| row.status != "failed");
            let error = result
                .failure_detail()
                .unwrap_or_else(|| "Deployment failed".to_string());
            (
                if applied_unverified_only {
                    lifecycle::DeployTargetStatus::AppliedUnverified
                } else {
                    lifecycle::DeployTargetStatus::Failed
                },
                Some(error),
            )
        }
        Err(error) => (
            lifecycle::DeployTargetStatus::Failed,
            Some(error.to_string()),
        ),
    };
    run.update_target(project_id, status, error, Some(timings.clone()));
    observation.save_checkpoint(run)
}

/// Record which deliverable each dual-deliverable component actually deployed.
///
/// Everything reaching here took the server route; the provider route returns
/// from `provider::run_if_configured` above and labels itself. A component with
/// one deliverable had no choice to report, so only a component that also
/// declares a deployment provider is annotated (#12853). Resolution failures
/// are skipped: this is disclosure on a completed deploy, never a new gate.
fn disclose_server_routes(
    project: &project::Project,
    config: &DeployConfig,
    result: &mut DeployOrchestrationResult,
) {
    for row in &mut result.results {
        if row.remote_path_conflict.is_some()
            || row
                .warnings
                .iter()
                .any(|warning| warning.starts_with("deployment route:"))
        {
            continue;
        }
        let Ok(component) = planning::resolve_project_component(
            project,
            &row.id,
            None,
            config.prepared_projection.as_ref(),
        ) else {
            continue;
        };
        if let Some(disclosure) = route::server_route_disclosure(&component, project, config) {
            row.warnings.push(disclosure);
        }
    }
}

fn attach_admitted_run_id(mut error: Error, run_id: Option<&str>) -> Error {
    if let (Some(run_id), Some(details)) = (run_id, error.details.as_object_mut()) {
        details.insert(
            "deploy_run_id".to_string(),
            serde_json::Value::String(run_id.to_string()),
        );
    }
    error
}

/// Read-only planning modes do not create a deployment lifecycle. Every mode
/// that can build or mutate a target is admitted before any expensive source work.
fn should_observe_deploy(config: &DeployConfig) -> bool {
    !config.dry_run && !config.check
}

/// Bind caller-supplied payloads before SSH context or lifecycle work begins.
/// Locally prepared payloads follow the same binding primitive after preparation
/// retains their process-local ownership guards.
fn preflight_prepared_payload_binding(
    project: &project::Project,
    project_id: &str,
    config: &DeployConfig,
) -> Result<()> {
    let Some(artifact) = config.prepared_artifact.as_ref() else {
        return Ok(());
    };
    let base_path = require_project_base_path(project_id, project)?;
    let components = config
        .component_ids
        .iter()
        .map(|component_id| {
            planning::resolve_project_component(
                project,
                component_id,
                None,
                config.prepared_projection.as_ref(),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let payloads =
        std::collections::HashMap::from([(artifact.component_id.clone(), artifact.clone())]);
    match binding::bind_project_payloads(project, &base_path, &components, &payloads) {
        Ok(_) => return Ok(()),
        Err(error)
            if error
                .details
                .get("field")
                .and_then(serde_json::Value::as_str)
                == Some("remotePath")
                && error
                    .details
                    .get("problem")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|problem| problem.contains("requires path_root")) =>
        {
            // Detector-backed roots require read-only remote inspection before binding.
        }
        Err(error) => return Err(error),
    }

    let (ctx, base_path) = resolve_project_ssh_with_base_path(project_id)?;
    let project = path_roots::project_with_detected_path_roots(
        project,
        &components,
        &base_path,
        &ctx.client,
        "deploy",
    );
    binding::bind_project_payloads(&project, &base_path, &components, &payloads)?;
    Ok(())
}

/// Deadline-aware remote-version probe for interactive project status.
pub fn fetch_project_remote_versions_with_deadline(
    project_id: &str,
    components: &[component::Component],
    deadline: std::time::Instant,
) -> Result<RemoteVersionProbeResult> {
    let project = project::load(project_id)?;
    let (ctx, base_path) = resolve_project_ssh_with_base_path(project_id)?;
    Ok(
        version_overrides::fetch_remote_versions_for_project_with_deadline(
            components,
            Some(&project),
            &base_path,
            &ctx.client,
            deadline,
        ),
    )
}

/// Deploy components across multiple projects.
///
/// Reuses a validated prepared artifact or verified release asset across targets
/// while keeping per-target lifecycle state isolated for resumable deployments.
///
/// Unknown project IDs are skipped (not fatal) so stale target references
/// don't block the rest.
pub fn run_multi(
    project_ids: &[String],
    component_ids: &[String],
    config: &DeployConfig,
) -> Result<MultiDeployResult> {
    validate_preview_mode(config)?;
    let _ssh_mux = homeboy_core::server::ssh_mux::scope();
    if component_ids.is_empty() {
        return Err(Error::validation_invalid_argument(
            "component_ids",
            "At least one component ID is required for multi-project deployment",
            None,
            None,
        ));
    }
    // Validate project IDs, skip unknown ones
    let known_projects = project::list_ids().unwrap_or_default();
    let mut unknown_projects = Vec::new();
    let valid_project_ids: Vec<&String> = project_ids
        .iter()
        .filter(|pid| {
            if known_projects.contains(pid) {
                true
            } else {
                unknown_projects.push(pid.to_string());
                false
            }
        })
        .collect();

    for pid in &unknown_projects {
        homeboy_core::log_status!("deploy", "Skipping unknown project '{}'", pid);
    }

    if valid_project_ids.is_empty() {
        return Err(Error::validation_invalid_argument(
            "projects",
            format!(
                "No valid projects found — all specified projects are unknown: {}",
                unknown_projects.join(", ")
            ),
            None,
            None,
        ));
    }

    if let Some(prepared_artifact) = config.prepared_artifact.as_ref() {
        for component_id in component_ids {
            prepared_artifact.validate(component_id, config.expected_version.as_deref())?;
        }
    }

    // Every supplied payload must bind safely before this multi-target run
    // creates lifecycle state or resolves an SSH context for any project.
    let mut target_jobs = Vec::with_capacity(valid_project_ids.len());
    for project_id in &valid_project_ids {
        let project = project::load(project_id)?;
        preflight_prepared_payload_binding(&project, project_id, config)?;
    }

    homeboy_core::log_status!(
        "deploy",
        "Deploying {:?} to {} project(s){}...",
        component_ids,
        valid_project_ids.len(),
        if unknown_projects.is_empty() {
            String::new()
        } else {
            format!(" ({} skipped)", unknown_projects.len())
        }
    );

    // One resolution for the whole run. The checkpoint lives on the aggregate
    // deploy run's observation row, so every checkpoint read and write below
    // addresses the store under this root (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let identity = lifecycle_identity(project_ids, component_ids, config);
    let control_plane_lineage = config
        .prepared_projection
        .as_ref()
        .and_then(|projection| projection.control_plane.as_ref());
    let artifact_sha256 = config
        .prepared_artifact
        .as_ref()
        .map(|artifact| artifact.sha256.as_str());
    let mut lifecycle_run: Option<CheckpointedRun> = if config.dry_run || config.check {
        None
    } else if let Some(id) = config.resume_run_id.as_deref() {
        let (observation, run) =
            lifecycle::DeployObservation::resume_checkpointed_in_roots(&roots, id, &identity)?;
        Some((run, observation))
    } else {
        let run = lifecycle::DeployLifecycleRun::new(Uuid::new_v4().to_string(), identity.clone());
        let observation = lifecycle::DeployObservation::start_checkpointed_in_roots(
            &roots,
            &run,
            "multi",
            control_plane_lineage,
            artifact_sha256,
        )?;
        Some((run, observation))
    };
    let checkpoint_run_id = lifecycle_run.as_ref().map(|(run, _)| run.id.clone());
    let deploy_run_id = checkpoint_run_id.clone();

    let mut project_results = Vec::new();
    let mut succeeded: u32 = 0;
    let mut failed: u32 = 0;
    let mut skipped: u32 = unknown_projects.len() as u32;
    let mut planned: u32 = 0;
    // Payload ownership spans the complete fanout. Equal target-independent
    // preparation requests therefore build or download once, while requests
    // with genuinely different source inputs retain separate payloads.
    let mut artifacts = preparation::DeploymentArtifactStore::default();
    // Record skipped results for unknown projects
    for pid in &unknown_projects {
        project_results.push(ProjectDeployResult {
            project_id: pid.clone(),
            status: "skipped".to_string(),
            error: Some(format!("Project '{}' not found — skipped", pid)),
            results: vec![],
            summary: DeploySummary {
                total: 0,
                succeeded: 0,
                skipped: 0,
                failed: 0,
            },
            phase_timings: None,
            observation_run_id: None,
        });
    }

    for project_id in &valid_project_ids {
        homeboy_core::log_status!("deploy", "Deploying to project '{}'...", project_id);

        // Per-target config is the caller's config with exactly two deltas:
        // the explicitly requested component set, and a cleared resume id so
        // each project target starts its own lifecycle run. Everything else is
        // carried by `..config.clone()` so a new `DeployConfig` field can never
        // be silently dropped here.
        let project_config = DeployConfig {
            component_ids: component_ids.to_vec(),
            resume_run_id: None,
            ..config.clone()
        };

        if lifecycle_run
            .as_ref()
            .is_some_and(|(run, _)| run.target_skips_mutation_retry(project_id))
        {
            let mut timer = PhaseTimer::new();
            timer.record_skipped("transfer");
            timer.record_skipped("install");
            timer.record_skipped("verify");
            let status = lifecycle_run
                .as_ref()
                .and_then(|(run, _)| run.target_status(project_id))
                .expect("skip status from lifecycle state");
            project_results.push(ProjectDeployResult {
                project_id: project_id.to_string(),
                status: "skipped".to_string(),
                error: Some(match status {
                    lifecycle::DeployTargetStatus::AppliedUnverified => {
                        format!(
                            "Mutation already applied in the resumed deploy run; reverify with 'homeboy deploy --project {} --check'",
                            project_id
                        )
                    }
                    lifecycle::DeployTargetStatus::Unknown => {
                        "Deployment dispatch is recovery-required after an interrupted process; reconcile authoritative provider evidence before retrying".to_string()
                    }
                    _ => "Already succeeded in the resumed deploy run".to_string(),
                }),
                results: vec![],
                summary: DeploySummary {
                    total: 0,
                    succeeded: 0,
                    failed: 0,
                    skipped: 1,
                },
                phase_timings: Some(timer.into_report()),
                observation_run_id: None,
            });
            skipped += 1;
            continue;
        }

        if let Some((run, observation)) = lifecycle_run.as_mut() {
            run.update_target(
                project_id,
                lifecycle::DeployTargetStatus::Running,
                None,
                None,
            );
            observation.save_checkpoint(run)?;
        }
        let mut timer = PhaseTimer::new();
        let preparation = timer.time("prepare", || {
            prepare_project_deployment(roots.data(), project_id, &project_config, &mut artifacts)
        });
        target_jobs.push(PreparedTargetJob {
            project_id: project_id.to_string(),
            timer,
            preparation,
        });
    }

    let preflight_failed = !config.dry_run
        && !config.check
        && target_jobs.iter().any(|job| match &job.preparation {
            Ok(prepared) => project_preflight_failed(prepared),
            Err(_) => true,
        });
    let lifecycle_run = std::sync::Mutex::new(lifecycle_run);
    let target_outcomes = parallel::map_bounded(target_jobs, config.max_concurrency, |job| {
        let PreparedTargetJob {
            project_id,
            mut timer,
            preparation,
        } = job;
        let mut result = match preparation {
            Ok(prepared) if preflight_failed && project_requires_apply(&prepared) => {
                timer.time("apply", || {
                    abort_project_before_apply(
                        prepared,
                        "Multi-target preflight failed; no target application was started",
                    )
                })
            }
            Ok(prepared) => {
                timer.time("apply", || apply_project_deployment(roots.data(), prepared))
            }
            Err(error) => Err(error),
        };
        let timings = timer.into_report();
        if let Err(error) = persist_target_outcome(&lifecycle_run, &project_id, &result, &timings) {
            result = Err(error);
        }
        TargetOutcome {
            project_id,
            result,
            timings,
        }
    });

    let mut aggregate_observation = lifecycle_run
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .map(|(_, observation)| observation);
    for outcome in target_outcomes {
        let TargetOutcome {
            project_id,
            result,
            timings,
        } = outcome;
        match result {
            Ok(result) => {
                let observation_run_id = result.deploy_run_id.clone();
                if let (Some(aggregate), Some(target_run_id)) = (
                    aggregate_observation.as_mut(),
                    observation_run_id.as_deref(),
                ) {
                    aggregate.link_target(&project_id, target_run_id)?;
                }
                let deploy_failed = result.exit_code() != 0;
                let is_planned = config.dry_run || config.check;

                if deploy_failed {
                    let error_msg = result
                        .failure_detail()
                        .unwrap_or_else(|| "Deployment failed".to_string());
                    let applied_unverified_only = result
                        .results
                        .iter()
                        .any(|row| row.status == "applied_unverified")
                        && result.results.iter().all(|row| row.status != "failed");

                    project_results.push(ProjectDeployResult {
                        project_id: project_id.clone(),
                        status: if applied_unverified_only {
                            "applied_unverified".to_string()
                        } else {
                            "failed".to_string()
                        },
                        error: Some(error_msg),
                        results: result.results,
                        summary: result.summary,
                        phase_timings: Some(timings.clone()),
                        observation_run_id,
                    });
                    failed += 1;
                } else if is_planned {
                    project_results.push(ProjectDeployResult {
                        project_id: project_id.clone(),
                        status: "planned".to_string(),
                        error: None,
                        results: result.results,
                        summary: result.summary,
                        phase_timings: Some(timings.clone()),
                        observation_run_id,
                    });
                    planned += 1;
                } else {
                    project_results.push(ProjectDeployResult {
                        project_id: project_id.clone(),
                        status: "deployed".to_string(),
                        error: None,
                        results: result.results,
                        summary: result.summary,
                        phase_timings: Some(timings.clone()),
                        observation_run_id,
                    });
                    succeeded += 1;
                }
            }
            Err(e) => {
                let observation_run_id = e
                    .details
                    .get("deploy_run_id")
                    .and_then(serde_json::Value::as_str)
                    .map(ToOwned::to_owned);
                if let (Some(aggregate), Some(target_run_id)) = (
                    aggregate_observation.as_mut(),
                    observation_run_id.as_deref(),
                ) {
                    aggregate.link_target(&project_id, target_run_id)?;
                }
                project_results.push(ProjectDeployResult {
                    project_id: project_id.clone(),
                    status: "failed".to_string(),
                    error: Some(e.to_string()),
                    results: vec![],
                    summary: DeploySummary {
                        total: 0,
                        succeeded: 0,
                        skipped: 0,
                        failed: 1,
                    },
                    phase_timings: Some(timings.clone()),
                    observation_run_id,
                });
                failed += 1;
            }
        }
    }

    let total_projects = project_results.len() as u32;

    if let Some(aggregate) = aggregate_observation.as_mut() {
        aggregate.project_target_tasks(&project_results)?;
        aggregate.finish(
            if failed == 0 {
                homeboy_core::observation::RunStatus::Pass
            } else {
                homeboy_core::observation::RunStatus::Fail
            },
            (failed > 0).then_some("deployment reported one or more target failures".to_string()),
        );
    }

    Ok(MultiDeployResult {
        component_ids: component_ids.to_vec(),
        projects: project_results,
        summary: MultiDeploySummary {
            total_projects,
            succeeded,
            failed,
            skipped,
            planned,
        },
        deploy_run_id,
        resume_run_id: checkpoint_run_id,
    })
}

fn lifecycle_identity(
    project_ids: &[String],
    component_ids: &[String],
    config: &DeployConfig,
) -> lifecycle::DeployRunIdentity {
    let mut components = component_ids.to_vec();
    components.sort();
    let mut targets = project_ids.to_vec();
    targets.sort();
    let source = if !config.requested_refs.is_empty() {
        config
            .requested_refs
            .iter()
            .map(|(component, reference)| format!("{component}@{reference}"))
            .collect::<Vec<_>>()
            .join(",")
    } else {
        config.requested_ref.clone().unwrap_or_else(|| {
            if config.head {
                "HEAD".to_string()
            } else if let Some(artifact) = config.prepared_artifact.as_ref() {
                format!("{}@{}", artifact.tag, artifact.source_commit)
            } else {
                "release-tag".to_string()
            }
        })
    };
    let artifact = config.prepared_artifact.as_ref().map_or_else(
        || {
            config
                .expected_version
                .clone()
                .unwrap_or_else(|| "resolved-at-preflight".to_string())
        },
        |prepared| format!("sha256:{};size={}", prepared.sha256, prepared.size_bytes),
    );
    lifecycle::DeployRunIdentity {
        source,
        // Artifact selection is an input policy before preparation. Per-component
        // provenance remains in the result after preparation has resolved it.
        artifact,
        components,
        targets,
        policy: format!(
            "all={};outdated={};behind_upstream={};force={};skip_build={};keep_deps={};no_pull={};allow_stale_source={};allow_downgrade={};head={};tagged={}",
            config.all, config.outdated, config.behind_upstream, config.force, config.skip_build,
            config.keep_deps, config.no_pull, config.allow_stale_source, config.allow_downgrade,
            config.head, config.tagged
        ),
    }
}

/// Find all projects that use any of the specified components.
///
/// Used by release deployment to reach every project that uses the component.
pub fn resolve_shared_targets(component_ids: &[String]) -> Result<Vec<String>> {
    if component_ids.is_empty() {
        return Err(Error::validation_invalid_argument(
            "component",
            "At least one component ID is required to resolve shared deploy targets",
            None,
            None,
        ));
    }

    let mut project_ids: Vec<String> = Vec::new();
    for component_id in component_ids {
        let using = component::projects_using(component_id).unwrap_or_default();
        for pid in using {
            if !project_ids.contains(&pid) {
                project_ids.push(pid);
            }
        }
    }

    if project_ids.is_empty() {
        return Err(Error::validation_invalid_argument(
            "component",
            format!("No projects found using component(s): {:?}", component_ids),
            None,
            Some(vec![
                "Run 'homeboy component shared' to see component usage".to_string(),
            ]),
        ));
    }

    Ok(project_ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_core::component::{Component, ScopedExtensionConfig, VersionTarget};
    use homeboy_core::project::{Project, ProjectComponentAttachment};
    use homeboy_core::server::{self, Server};
    use homeboy_core::test_support::with_isolated_home;
    use homeboy_extension_contract::manifest_capabilities::DeployCapability;
    use homeboy_extension_contract::{ExtensionManifest, RemotePathRootRule};
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;

    fn deploy_config() -> DeployConfig {
        DeployConfig {
            component_ids: vec!["plugin".to_string()],
            dry_run: true,
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_deploy_through_public_run() {
        with_isolated_home(|home| {
            let root = home.path();
            let install = root.join("installed");
            std::fs::create_dir(&install).expect("install directory");
            let version_file = install.join("VERSION");
            let attempts = root.join("attempts");
            let response = root.join("response");
            let upgrader = root.join("upgrade");
            let quote =
                |path: &Path| homeboy_core::error::posix_quote_arg(&path.display().to_string());
            homeboy_test_support::write_executable(&upgrader, &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> {}\nread code version < {}\nif [ -n \"$version\" ]; then printf '%s\\n' \"$version\" > {}; fi\necho updater-output\necho updater-error >&2\nexit \"$code\"\n",
                quote(&attempts), quote(&response), quote(&version_file),
            ), 0o755).expect("write upgrader");

            let components = root.join(".config/homeboy/components");
            std::fs::create_dir_all(&components).expect("registry");
            std::fs::write(
                components.join("service.json"),
                r#"{"remote_url":"https://github.com/example/service"}"#,
            )
            .expect("register release source");
            let manifest = serde_json::json!({
                "id": "service",
                "deploy_strategy": "command",
                "command_deploy": {"apply": format!("{} {{{{version}}}}", quote(&upgrader))},
                "version_targets": [{"file": "VERSION", "pattern": r"(\d+\.\d+\.\d+)"}],
                "changelog_target": "CHANGELOG.md"
            });
            let changelog = "# Changelog\n\n## [1.2.0]\n### Added\n- New release\n\n## [1.1.0]\n### Fixed\n- Earlier fix\n";
            let _github = crate::test_support::OfflineGithub::with_binaries(
                "#!/bin/sh\necho fixture-token\n",
                &format!("#!/bin/sh\ncat >/dev/null\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  *git/matching-refs/tags/*) printf '[]\\n200' ;;\n  *releases/latest) printf '%s\\n200' '{{\"tag_name\":\"v1.2.0\"}}' ;;\n  *releases/tags/v1.1.0) printf '%s\\n200' '{{\"tag_name\":\"v1.1.0\"}}' ;;\n  */v1.2.0/homeboy.json) printf '%s\\n200' {} ;;\n  */contents/CHANGELOG.md?ref=v1.2.0) printf '%s\\n200' {} ;;\n  *) printf '\\n404' ;;\nesac\n",
                    homeboy_core::error::posix_quote_arg(&manifest.to_string()),
                    homeboy_core::error::posix_quote_arg(changelog),
                ),
            );
            let client = crate::test_support::local_client();
            server::save(&Server {
                id: "local".into(),
                host: client.host,
                user: client.user,
                port: client.port,
                identity_file: None,
                aliases: vec![],
                kind: None,
                auth: None,
                env: Default::default(),
                runner: None,
            })
            .expect("save local server");
            project::save(&Project {
                id: "site".into(),
                server_id: Some("local".into()),
                base_path: Some(root.display().to_string()),
                components: vec![ProjectComponentAttachment {
                    id: "service".into(),
                    remote_path: Some(install.display().to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .expect("save project");
            std::fs::write(&version_file, "1.0.0\n").expect("initial install");
            let config = DeployConfig {
                outdated: true,
                ..Default::default()
            };
            let checked = run(
                "site",
                &DeployConfig {
                    check: true,
                    ..config.clone()
                },
            )
            .expect("check");
            assert_eq!(
                checked.results[0].status, "checked",
                "{:?}",
                checked.results[0].warnings
            );
            assert_eq!(
                checked.results[0].component_status,
                Some(ComponentStatus::NeedsUpdate)
            );
            let preview = run(
                "site",
                &DeployConfig {
                    dry_run: true,
                    ..config.clone()
                },
            )
            .expect("preview");
            let planned = &preview.results[0];
            assert_eq!(planned.status, "planned");
            assert_eq!(planned.previous_version.as_deref(), Some("1.0.0"));
            assert_eq!(planned.changes.len(), 2, "{:?}", planned.warnings);
            let pinned = run(
                "site",
                &DeployConfig {
                    dry_run: true,
                    expected_version: Some("1.1.0".into()),
                    ..config.clone()
                },
            )
            .expect("pinned preview");
            assert_eq!(pinned.results[0].local_version.as_deref(), Some("1.1.0"));
            assert_eq!(pinned.results[0].deployed_ref.as_deref(), Some("v1.1.0"));
            assert!(!attempts.exists(), "read-only commands must not apply");
            let error = run(
                "site",
                &DeployConfig {
                    dry_run: true,
                    requested_ref: Some("main".into()),
                    ..config.clone()
                },
            )
            .expect_err("command strategy rejects exact refs");
            assert!(error.message.contains("does not support --ref"), "{error}");

            for (response_text, exit, status, failed) in [
                ("75\n", 75, "deferred", 0),
                ("42\n", 42, "failed", 1),
                ("0\n", 0, "applied_unverified", 1),
                ("0 1.3.0\n", 0, "deployed", 0),
            ] {
                std::fs::write(&response, response_text).expect("host response");
                let result = run("site", &config).expect("deployment result");
                let row = &result.results[0];
                assert_eq!(row.status, status, "{:?}", row.error);
                assert_eq!(row.deploy_exit_code, Some(exit));
                assert_eq!(result.summary.failed, failed);
                assert_eq!(result.exit_code(), failed as i32);
                assert!(row.artifact_path.is_none());
                if status == "failed" {
                    let error = row.error.as_deref().expect("failure evidence");
                    assert!(error.contains("updater-output") && error.contains("updater-error"));
                }
                if status == "deployed" {
                    assert_eq!(row.remote_version.as_deref(), Some("1.3.0"));
                    assert_eq!(row.previous_version, planned.previous_version);
                    assert_eq!(row.changes.len(), planned.changes.len());
                }
            }
            assert_eq!(
                std::fs::read_to_string(&attempts).expect("apply log"),
                "1.2.0\n".repeat(4)
            );
            let current = run("site", &config).expect("current install");
            assert!(current.results.is_empty());
        });
    }

    fn save_artifactless_project(
        root: &Path,
        attachment: ProjectComponentAttachment,
    ) -> std::path::PathBuf {
        server::save(&Server {
            id: "local".into(),
            host: "localhost".into(),
            user: "test".into(),
            port: 22,
            identity_file: None,
            aliases: vec![],
            kind: None,
            auth: None,
            env: Default::default(),
            runner: None,
        })
        .expect("save server");
        let source = root.join("source");
        let install = root.join("installed");
        for path in [&source, &install] {
            std::fs::create_dir(path).expect("component directory");
        }
        std::fs::write(
            source.join("homeboy.json"),
            r#"{"id":"service","deploy_strategy":"command","command_deploy":{"apply":"false"},"version_targets":[{"file":"VERSION","pattern":"([0-9.]+)"}]}"#,
        )
        .expect("write service config");
        std::fs::write(source.join("VERSION"), "1.2.0\n").expect("source version");
        homeboy_test_support::git::init(&source);
        homeboy_test_support::git::commit_all(&source, "Service release");
        homeboy_test_support::git::run(&source, &["tag", "v1.2.0"]);
        project::save(&Project {
            id: "site".into(),
            server_id: Some("local".into()),
            base_path: Some(root.display().to_string()),
            components: vec![
                ProjectComponentAttachment {
                    id: "service".into(),
                    local_path: source.display().to_string(),
                    remote_path: Some(install.display().to_string()),
                    ..Default::default()
                },
                attachment,
            ],
            ..Default::default()
        })
        .expect("save project");
        install.join("VERSION")
    }

    #[test]
    fn artifact_less_attachment_is_listed_without_failing_the_run() {
        with_isolated_home(|home| {
            let docs = home.path().join("docs");
            std::fs::create_dir(&docs).expect("docs directory");
            std::fs::write(docs.join("homeboy.json"), r#"{"id":"docs"}"#).expect("docs config");
            let version = save_artifactless_project(
                home.path(),
                ProjectComponentAttachment {
                    id: "docs".into(),
                    local_path: docs.display().to_string(),
                    ..Default::default()
                },
            );
            for (check, installed, service_status) in [
                (true, "1.0.0", Some("checked")),
                (false, "1.0.0", Some("planned")),
                (false, "1.2.0", None),
            ] {
                std::fs::write(&version, installed).expect("installed version");
                let result = run(
                    "site",
                    &DeployConfig {
                        check,
                        outdated: !check,
                        dry_run: !check,
                        ..Default::default()
                    },
                )
                .expect("project deploy result");
                let row = result
                    .results
                    .iter()
                    .find(|row| row.id == "docs")
                    .expect("docs result");
                assert_eq!(row.status, "skipped");
                assert_eq!(row.skip_reason, Some(SkipReason::NotDeployable));
                assert_eq!(
                    row.skip_detail.as_deref(),
                    Some("No artifact or deploy strategy is configured")
                );
                assert_eq!(result.exit_code(), 0);
                assert_eq!(result.summary.skipped, 1);
                assert_eq!(result.summary.total as usize, result.results.len());
                assert_eq!(
                    result
                        .results
                        .iter()
                        .find(|row| row.id == "service")
                        .map(|row| row.status.as_str()),
                    service_status
                );
            }
            let error = run(
                "site",
                &DeployConfig {
                    check: true,
                    component_ids: vec!["service".into(), "docs".into()],
                    ..Default::default()
                },
            )
            .expect_err("targeted check reports the non-deployable component");
            assert!(
                error.message.contains(
                    "Requested components cannot be deployed: docs (No artifact or deploy strategy is configured)"
                ),
                "{error}"
            );
        });
    }

    #[test]
    fn discarded_registry_deploy_settings_fail_the_run() {
        with_isolated_home(|home| {
            let registry = home.path().join(".config/homeboy/components");
            std::fs::create_dir_all(&registry).expect("registry");
            std::fs::write(
                registry.join("tool.json"),
                r#"{"remote_url":"https://github.com/example/tool","deploy_strategy":"command","command_deploy":{"apply":"false"}}"#,
            ).expect("standalone config");
            let _github = crate::test_support::OfflineGithub::with_binaries(
                "#!/bin/sh\necho fixture-token\n",
                "#!/bin/sh\ncat >/dev/null\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  *git/matching-refs/tags/*) printf '[]\\n200' ;;\n  *releases/latest) printf '%s\\n200' '{\"tag_name\":\"v1.0.0\"}' ;;\n  */v1.0.0/homeboy.json) printf '%s\\n200' '{\"id\":\"tool\"}' ;;\n  *) printf '\\n404' ;;\nesac\n",
            );
            let version = save_artifactless_project(
                home.path(),
                ProjectComponentAttachment {
                    id: "tool".into(),
                    ..Default::default()
                },
            );
            for (check, installed) in [(true, "1.0.0"), (false, "1.0.0"), (false, "1.2.0")] {
                std::fs::write(&version, installed).expect("installed version");
                let result = run(
                    "site",
                    &DeployConfig {
                        check,
                        outdated: !check,
                        dry_run: !check,
                        ..Default::default()
                    },
                )
                .expect("scoped result, not an error");
                let row = result
                    .results
                    .iter()
                    .find(|row| row.id == "tool")
                    .expect("tool result");
                assert_eq!(row.status, "skipped");
                assert_eq!(
                    row.skip_reason,
                    Some(SkipReason::Misconfigured),
                    "{:?}",
                    row.skip_detail
                );
                let detail = row.skip_detail.as_deref().expect("detail");
                assert!(
                    detail.contains("deploy_strategy, command_deploy"),
                    "{detail}"
                );
                assert!(detail.contains("component_overrides"), "{detail}");
                assert_eq!(result.summary.skipped, 1);
                assert_eq!(result.summary.total as usize, result.results.len());
                assert_eq!(result.exit_code(), 1);
            }
            let error = run(
                "site",
                &DeployConfig {
                    component_ids: vec!["tool".into()],
                    ..Default::default()
                },
            )
            .expect_err("targeted deploy fails closed");
            assert!(
                error.message.contains("No deployable components found"),
                "{error}"
            );
            assert!(error.message.contains("component_overrides"), "{error}");

            let error = run(
                "site",
                &DeployConfig {
                    check: true,
                    component_ids: vec!["service".into(), "tool".into()],
                    ..Default::default()
                },
            )
            .expect_err("targeted check reports the discarded settings");
            assert!(
                error
                    .message
                    .contains("Requested components cannot be deployed: tool ("),
                "{error}"
            );
            assert!(error.message.contains("component_overrides"), "{error}");

            let multi = run_multi(
                &["site".into()],
                &["tool".into()],
                &DeployConfig {
                    check: true,
                    ..Default::default()
                },
            )
            .expect("targeted check with only unresolved components returns scoped results");
            let [project] = multi.projects.as_slice() else {
                panic!("expected one project result, got {:?}", multi.projects);
            };
            assert_eq!(project.status, "failed");
            assert_eq!(multi.summary.failed, 1);
            assert_eq!(
                project.results[0].skip_reason,
                Some(SkipReason::Misconfigured)
            );
            let error = project.error.as_deref().expect("project failure detail");
            assert!(
                error.contains("tool") && error.contains("component_overrides"),
                "{error}"
            );
        });
    }

    #[test]
    fn multi_ref_preflight_reports_every_failure_deterministically_before_materialization() {
        let alpha = Component {
            id: "alpha".to_string(),
            local_path: "/definitely/missing/alpha".to_string(),
            ..Component::default()
        };
        let zebra = Component {
            id: "zebra".to_string(),
            local_path: "/definitely/missing/zebra".to_string(),
            ..Component::default()
        };

        let error = preflight_exact_refs(&[(&zebra, "zebra-ref"), (&alpha, "alpha-ref")])
            .expect_err("every required ref must be checked before preflight returns red");
        let alpha_at = error
            .message
            .find("component 'alpha' ref 'alpha-ref'")
            .expect("alpha failure");
        let zebra_at = error
            .message
            .find("component 'zebra' ref 'zebra-ref'")
            .expect("zebra failure");
        assert!(
            alpha_at < zebra_at,
            "multi-ref errors must be deterministic regardless of caller ordering: {}",
            error.message
        );

        let error = preflight_exact_refs(&[(&alpha, "first"), (&alpha, "second")])
            .expect_err("ambiguous component refs must fail before materialization");
        assert!(error.message.contains("component 'alpha' appears 2 times"));
    }

    #[test]
    fn deploy_planning_fails_closed_when_project_component_local_path_is_missing() {
        with_isolated_home(|_| {
            project::save(&Project {
                id: "site".to_string(),
                server_id: None,
                base_path: Some("/srv/site".to_string()),
                components: vec![ProjectComponentAttachment {
                    id: "plugin".to_string(),
                    local_path: "/tmp/homeboy-missing-component-path".to_string(),
                    remote_path: Some("wp-content/plugins/plugin".to_string()),
                    ..Default::default()
                }],
                ..Project::default()
            })
            .expect("save project");

            let err = run("site", &deploy_config()).expect_err("missing local_path should block");

            assert_eq!(err.code.as_str(), "validation.invalid_argument");
            assert!(err.message.contains("missing local_path"));
            assert!(err.hints.iter().any(|hint| {
                hint.message.contains(
                    "Component 'plugin' local_path '/tmp/homeboy-missing-component-path' does not exist",
                )
            }));
        });
    }

    #[test]
    fn every_mutating_deploy_mode_is_admitted_to_the_shared_lifecycle() {
        let ordinary = deploy_config();
        let mut head = ordinary.clone();
        head.dry_run = false;
        head.head = true;
        let mut exact_ref = head.clone();
        exact_ref.head = false;
        exact_ref.requested_ref = Some("d8abbeb".to_string());
        let mut ordinary_apply = head.clone();
        ordinary_apply.head = false;

        assert!(should_observe_deploy(&head));
        assert!(should_observe_deploy(&exact_ref));
        assert!(should_observe_deploy(&ordinary_apply));
        assert!(!should_observe_deploy(&ordinary));
        let mut check = ordinary;
        check.check = true;
        assert!(!should_observe_deploy(&check));
    }

    #[test]
    fn admitted_run_id_survives_public_error_propagation() {
        let error = attach_admitted_run_id(
            Error::validation_invalid_argument("deploy", "failed", None, None),
            Some("target-observation"),
        );

        assert_eq!(
            error.details["deploy_run_id"],
            serde_json::Value::String("target-observation".to_string())
        );
    }

    #[test]
    fn prepared_artifact_mismatch_fails_before_project_ssh_resolution() {
        with_isolated_home(|_| {
            project::save(&Project {
                id: "site".to_string(),
                ..Project::default()
            })
            .expect("save project");
            let missing_path = Path::new("/definitely/missing/prepared-artifact.zip");
            let config = DeployConfig {
                prepared_artifact: Some(PreparedDeployArtifact {
                    component_id: "plugin".to_string(),
                    path: missing_path.display().to_string(),
                    durable_path: missing_path.display().to_string(),
                    size_bytes: 0,
                    sha256: "not-a-real-sha".to_string(),
                    version: "1.2.3".to_string(),
                    tag: "v1.2.3".to_string(),
                    source_commit: "0123456789abcdef".to_string(),
                }),
                ..deploy_config()
            };

            let error = run_multi(&["site".to_string()], &["plugin".to_string()], &config)
                .expect_err("missing prepared artifact must stop before any target mutation");

            assert!(
                error.details.to_string().contains("prepared-artifact.zip"),
                "prepared artifact validation must fail before SSH resolution: {error:?}"
            );
        });
    }

    #[test]
    fn prepared_payload_preflight_detects_managed_path_roots() {
        with_isolated_home(|home| {
            let base_path = home.path().join("runtime");
            std::fs::create_dir_all(&base_path).expect("runtime root");
            let managed_root = base_path.join("wp-content");
            homeboy_core::config::save(&ExtensionManifest {
                id: "managed-paths".to_string(),
                name: "Managed Paths".to_string(),
                version: "1.0.0".to_string(),
                deploy: Some(DeployCapability {
                    verifications: Vec::new(),
                    overrides: Vec::new(),
                    protected_path_suffixes: Vec::new(),
                    owner_hints: Vec::new(),
                    archive_install: Vec::new(),
                    remote_path_inference: Vec::new(),
                    dependency_inference: Vec::new(),
                    path_roots: vec![RemotePathRootRule {
                        path_prefix: "wp-content".to_string(),
                        root: "wp_content".to_string(),
                        strip_prefix: true,
                        detect_command: Some(format!("printf {}", managed_root.to_string_lossy())),
                    }],
                    version_patterns: Vec::new(),
                    since_tag: None,
                }),
                ..serde_json::from_value(serde_json::json!({
                    "name": "Managed Paths",
                    "version": "1.0.0"
                }))
                .expect("extension manifest")
            })
            .expect("save extension");
            server::save(&Server {
                id: "local".to_string(),
                host: "localhost".to_string(),
                user: "test".to_string(),
                port: 22,
                identity_file: None,
                aliases: vec![],
                kind: None,
                auth: None,
                env: Default::default(),
                runner: None,
            })
            .expect("save local server");
            let project = Project {
                id: "site".to_string(),
                server_id: Some("local".to_string()),
                base_path: Some(base_path.display().to_string()),
                components: vec![ProjectComponentAttachment {
                    id: "plugin".to_string(),
                    local_path: "/stale/plugin".to_string(),
                    remote_path: Some("../wp-content/plugins/plugin".to_string()),
                    ..Default::default()
                }],
                ..Project::default()
            };
            project::save(&project).expect("save project");
            let component = Component {
                id: "plugin".to_string(),
                local_path: "/release/plugin".to_string(),
                remote_path: "../wp-content/plugins/plugin".to_string(),
                extensions: Some(HashMap::from([(
                    "managed-paths".to_string(),
                    ScopedExtensionConfig::default(),
                )])),
                ..Default::default()
            };
            let config = DeployConfig {
                expected_version: Some("1.2.3".to_string()),
                prepared_projection: Some(PreparedDeployProjection {
                    components: BTreeMap::from([("site:plugin".to_string(), component)]),
                    control_plane: None,
                }),
                prepared_artifact: Some(PreparedDeployArtifact {
                    component_id: "plugin".to_string(),
                    path: "/source/plugin.zip".to_string(),
                    durable_path: "/durable/plugin.zip".to_string(),
                    size_bytes: 7,
                    sha256: "hash".to_string(),
                    version: "1.2.3".to_string(),
                    tag: "v1.2.3".to_string(),
                    source_commit: "commit".to_string(),
                }),
                ..deploy_config()
            };

            preflight_prepared_payload_binding(&project, "site", &config)
                .expect("detector-backed managed path binds before lifecycle creation");
        });
    }

    #[test]
    fn later_target_preflight_failure_prevents_every_target_write() {
        with_isolated_home(|home| {
            server::save(&Server {
                id: "local".to_string(),
                host: "localhost".to_string(),
                user: "test".to_string(),
                port: 22,
                identity_file: None,
                aliases: vec![],
                kind: None,
                auth: None,
                env: Default::default(),
                runner: None,
            })
            .expect("save local server");

            let first_base = home.path().join("first");
            let second_base = home.path().join("second");
            std::fs::create_dir_all(&first_base).expect("first base");
            std::fs::create_dir_all(&second_base).expect("second base");
            for (id, base_path) in [("first", &first_base), ("second", &second_base)] {
                project::save(&Project {
                    id: id.to_string(),
                    server_id: Some("local".to_string()),
                    base_path: Some(base_path.display().to_string()),
                    components: vec![ProjectComponentAttachment {
                        id: "plugin".to_string(),
                        remote_path: Some("plugin".to_string()),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .expect("save project");
            }

            let first_source = home.path().join("first-source");
            let second_source = home.path().join("second-source");
            std::fs::create_dir_all(&first_source).expect("first source");
            std::fs::create_dir_all(&second_source).expect("second source");
            std::fs::write(first_source.join("plugin.php"), "Version: 1.2.3\n")
                .expect("first version");
            std::fs::write(second_source.join("plugin.php"), "Version: 9.9.9\n")
                .expect("second version");

            let archive = home.path().join("plugin.zip");
            let file = std::fs::File::create(&archive).expect("archive");
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("plugin.php", zip::write::FileOptions::default())
                .expect("archive entry");
            std::io::Write::write_all(&mut zip, b"Version: 1.2.3\n").expect("archive contents");
            zip.finish().expect("finish archive");

            let component = |local_path: &Path| Component {
                id: "plugin".to_string(),
                local_path: local_path.display().to_string(),
                remote_path: "plugin".to_string(),
                build_artifact: Some("plugin.zip".to_string()),
                extract_command: Some("unzip -q {{artifact}} -d {{targetDir}}".to_string()),
                version_targets: Some(vec![VersionTarget {
                    file: "plugin.php".to_string(),
                    pattern: Some(r"Version:\s*([0-9.]+)".to_string()),
                    artifact_path: Some("plugin.php".to_string()),
                }]),
                ..Default::default()
            };
            let config = DeployConfig {
                component_ids: vec!["plugin".to_string()],
                expected_version: Some("1.2.3".to_string()),
                force: true,
                skip_build: true,
                no_pull: true,
                prepared_projection: Some(PreparedDeployProjection {
                    components: BTreeMap::from([
                        ("first:plugin".to_string(), component(&first_source)),
                        ("second:plugin".to_string(), component(&second_source)),
                    ]),
                    control_plane: None,
                }),
                prepared_artifact: Some(PreparedDeployArtifact {
                    component_id: "plugin".to_string(),
                    path: archive.display().to_string(),
                    durable_path: archive.display().to_string(),
                    size_bytes: std::fs::metadata(&archive).expect("archive metadata").len(),
                    sha256: sha256_file(&archive).expect("archive sha"),
                    version: "1.2.3".to_string(),
                    tag: "v1.2.3".to_string(),
                    source_commit: "0123456789abcdef".to_string(),
                }),
                max_concurrency: 2,
                ..Default::default()
            };

            let result = run_multi(
                &["first".to_string(), "second".to_string()],
                &["plugin".to_string()],
                &config,
            )
            .expect("preflight failures are reported per target");

            assert_eq!(result.summary.failed, 2);
            assert!(
                result.projects[0]
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("no target application was started")),
                "unexpected target outcomes: {:?}",
                result.projects
            );
            assert!(!first_base.join("plugin").exists());
            assert!(!second_base.join("plugin").exists());
        });
    }
}
